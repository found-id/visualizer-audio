//! Game lyrics overlay.
//!
//! Threads:
//!   ui       draws; lyrics are positioned from a local clock, so motion is smooth at any poll rate
//!   feed     polls cobra-backend for playback state/config, fetches the lyrics once per song
//!   spectrum reads the persistent audio-bridge stream
//!   input    global hotkeys, click-through hit testing, dragging, keeps the window on top
//!   blur     captures and blurs what is behind the glass

#![windows_subsystem = "windows"]

#[path = "../overlay/blur.rs"]
mod blur;
#[path = "../overlay/dda.rs"]
mod dda;
#[path = "../overlay/lyrics.rs"]
mod lyrics;
#[path = "../overlay/net.rs"]
mod net;
#[path = "../overlay/paint.rs"]
mod paint;
#[path = "../overlay/win.rs"]
mod win;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self,
    epaint::RectShape,
    text::{LayoutJob, TextFormat, TextWrapping},
    Color32, ColorImage, CursorIcon, Galley, Painter, Pos2, Rect, Rounding, Sense, Stroke, TextureHandle,
    TextureOptions, Ui, Vec2,
};
use lyrics::{Line, Token};
use net::{Anim, BgMode, Config, Feed};
use paint::{ease_in_out, ease_out, lerp, mix, rgba, smoothstep, Glass, Icon, Scripts, TextFx};
use win::{Hotkey, RectI};

const TITLE: &str = "Cobra Audio Overlay";
const POS_FILE: &str = ".overlay-pos";
/// Size of the previous/next line relative to the current one.
const SUB: f32 = 0.64;
/// Words light up this early: the eye needs a moment, and so does the screen.
const WORD_LEAD: f64 = 0.05;
const BAR_H: f32 = 54.0;

/// Window areas (physical px) the input thread needs for hit testing.
#[derive(Clone, Default)]
struct Hit {
    /// Reacts to the mouse; everything else lets clicks through to the game.
    solid: Vec<RectI>,
    drag: Option<RectI>,
    bar: Option<RectI>,
    /// Whole visible content, draggable while Ctrl+Alt is held.
    all: Option<RectI>,
}

#[derive(Default)]
struct Shared {
    feed: Mutex<Feed>,
    lyrics: Mutex<(u64, Arc<Vec<Line>>)>,
    cover: Mutex<Option<Vec<u8>>>,
    spectrum: Mutex<[f32; 12]>,
    hit: Mutex<Hit>,
    toast: Mutex<Option<(String, Instant)>>,
    click_through: Mutex<Option<(bool, Instant)>>,
    hwnd: AtomicIsize,
    hidden: AtomicBool,
    hover_bar: AtomicBool,
    move_mode: AtomicBool,
    /// The next frame is already scheduled; nobody else needs to ask for one.
    animating: AtomicBool,
}

type Poke = mpsc::Sender<()>;

fn send(path: &str, poke: &Poke) {
    let (path, poke) = (path.to_owned(), poke.clone());
    thread::spawn(move || {
        net::get(&path);
        let _ = poke.send(());
    });
}

// --- Background threads ---

fn feed_thread(sh: Arc<Shared>, ctx: egui::Context, rx: mpsc::Receiver<()>) {
    let mut last_ok = Instant::now();
    let (mut seq, mut cover_ver, mut lyr_ver) = (0u64, 0u64, u64::MAX);
    loop {
        let sent = Instant::now();
        let feed = net::get("/api/overlay-feed").map(|b| net::parse_feed(&String::from_utf8_lossy(&b)));
        let mut wait = 400;
        if let Some(mut f) = feed {
            last_ok = Instant::now();
            seq += 1;
            f.seq = seq;
            // The position was sampled about half a round trip ago.
            f.at = sent + sent.elapsed() / 2;
            if f.cover_version != cover_ver {
                let img = if f.cover_version == 0 { Some(Vec::new()) } else { net::get("/api/overlay-cover") };
                if let Some(img) = img.filter(|i| i.is_empty() || i.len() == 96 * 96 * 4) {
                    *sh.cover.lock().unwrap() = Some(img);
                    cover_ver = f.cover_version;
                }
            }
            if f.lyrics_version != lyr_ver {
                if let Some(json) = net::get("/api/overlay-lyrics") {
                    *sh.lyrics.lock().unwrap() = (f.lyrics_version, Arc::new(lyrics::parse(&json)));
                    lyr_ver = f.lyrics_version;
                }
            }
            wait = match (sh.hidden.load(Relaxed), f.playing) {
                (true, _) => 600,
                (_, true) => 150,
                (_, false) => 220,
            };
            let repaint = {
                let mut g = sh.feed.lock().unwrap();
                // A hotkey toggle wins until the backend has certainly seen it. Checked here, under
                // the lock, because the downloads above can take longer than a key press.
                let mut ct = sh.click_through.lock().unwrap();
                match *ct {
                    Some((v, at)) if at.elapsed() < Duration::from_millis(1200) => f.cfg.click_through = v,
                    _ => *ct = None,
                }
                drop(ct);
                let same = g.cfg == f.cfg
                    && (g.active, g.playing, g.loading, g.ad_skippable) == (f.active, f.playing, f.loading, f.ad_skippable)
                    && (g.title == f.title && g.artist == f.artist)
                    && (g.cover_version, g.lyrics_version) == (f.cover_version, f.lyrics_version)
                    && (f.playing || (g.pos - f.pos).abs() < 0.05);
                *g = f;
                !same
            };
            if repaint && !sh.hidden.load(Relaxed) {
                ctx.request_repaint();
            }
        } else if last_ok.elapsed() > Duration::from_secs(25) {
            // Backend is gone for good.
            win::request_close(sh.hwnd.load(Relaxed));
            return;
        }
        let _ = rx.recv_timeout(Duration::from_millis(wait));
        while rx.try_recv().is_ok() {}
    }
}

fn spectrum_thread(sh: Arc<Shared>, ctx: egui::Context) {
    let wanted = || {
        let c = sh.feed.lock().unwrap();
        (c.cfg.show_controls && c.cfg.show_spectrum && !sh.hidden.load(Relaxed))
            .then_some((c.cfg.spectrum_gain, c.cfg.spectrum_bars))
    };
    loop {
        if wanted().is_some() {
            if let Some(mut s) = net::SpectrumStream::open() {
                while let Some((gain, n)) = wanted() {
                    let Some(bins) = s.read() else { break };
                    let bars = net::bars(&bins, gain, n);
                    let was_idle = {
                        let mut g = sh.spectrum.lock().unwrap();
                        let idle = g.iter().all(|v| *v < 0.01);
                        *g = bars;
                        idle
                    };
                    if was_idle && bars.iter().any(|v| *v >= 0.01) {
                        ctx.request_repaint();
                    }
                }
            }
            *sh.spectrum.lock().unwrap() = [0.0; 12];
        }
        thread::sleep(Duration::from_millis(400));
    }
}

fn hits(r: &RectI, x: i32, y: i32, pad: i32) -> bool {
    x >= r.left - pad && x < r.right + pad && y >= r.top - pad && y < r.bottom + pad
}

fn input_thread(sh: Arc<Shared>, ctx: egui::Context, poke: Poke) {
    let toggle = [Hotkey::parse("Alt+O").unwrap(), Hotkey::parse("Ctrl+Shift+L").unwrap()];
    let (mut toggle_was, mut ct_was, mut lmb_was) = (false, false, false);
    let mut ct_src = String::new();
    let mut ct_key: Option<Hotkey> = None;
    let mut last_top = Instant::now();
    let mut hover_since: Option<Instant> = None;
    // Offset of the cursor inside the window, and whether it moved far enough to be a drag.
    let mut drag: Option<(i32, i32, bool)> = None;

    loop {
        thread::sleep(Duration::from_millis(if drag.is_some() { 6 } else { 14 }));
        let hwnd = sh.hwnd.load(Relaxed);
        if !win::is_window(hwnd) {
            continue;
        }

        let down = toggle.iter().any(Hotkey::is_down);
        if down && !toggle_was {
            let hide = !sh.hidden.load(Relaxed);
            sh.hidden.store(hide, Relaxed);
            if !hide {
                win::show(hwnd, true);
                win::assert_topmost(hwnd);
                let _ = poke.send(());
            }
            ctx.request_repaint();
        }
        toggle_was = down;

        let hidden = sh.hidden.load(Relaxed);
        let (click_through, has_bar) = {
            let f = sh.feed.lock().unwrap();
            if f.cfg.click_through_hotkey != ct_src {
                ct_src = f.cfg.click_through_hotkey.clone();
                ct_key = Hotkey::parse(&ct_src);
            }
            (f.cfg.click_through, f.cfg.show_controls)
        };
        let down = ct_key.as_ref().is_some_and(Hotkey::is_down);
        if down && !ct_was && !hidden {
            let on = !click_through;
            {
                let mut f = sh.feed.lock().unwrap();
                f.cfg.click_through = on;
                *sh.click_through.lock().unwrap() = Some((on, Instant::now()));
            }
            let state = if on { "aktif" } else { "mati" };
            *sh.toast.lock().unwrap() = Some((format!("Tembus klik {state}  ·  {ct_src}"), Instant::now()));
            send(&format!("/api/control?cmd=set_clickthrough&val={}", on as u8), &poke);
            ctx.request_repaint();
        }
        ct_was = down;

        if hidden {
            drag = None;
            win::set_input_mode(hwnd, true);
            continue;
        }

        let (Some((cx, cy)), Some(wr)) = (win::cursor(), win::window_rect(hwnd)) else { continue };
        let (x, y) = (cx - wr.left, cy - wr.top);
        let hit = sh.hit.lock().unwrap().clone();
        let lmb = win::key_down(1);
        let moving = win::key_down(0x11) && win::key_down(0x12) && !win::key_down(0x10);
        let over_all = hit.all.is_some_and(|r| hits(&r, x, y, 4));
        if sh.move_mode.swap(moving && (over_all || drag.is_some()), Relaxed) != (moving && (over_all || drag.is_some())) {
            ctx.request_repaint();
        }

        // Short dwell time, so a cursor merely crossing the bar does not pop it open.
        let over_bar = has_bar && !click_through && hit.bar.is_some_and(|r| hits(&r, x, y, 6));
        hover_since = if over_bar { hover_since.or(Some(Instant::now())) } else { None };
        let hover = hover_since.is_some_and(|t| t.elapsed() > Duration::from_millis(90));
        if sh.hover_bar.swap(hover, Relaxed) != hover {
            ctx.request_repaint();
        }

        if let Some((ox, oy, started)) = drag {
            if !lmb {
                drag = None;
                if started {
                    save_position(&sh, hwnd);
                }
            } else if started || (x - ox).abs() + (y - oy).abs() > 4 {
                drag = Some((ox, oy, true));
                let (mut nx, mut ny) = (cx - ox, cy - oy);
                if let Some(m) = win::monitor_at(cx, cy) {
                    // Magnetic horizontal centre, and never lose the bar off-screen.
                    let mid = m.left + (m.w() - wr.w()) / 2;
                    if (nx - mid).abs() < 14 {
                        nx = mid;
                    }
                    ny = ny.clamp(m.top - wr.h() / 2, m.bottom - wr.h() / 2);
                }
                win::move_to(hwnd, nx, ny);
                ctx.request_repaint();
            }
            lmb_was = lmb;
            continue;
        }

        let solid = (moving && over_all) || (!click_through && hit.solid.iter().any(|r| hits(r, x, y, 4)));
        // Do not swap click-through halfway through a click.
        if !lmb || !lmb_was {
            win::set_input_mode(hwnd, !solid);
        }
        let grab = (moving && over_all) || (!click_through && hit.drag.is_some_and(|r| hits(&r, x, y, 0)));
        if lmb && !lmb_was && grab {
            drag = Some((x, y, false));
        }
        lmb_was = lmb;

        if last_top.elapsed() > Duration::from_millis(1500) {
            last_top = Instant::now();
            win::assert_topmost(hwnd);
        }
    }
}

/// Stored as "mode x y": horizontal centre and the edge the layout grows from.
fn save_position(sh: &Shared, hwnd: isize) {
    let Some(r) = win::window_rect(hwnd) else { return };
    let mode = sh.feed.lock().unwrap().cfg.pos.clone();
    let y = if mode == "bottom" { r.bottom } else { r.top };
    let _ = std::fs::write(POS_FILE, format!("{mode} {} {y}", (r.left + r.right) / 2));
}

fn load_position(mode: &str) -> Option<(i32, i32)> {
    let s = std::fs::read_to_string(POS_FILE).ok()?;
    let mut it = s.split_whitespace();
    if it.next()? != mode {
        return None;
    }
    let (x, y) = (it.next()?.parse().ok()?, it.next()?.parse().ok()?);
    let probe = if mode == "bottom" { y - 30 } else { y + 30 };
    win::monitor_at(x, probe).map(|_| (x, y))
}

// --- UI ---

struct Laid {
    /// (token index, galley, centre relative to the block centre)
    items: Vec<(usize, Arc<Galley>, Vec2)>,
    size: Vec2,
    sub: Option<Arc<Galley>>,
}

impl Laid {
    fn sub_h(&self) -> f32 {
        self.sub.as_ref().map_or(0.0, |g| g.size().y + 3.0)
    }
}

#[derive(Clone, Copy, Debug)]
struct Pose {
    y: f32,
    scale: f32,
    alpha: f32,
}

impl Pose {
    fn lerp(self, to: Pose, e: f32) -> Pose {
        Pose { y: lerp(self.y, to.y, e), scale: lerp(self.scale, to.scale, e), alpha: lerp(self.alpha, to.alpha, e) }
    }
}

struct App {
    sh: Arc<Shared>,
    poke: Poke,
    backdrop: blur::Backdrop,
    plate: Option<paint::Backplate>,
    plate_area: RectI,
    plate_at: Instant,
    scripts: Scripts,

    last_frame: Instant,
    vis: f32,
    shown: bool,
    closing: bool,
    placed: Option<(i32, i32, String, u64)>,

    seen_seq: u64,
    clock_pos: f64,
    clock_at: Instant,
    clock_run: bool,

    track: String,
    track_at: Instant,
    cover: Option<TextureHandle>,
    old_cover: Option<TextureHandle>,
    cover_at: Instant,
    optimistic: Option<(bool, Instant)>,
    bar_vis: f32,
    bar_until: Instant,
    ad_vis: f32,
    levels: [f32; 12],

    lines: Arc<Vec<Line>>,
    lines_key: (u64, u8),
    /// Lyrics whose letters were already checked for missing fonts.
    scanned: (u64, u8),
    missing_at: Instant,
    state: (usize, Option<usize>),
    state_at: Instant,
    from: HashMap<usize, Pose>,
    poses: HashMap<usize, Pose>,
    bg_rect: Option<Rect>,
}

fn approach(cur: &mut f32, target: f32, step: f32) -> bool {
    let d = target - *cur;
    *cur = if d.abs() <= step { target } else { *cur + step * d.signum() };
    *cur != target
}

impl App {
    fn new(cc: &eframe::CreationContext, sh: Arc<Shared>, poke: Poke) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        paint::install_fonts(&cc.egui_ctx, Scripts::default());
        let (ctx, sh2) = (cc.egui_ctx.clone(), Arc::clone(&sh));
        let now = Instant::now();
        Self {
            sh,
            poke,
            backdrop: blur::Backdrop::spawn(move || {
                if !sh2.animating.load(Relaxed) {
                    // A plain request_repaint() draws two frames.
                    ctx.request_repaint_after(Duration::from_nanos(1));
                }
            }),
            plate: None,
            plate_area: RectI::default(),
            plate_at: now,
            scripts: Scripts::default(),
            last_frame: now,
            vis: 0.0,
            shown: true,
            closing: false,
            placed: None,
            seen_seq: 0,
            clock_pos: 0.0,
            clock_at: now,
            clock_run: false,
            track: String::new(),
            track_at: now,
            cover: None,
            old_cover: None,
            cover_at: now,
            optimistic: None,
            bar_vis: 1.0,
            bar_until: now + Duration::from_secs(4),
            ad_vis: 0.0,
            levels: [0.0; 12],
            lines: Arc::default(),
            lines_key: (u64::MAX, 0),
            scanned: (u64::MAX, u8::MAX),
            missing_at: now,
            state: (0, None),
            state_at: now,
            from: HashMap::new(),
            poses: HashMap::new(),
            bg_rect: None,
        }
    }

    fn clock(&self, now: Instant) -> f64 {
        self.clock_pos + if self.clock_run { now.duration_since(self.clock_at).as_secs_f64() } else { 0.0 }
    }

    fn sync_clock(&mut self, f: &Feed, now: Instant, new_track: bool) {
        if f.seq == self.seen_seq {
            return;
        }
        self.seen_seq = f.seq;
        let target = f.pos + if f.playing { now.saturating_duration_since(f.at).as_secs_f64() } else { 0.0 };
        let cur = self.clock(now);
        let jump = new_track || !f.playing || !self.clock_run || (target - cur).abs() > 0.3;
        // Small differences are measurement jitter: glide instead of stuttering.
        self.clock_pos = if jump { target } else { cur + (target - cur) * 0.15 };
        self.clock_at = now;
        self.clock_run = f.playing;
    }

    /// Window size only depends on settings. Resizing it per lyric line made the overlay flicker.
    fn place(&mut self, ctx: &egui::Context, cfg: &Config) {
        let hwnd = self.sh.hwnd.load(Relaxed);
        if hwnd == 0 {
            return;
        }
        let ppp = ctx.pixels_per_point();
        let row = 21.5 * 1.24 * cfg.scale;
        let mut h = row * 4.2 + 24.0 + 36.0;
        if cfg.show_prev_next {
            h += 2.0 * (row * SUB * 2.0 + 12.0 * cfg.scale);
        }
        if cfg.show_controls {
            h += BAR_H + 18.0;
        }
        let mut w = (500.0 * cfg.scale).max(400.0);
        if cfg.show_controls {
            w = w.max(cfg.bar_width + 28.0);
        }
        let mon = win::monitor_of(hwnd).unwrap_or(RectI { left: 0, top: 0, right: 1920, bottom: 1080 });
        let wpx = ((w * ppp) as i32).min(mon.w() - 16);
        let hpx = ((h * ppp) as i32).min(mon.h() - 16);
        let key = (wpx, hpx, cfg.pos.clone(), cfg.reset_pos_token);
        if self.placed.as_ref() == Some(&key) {
            return;
        }
        let first = self.placed.is_none();
        // First feed has not arrived yet: the defaults must not wipe a stored position.
        let reset = self.seen_seq > 1 && self.placed.as_ref().is_some_and(|p| p.3 != key.3 || p.2 != key.2);
        if reset {
            let _ = std::fs::remove_file(POS_FILE);
        }
        let m = (10.0 * ppp) as i32;
        let (cx, edge) = load_position(&cfg.pos).unwrap_or((
            mon.left + mon.w() / 2,
            match cfg.pos.as_str() {
                "bottom" => mon.bottom - m * 3,
                "center" => mon.top + (mon.h() - hpx) / 2,
                _ => mon.top + m,
            },
        ));
        let y = if cfg.pos == "bottom" { edge - hpx } else { edge };
        win::place(hwnd, cx - wpx / 2, y, wpx, hpx);
        if first {
            win::assert_topmost(hwnd);
        }
        self.placed = Some(key);
    }

    /// Picks what the lyrics area shows: real lyrics, a loading pulse, or a short notice.
    fn pick_lines(&mut self, f: &Feed, now: Instant) {
        let (ver, real) = self.sh.lyrics.lock().unwrap().clone();
        let current = ver == f.lyrics_version;
        let kind = if !f.active {
            1
        } else if current && !real.is_empty() {
            0
        } else if f.loading || !current {
            2
        } else if self.lines_key.1 == 4 && self.lines_key.0 == ver
            || self.lines_key.1 == 3 && now.duration_since(self.missing_at) > Duration::from_secs(5)
        {
            4
        } else {
            3
        };
        let key = (ver, kind);
        if key == self.lines_key {
            return;
        }
        if kind == 3 {
            self.missing_at = now;
        }
        let note = |s: &str| {
            let tokens = s
                .split(' ')
                .map(|w| Token { text: w.into(), start: f64::MIN, end: f64::MIN, glue: false })
                .collect();
            Arc::new(vec![Line { start: f64::MIN, end: f64::MAX, show: f64::MIN, tokens, sub: String::new() }])
        };
        let old = std::mem::replace(&mut self.lines_key, key);
        let old_lines = std::mem::take(&mut self.lines);
        self.lines = match kind {
            0 => real,
            1 => note("Menunggu musik"),
            2 => Arc::new(vec![Line { start: f64::MIN, end: f64::MAX, show: f64::MIN, tokens: Vec::new(), sub: String::new() }]),
            3 => note("Lirik tersinkron tidak tersedia"),
            _ => Arc::default(),
        };
        // A translation arriving for the lyrics already on screen must not restart the animation.
        let same = |(a, b): (&Line, &Line)| a.start == b.start;
        if old.1 == 0 && kind == 0 && old_lines.len() == self.lines.len() && old_lines.iter().zip(self.lines.iter()).all(same) {
            return;
        }
        self.poses.clear();
        self.from.clear();
        self.state = (usize::MAX, None);
    }

    fn lay(p: &Painter, line: &Line, size: f32, max_w: f32) -> Laid {
        let font = paint::bold(size);
        let one = |s: &str| p.layout_no_wrap(s.to_owned(), font.clone(), Color32::PLACEHOLDER);
        let space = one(" ").size().x.max(size * 0.24);
        let row_h = size * 1.24;
        if line.is_break() {
            return Laid { items: Vec::new(), size: Vec2::new(size * 2.4, row_h), sub: None };
        }
        let galleys: Vec<_> = line.tokens.iter().map(|t| one(&t.text)).collect();
        // Balanced wrapping: "one long row + a single orphan word" reads badly.
        let total: f32 = galleys.iter().zip(&line.tokens).map(|(g, t)| g.size().x + if t.glue { 0.0 } else { space }).sum();
        let rows = (total / max_w).ceil().max(1.0);
        let limit = if rows > 1.0 { (total / rows * 1.12).clamp(max_w * 0.55, max_w) } else { max_w };

        let mut out: Vec<Vec<(usize, Arc<Galley>, f32)>> = vec![Vec::new()];
        let mut widths = vec![0.0f32];
        for (i, g) in galleys.into_iter().enumerate() {
            let w = g.size().x;
            let (row, rw) = (out.last_mut().unwrap(), widths.last_mut().unwrap());
            let gap = if row.is_empty() || line.tokens[i].glue { 0.0 } else { space };
            if !row.is_empty() && *rw + gap + w > limit {
                out.push(vec![(i, g, w * 0.5)]);
                widths.push(w);
            } else {
                row.push((i, g, *rw + gap + w * 0.5));
                *rw += gap + w;
            }
        }
        let size = Vec2::new(widths.iter().copied().fold(0.0, f32::max), row_h * out.len() as f32);
        let mut items = Vec::new();
        for (r, row) in out.into_iter().enumerate() {
            let y = (r as f32 + 0.5) * row_h - size.y * 0.5;
            items.extend(row.into_iter().map(|(i, g, x)| (i, g, Vec2::new(x - widths[r] * 0.5, y))));
        }
        let sub = (!line.sub.is_empty()).then(|| {
            let mut job = LayoutJob::simple(line.sub.clone(), paint::regular(font.size * 0.6), Color32::PLACEHOLDER, max_w);
            job.halign = egui::Align::Center;
            job.wrap.max_rows = 2;
            p.layout_job(job)
        });
        Laid { items, size, sub }
    }

    /// Returns the seconds until the next frame is needed, if any.
    fn draw_lyrics(&mut self, p: &Painter, cfg: &Config, now: Instant, area: Rect, t: f64, op: f32, dt: f32) -> Option<f64> {
        let lines = Arc::clone(&self.lines);
        if lines.is_empty() {
            self.bg_rect = None;
            return None;
        }
        let real = self.lines_key.1 == 0;
        let lead = match cfg.anim {
            Anim::None => 0.04,
            Anim::Cobra | Anim::Soft => 0.14,
            Anim::Dynamic | Anim::Apple => lyrics::LEAD,
        };
        let idx = lyrics::line_at(&lines, t, lead);
        let state = (idx, lyrics::duet_at(&lines, idx, t));
        if state != self.state {
            self.from = std::mem::take(&mut self.poses);
            self.state = state;
            self.state_at = now;
        }
        let (idx, duet) = state;
        let s = cfg.scale;
        let base = 21.5 * s;
        let max_w = area.width() - 28.0;
        // Separate capsules need room for their own padding.
        let capsules = cfg.lyrics_bg && cfg.lyrics_bg_mode == BgMode::Capsule;
        let gap = 7.0 * s + if capsules { 9.0 } else { 0.0 };
        let lo = idx.saturating_sub(2);
        let hi = (idx + 2).min(lines.len() - 1);
        let laid: Vec<Laid> = (lo..=hi).map(|i| Self::lay(p, &lines[i], base, max_w)).collect();
        let height = |i: Option<usize>| i.and_then(|i| laid.get(i.checked_sub(lo)?)).map_or(base * 1.24, |l| l.size.y);

        // Resting positions of the current state.
        let pn = cfg.show_prev_next && real;
        let prev = idx.checked_sub(1).filter(|i| Some(*i) != duet);
        let (h_prev, h_main, h_next) = (height(prev) * SUB, height(Some(idx)), height(Some(idx + 1)) * SUB);
        let h_cur = h_main + laid[idx - lo].sub_h();
        let h_duet = duet.map_or(0.0, |d| height(Some(d)) * 0.86 + gap * 0.6);
        let top = if cfg.pos == "bottom" {
            area.bottom() - if pn { h_next + gap } else { 0.0 } - h_duet - h_cur
        } else {
            area.top() + if pn { h_prev + gap } else { 0.0 }
        };
        let side = if pn { 0.6 } else { 0.0 };
        let target = |i: usize| -> Pose {
            if i == idx {
                Pose { y: top + h_main * 0.5, scale: 1.0, alpha: 1.0 }
            } else if Some(i) == duet {
                Pose { y: top + h_cur + h_duet * 0.5 + gap * 0.3, scale: 0.86, alpha: 0.92 }
            } else if i < idx {
                let y = top - gap - h_prev * 0.5;
                if Some(i) == prev { Pose { y, scale: SUB, alpha: side } } else { Pose { y: y - base * 0.9, scale: SUB * 0.92, alpha: 0.0 } }
            } else {
                let y = top + h_cur + h_duet + gap + h_next * 0.5;
                if i == idx + 1 { Pose { y, scale: SUB, alpha: side } } else { Pose { y: y + base * 0.9, scale: SUB * 0.92, alpha: 0.0 } }
            }
        };

        let age = now.duration_since(self.state_at).as_secs_f32();
        let mut moving = false;
        let mut draw: Vec<(usize, Pose)> = Vec::with_capacity(5);
        for i in lo..=hi {
            let to = target(i);
            // Every animation starts from where the line currently is, so skips never make it jump.
            let glide = |delay: f32, dur: f32, ease: fn(f32) -> f32| {
                let from = self.from.get(&i).copied().unwrap_or(Pose { y: to.y + base * 0.5, alpha: 0.0, ..to });
                from.lerp(to, ease((age - delay).max(0.0) / dur))
            };
            let (pose, dur) = match cfg.anim {
                Anim::None => (to, 0.0),
                Anim::Dynamic => (glide(0.0, 0.42, ease_in_out), 0.42),
                Anim::Apple => {
                    let d = 0.05 * (i + 1).saturating_sub(idx) as f32;
                    (glide(d, 0.6, ease_out), 0.6 + d)
                }
                Anim::Cobra | Anim::Soft => {
                    let e = ease_out(age / 0.5);
                    let (rise, from_scale) = if cfg.anim == Anim::Cobra { (10.0, 0.96) } else { (4.0, 1.0) };
                    let mut q = Pose { alpha: to.alpha * e, ..to };
                    if i == idx {
                        q.y += (1.0 - e) * rise * s;
                        q.scale *= lerp(from_scale, 1.0, e);
                    }
                    (q, 0.5)
                }
            };
            moving |= age < dur;
            self.poses.insert(i, pose);
            if pose.alpha > 0.01 {
                draw.push((i, pose));
            }
        }

        self.draw_lyrics_bg(p, cfg, area, op, dt, &draw, &laid, lo);

        // Neighbours first, current line on top.
        draw.sort_by_key(|(i, _)| (*i == idx) as u8);
        let mut busy = moving;
        for (i, pose) in draw {
            let line = &lines[i];
            let focus = ((pose.scale - SUB) / (1.0 - SUB)).clamp(0.0, 1.0);
            let center = Pos2::new(area.center().x, pose.y);
            let a = op * pose.alpha;
            if line.is_break() {
                busy |= i == idx && (self.clock_run || !real);
                Self::draw_dots(p, cfg, line, center, base * 0.17 * pose.scale, a, if real { t } else { self.wall(now) }, real);
                continue;
            }
            if let Some(g) = laid[i - lo].sub.as_ref().filter(|_| i == idx) {
                let y = pose.y + laid[i - lo].size.y * 0.5 * pose.scale + 1.0 + g.size().y * 0.5;
                let fx = TextFx { shadow: cfg.shadow, outline: cfg.text_outline as u8 as f32, ..Default::default() };
                paint::text(p, Arc::clone(g), Pos2::new(center.x, y), 1.0, rgba(cfg.text_color, a * focus * 0.82), s.max(0.8), fx);
            }
            busy |= self.draw_line(p, cfg, line, &laid[i - lo], center, pose.scale, a, focus, t);
        }
        if busy {
            return Some(0.0);
        }
        if !self.clock_run || !real {
            return None;
        }
        // Sleep until the next word or line begins.
        let next_line = lines.get(idx + 1).map(|l| l.shows_at(lead));
        let next_word = lines[idx].tokens.iter().map(|k| k.start - WORD_LEAD).find(|k| *k > t);
        [next_line, next_word].into_iter().flatten().filter(|n| *n > t).map(|n| n - t).reduce(f64::min)
    }

    fn wall(&self, now: Instant) -> f64 {
        now.duration_since(self.track_at).as_secs_f64()
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_line(&self, p: &Painter, cfg: &Config, line: &Line, laid: &Laid, center: Pos2, scale: f32, a: f32, focus: f32, t: f64) -> bool {
        let s = cfg.scale;
        let mut busy = false;
        let sung_rgb = if cfg.karaoke { mix(cfg.text_color, cfg.active_color, focus) } else { cfg.text_color };
        for (i, galley, off) in &laid.items {
            let tok = &line.tokens[*i];
            let since = (t + WORD_LEAD - tok.start) as f32;
            // Full a little before the word ends; otherwise long words always look late.
            let len = ((tok.end - tok.start) as f32 * 0.8).max(0.05);
            let prog = if cfg.anim == Anim::None { (since >= 0.0) as u8 as f32 } else { (since / len).clamp(0.0, 1.0) };

            // Lift is a pure function of song time: pausing or seeking can never leave a word stuck.
            let (lift, pop, settle) = match cfg.anim {
                Anim::Cobra => (3.6, 0.075, 0.62),
                Anim::Apple | Anim::Dynamic => (2.2, 0.03, 0.72),
                _ => (0.0, 0.0, 0.3),
            };
            let k = if since <= 0.0 || since >= settle {
                0.0
            } else if since < settle * 0.32 {
                smoothstep(since / (settle * 0.32))
            } else {
                1.0 - smoothstep((since - settle * 0.32) / (settle * 0.68))
            } * focus;
            busy |= since > -0.03 && since < len.max(settle) && focus > 0.5 && self.clock_run;

            let lit = rgba(sung_rgb, a);
            let dim = rgba(cfg.text_color, a * lerp(1.0, 0.42, focus));
            let pos = center + *off * scale - Vec2::new(0.0, lift * k * s);
            let glow_a = (if cfg.text_glow { 0.10 } else { 0.0 } + if cfg.anim == Anim::Apple { 0.05 * k } else { 0.0 }) * prog * focus * a;
            let fx = TextFx {
                shadow: cfg.shadow,
                outline: cfg.text_outline as u8 as f32,
                glow: (glow_a > 0.004).then(|| rgba(if cfg.karaoke { cfg.active_color } else { cfg.text_color }, glow_a)),
                defocus: if cfg.dof_blur { (1.0 - focus) * 1.3 } else { 0.0 },
            };
            let (g, col) = if prog <= 0.0 {
                (Arc::clone(galley), dim)
            } else if prog >= 1.0 {
                (Arc::clone(galley), lit)
            } else {
                (paint::sweep(galley, prog, dim, lit), lit)
            };
            paint::text(p, g, pos, scale * (1.0 + pop * k), col, s.max(0.8), fx);
        }
        busy
    }

    /// Instrumental passage: three dots that fill up until the vocals return. Loading: a wave.
    #[allow(clippy::too_many_arguments)]
    fn draw_dots(p: &Painter, cfg: &Config, line: &Line, c: Pos2, r: f32, a: f32, t: f64, timed: bool) {
        let start = line.start.max(0.0);
        let prog = ((t - start) / (line.end - start).max(0.1)).clamp(0.0, 1.0) as f32;
        let left = if timed { (line.end - t) as f32 } else { 9.0 };
        let breathe = 1.0 + 0.10 * (t * 2.6).sin() as f32;
        let out = smoothstep(left / 0.35);
        for i in 0..3 {
            let fill = if timed {
                smoothstep(prog * 3.0 - i as f32)
            } else {
                0.5 + 0.5 * (t * 4.4 - i as f64 * 0.9).sin() as f32
            };
            let pos = c + Vec2::new((i as f32 - 1.0) * r * 3.4, 0.0);
            let rad = r * breathe * lerp(0.85, 1.1, fill) * lerp(0.4, 1.0, out);
            p.circle_filled(pos + Vec2::new(0.0, 1.0), rad + 0.6, rgba([0; 3], 0.4 * cfg.shadow * a * out));
            p.circle_filled(pos, rad, rgba(cfg.text_color, a * out * lerp(0.35, 1.0, fill)));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_lyrics_bg(&mut self, p: &Painter, cfg: &Config, area: Rect, op: f32, dt: f32, draw: &[(usize, Pose)], laid: &[Laid], lo: usize) {
        if !cfg.lyrics_bg {
            self.bg_rect = None;
            return;
        }
        let glass = |alpha: f32| Glass {
            back: self.plate.as_ref(),
            tint: cfg.bg_color,
            tint_a: cfg.lyrics_bg_opacity,
            outline: cfg.show_outline.then_some(cfg.outline_color),
            sheen: cfg.glass,
            alpha: op * alpha,
        };
        let line_rect = |i: usize, q: &Pose, pad: Vec2| {
            let size = laid[i - lo].size * q.scale + pad;
            let mut r = Rect::from_center_size(Pos2::new(area.center().x, q.y), Vec2::new(size.x.min(area.width()), size.y));
            if let Some(g) = laid[i - lo].sub.as_ref().filter(|_| i == self.state.0) {
                r.max.y += laid[i - lo].sub_h();
                r = r.expand2(Vec2::new(((g.size().x + pad.x - r.width()) * 0.5).max(0.0), 0.0));
            }
            r
        };
        if cfg.lyrics_bg_mode == BgMode::Capsule {
            let mut all: Option<Rect> = None;
            for (i, q) in draw {
                let r = line_rect(*i, q, Vec2::new(28.0, 8.0));
                let row = laid[i - lo].size.y * q.scale + 8.0;
                paint::glass_rect(p, r, (row * 0.5).min(18.0), &glass((q.alpha / 0.5).min(1.0)));
                all = Some(all.map_or(r, |a| a.union(r)));
            }
            self.bg_rect = all;
            return;
        }
        let feather = cfg.lyrics_bg_mode == BgMode::Feather;
        let pad = if feather { Vec2::new(96.0, 64.0) } else { Vec2::new(40.0, 22.0) };
        let Some(want) = draw.iter().filter(|(_, q)| q.alpha > 0.3).map(|(i, q)| line_rect(*i, q, pad)).reduce(|a, b| a.union(b)) else {
            self.bg_rect = None;
            return;
        };
        // Leave a gap to the player bar instead of touching or covering it.
        let mut want = want;
        if cfg.pos == "bottom" {
            want.max.y = want.max.y.min(area.bottom() + if feather { 20.0 } else { 11.0 });
        } else {
            want.min.y = want.min.y.max(area.top() - if feather { 20.0 } else { 11.0 });
        }
        // Follow the text with a soft delay instead of snapping to every new line width.
        let k = 1.0 - (-dt * 11.0).exp();
        let r = self.bg_rect.map_or(want, |c| Rect::from_min_max(c.min + (want.min - c.min) * k, c.max + (want.max - c.max) * k));
        if feather {
            paint::feather_rect(p, r, &glass(1.0));
        } else {
            paint::glass_rect(p, r, 16.0, &glass(1.0));
        }
        self.bg_rect = Some(r);
    }

    fn button(ui: &Ui, r: Rect, id: &str, hint: &str) -> (bool, f32, f32) {
        let resp = ui.interact(r, ui.id().with(id), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        let h = ui.ctx().animate_bool_with_time(resp.id.with("h"), resp.hovered(), 0.12);
        let d = ui.ctx().animate_bool_with_time(resp.id.with("d"), resp.is_pointer_button_down_on(), 0.08);
        (resp.on_hover_text(hint).clicked(), h, d)
    }

    fn one_line(p: &Painter, s: &str, font: egui::FontId, max_w: f32) -> Arc<Galley> {
        let mut job = LayoutJob::single_section(s.to_owned(), TextFormat::simple(font, Color32::PLACEHOLDER));
        job.wrap = TextWrapping::truncate_at_width(max_w);
        p.layout_job(job)
    }

    /// Returns true while something in the bar is animating.
    fn draw_bar(&mut self, ui: &Ui, p: &Painter, f: &Feed, bar: Rect, now: Instant, op: f32, dt: f32) -> bool {
        let cfg = &f.cfg;
        let mut busy = false;
        let fg = |a: f32| rgba(cfg.text_color, a * op);
        if cfg.show_bg {
            paint::glass_rect(
                p,
                bar,
                cfg.bar_radius,
                &Glass {
                    back: self.plate.as_ref(),
                    tint: cfg.bg_color,
                    tint_a: cfg.bg_opacity,
                    outline: cfg.show_outline.then_some(cfg.outline_color),
                    sheen: cfg.glass,
                    alpha: op,
                },
            );
        }

        // Cover, cross-fading between songs.
        let cov = Rect::from_min_size(bar.min + Vec2::splat(7.0), Vec2::splat(40.0));
        let round = Rounding::same((cfg.bar_radius - 6.0).clamp(4.0, 12.0));
        let fade = smoothstep(now.duration_since(self.cover_at).as_secs_f32() / 0.4);
        busy |= fade < 1.0;
        let image = |tex: &TextureHandle, a: f32| {
            let mut s = RectShape::filled(cov, round, rgba([255; 3], a * op));
            s.fill_texture_id = tex.id();
            s.uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            p.add(s);
        };
        if self.cover.is_none() {
            p.rect_filled(cov, round, fg(0.09));
            paint::icon(p, Icon::Note, cov.center(), 1.0, fg(0.72));
        }
        if let Some(t) = self.old_cover.as_ref().filter(|_| fade < 1.0) {
            image(t, 1.0 - fade);
        }
        if let Some(t) = &self.cover {
            image(t, fade);
        }
        p.rect_stroke(cov, round, Stroke::new(1.0_f32, rgba([255; 3], 0.13 * op)));

        // Buttons.
        let at = |dx: f32, s: f32| Rect::from_center_size(Pos2::new(bar.right() - dx, bar.center().y), Vec2::splat(s));
        let playing = self.optimistic.map_or(f.playing, |o| o.0);
        let play_icon = if playing { Icon::Pause } else { Icon::Play };
        let mut clicked = None;
        for (id, hint, icon, r) in [
            ("prev", "Sebelumnya", Icon::Prev, at(136.0, 26.0)),
            ("play", "Play / Pause", play_icon, at(106.0, 29.0)),
            ("next", "Selanjutnya", Icon::Next, at(76.0, 26.0)),
            ("studio", "Buka Cobra Studio", Icon::Studio, at(47.0, 26.0)),
            ("close", "Tutup overlay", Icon::Close, at(20.0, 26.0)),
        ] {
            let (hit, h, d) = Self::button(ui, r, id, hint);
            let k = 1.0 + 0.07 * h - 0.12 * d;
            if id == "play" {
                p.circle_filled(r.center(), 13.5 * k, fg(0.94));
                let lum = cfg.text_color.iter().map(|c| *c as u32).sum::<u32>() / 3;
                paint::icon(p, icon, r.center(), k, rgba(if lum > 128 { [16, 17, 22] } else { [250; 3] }, op));
            } else {
                p.circle_filled(r.center(), 12.5 * k, fg(0.15 * h));
                paint::icon(p, icon, r.center(), k, fg(0.84 + 0.16 * h));
            }
            if hit {
                clicked = Some(id);
            }
        }
        match clicked {
            Some("play") => {
                self.optimistic = Some((!playing, now));
                send("/api/control?cmd=playpause", &self.poke);
            }
            Some("close") => self.closing = true,
            Some("studio") => send("/api/open-studio", &self.poke),
            Some(cmd) => send(&format!("/api/control?cmd={cmd}"), &self.poke),
            None => {}
        }

        // Spectrum.
        let mut right = bar.right() - 136.0 - 18.0;
        if cfg.show_spectrum {
            let n = cfg.spectrum_bars;
            let left = right - (n as f32 * 5.6 - 2.6);
            let want = *self.sh.spectrum.lock().unwrap();
            for i in 0..n {
                // Fast attack, slow release, independent of the frame rate.
                let tau = if want[i] > self.levels[i] { 0.022 } else { 0.085 };
                self.levels[i] += (want[i] - self.levels[i]) * (1.0 - (-dt / tau).exp());
                busy |= self.levels[i] > 0.01 || want[i] > 0.01;
                let h = 3.5 + 20.5 * self.levels[i];
                let x = left + i as f32 * 5.6;
                let y = if cfg.spectrum_from_bottom { bar.center().y + 12.0 - h } else { bar.center().y - h * 0.5 };
                p.rect_filled(Rect::from_min_size(Pos2::new(x, y), Vec2::new(3.0, h)), Rounding::same(1.5), rgba(cfg.spectrum_color, 0.92 * op));
            }
            right = left - 8.0;
        }

        // Title and artist. Long titles scroll by twice after a song change, and while hovered.
        let left = cov.right() + 10.0;
        let max_w = (right - left).max(40.0);
        let age = now.duration_since(self.track_at).as_secs_f32();
        let intro = smoothstep(age / 0.35);
        busy |= intro < 1.0;
        let (title, artist) = if f.active && !f.title.is_empty() {
            (f.title.as_str(), f.artist.as_str())
        } else {
            ("Cobra Audio", "Seret bar untuk memindah")
        };
        let clip = p.with_clip_rect(Rect::from_min_max(Pos2::new(left, bar.top()), Pos2::new(left + max_w, bar.bottom())));
        let slide = Vec2::new((1.0 - intro) * 8.0, 0.0);
        let font = paint::bold(13.0);
        let full = p.layout_no_wrap(title.to_owned(), font.clone(), Color32::PLACEHOLDER);
        let col = fg(0.96 * intro);
        let y = bar.top() + 10.0;
        let travel = full.size().x + 36.0;
        let cycle = 2.2 + travel / 34.0;
        if full.size().x > max_w && (age < cycle * 2.0 || self.sh.hover_bar.load(Relaxed)) {
            let x = left - ((age % cycle) - 2.2).max(0.0) * 34.0;
            clip.galley(Pos2::new(x, y) + slide, Arc::clone(&full), col);
            clip.galley(Pos2::new(x + travel, y) + slide, full, col);
            busy = true;
        } else {
            clip.galley(Pos2::new(left, y) + slide, Self::one_line(p, title, font, max_w), col);
        }
        clip.galley(
            Pos2::new(left, bar.top() + 28.0) + slide * 1.6,
            Self::one_line(p, artist, paint::regular(11.0), max_w),
            fg(0.64 * intro),
        );

        // Bottom edge: song progress, or a travelling segment while loading.
        let inset = (cfg.bar_radius * 0.75).max(10.0);
        let track = Rect::from_min_max(Pos2::new(bar.left() + inset, bar.bottom() - 3.0), Pos2::new(bar.right() - inset, bar.bottom() - 1.0));
        if f.loading {
            let u = ease_in_out(((age * 0.9) % 2.0 - 1.0).abs());
            let w = track.width() * 0.26;
            let r = Rect::from_min_size(Pos2::new(track.left() + (track.width() - w) * u, track.top()), Vec2::new(w, 2.0));
            p.rect_filled(r, Rounding::same(1.0), rgba(cfg.active_color, 0.9 * op));
            busy = true;
        } else if cfg.show_progress && f.duration > 1.0 {
            let done = (self.clock(now) / f.duration).clamp(0.0, 1.0) as f32;
            p.rect_filled(track, Rounding::same(1.0), fg(0.12));
            let r = Rect::from_min_size(track.min, Vec2::new(track.width() * done, 2.0));
            p.rect_filled(r, Rounding::same(1.0), fg(0.72));
        }
        busy
    }
}

impl eframe::App for App {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().min(0.1);
        self.last_frame = now;
        let sh = Arc::clone(&self.sh);
        if sh.hwnd.load(Relaxed) == 0 {
            sh.hwnd.store(win::find_window(TITLE), Relaxed);
        }
        let hwnd = sh.hwnd.load(Relaxed);
        let f = sh.feed.lock().unwrap().clone();
        let cfg = &f.cfg;

        // Show / hide / close, always faded.
        let hide = sh.hidden.load(Relaxed) || self.closing;
        self.shown |= !hide;
        let mut busy = f.seq > 0 && approach(&mut self.vis, !hide as u8 as f32, dt / 0.18);
        if hide && self.vis <= 0.0 {
            if self.closing {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if self.shown {
                self.shown = false;
                self.backdrop.request(None);
                win::show(hwnd, false);
            }
            return;
        }

        // Song changes.
        let track = format!("{}\n{}", f.title, f.artist);
        let new_track = track != self.track;
        if new_track {
            self.track = track;
            self.track_at = now;
            self.bar_until = now + Duration::from_secs(5);
        }
        self.sync_clock(&f, now, new_track);
        self.pick_lines(&f, now);
        if let Some(c) = sh.cover.lock().unwrap().take() {
            self.old_cover = self.cover.take();
            self.cover_at = now;
            if !c.is_empty() {
                let img = ColorImage::from_rgba_unmultiplied([96, 96], &c);
                self.cover = Some(ctx.load_texture("cover", img, TextureOptions::LINEAR));
            }
        }
        if let Some((want, at)) = self.optimistic {
            if want == f.playing || now.duration_since(at) > Duration::from_millis(1500) {
                self.optimistic = None;
            }
        }
        // Only when the text changed, not on every frame: a song has hundreds of words.
        if new_track || self.scanned != self.lines_key {
            self.scanned = self.lines_key;
            let mut need = self.scripts;
            need.scan(&self.track);
            self.lines.iter().flat_map(|l| &l.tokens).for_each(|t| need.scan(&t.text));
            self.lines.iter().for_each(|l| need.scan(&l.sub));
            if need != self.scripts {
                self.scripts = need;
                paint::install_fonts(ctx, need);
                ctx.request_repaint();
            }
        }

        self.place(ctx, cfg);
        let ppp = ctx.pixels_per_point();
        let wr = win::window_rect(hwnd).unwrap_or_default();
        if let Some(o) = self.backdrop.take() {
            let img = ColorImage { size: [o.w, o.h], pixels: o.pixels };
            self.plate_area = o.area;
            self.plate_at = now;
            match &mut self.plate {
                Some(b) => b.tex.set(img, TextureOptions::LINEAR),
                None => {
                    let tex = ctx.load_texture("backdrop", img, TextureOptions::LINEAR);
                    self.plate = Some(paint::Backplate { tex, area: Rect::NOTHING, fade: 0.0 });
                }
            }
        }
        if let Some(b) = &mut self.plate {
            let a = self.plate_area;
            b.area = Rect::from_min_max(
                Pos2::new((a.left - wr.left) as f32, (a.top - wr.top) as f32) / ppp,
                Pos2::new((a.right - wr.left) as f32, (a.bottom - wr.top) as f32) / ppp,
            );
            busy |= approach(&mut b.fade, 1.0, dt / 0.2);
        }

        let mut next: Option<f64> = None;
        egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
            let rect = ui.max_rect();
            let p = ui.painter().clone();
            let bottom = cfg.pos == "bottom";
            let op = cfg.opacity * smoothstep(self.vis);
            let mut hit = Hit::default();
            let px = |r: Rect| RectI {
                left: (r.left() * ppp) as i32,
                top: (r.top() * ppp) as i32,
                right: (r.right() * ppp).ceil() as i32,
                bottom: (r.bottom() * ppp).ceil() as i32,
            };
            let mut used: Option<Rect> = None;
            let mut blur_area: Option<Rect> = None;
            let add = |acc: &mut Option<Rect>, r: Rect| *acc = Some(acc.map_or(r, |a| a.union(r)));

            // Layout runs top-down, or bottom-up when the overlay sits at the bottom of the screen.
            let mut area = rect.shrink2(Vec2::new(4.0, 8.0));
            if cfg.show_controls {
                let w = cfg.bar_width.min(rect.width() - 16.0);
                let cy = if bottom { rect.bottom() - 8.0 - BAR_H * 0.5 } else { rect.top() + 6.0 + BAR_H * 0.5 };
                let bar = Rect::from_center_size(Pos2::new(rect.center().x, cy), Vec2::new(w, BAR_H));
                let awake = !cfg.auto_hide_bar || !f.playing || now < self.bar_until || sh.hover_bar.load(Relaxed) || sh.move_mode.load(Relaxed);
                if cfg.auto_hide_bar && sh.hover_bar.load(Relaxed) {
                    self.bar_until = self.bar_until.max(now + Duration::from_millis(900));
                }
                busy |= approach(&mut self.bar_vis, awake as u8 as f32, dt / if awake { 0.16 } else { 0.35 });
                if awake && cfg.auto_hide_bar && self.bar_until > now {
                    next = Some(self.bar_until.duration_since(now).as_secs_f64() + 0.01);
                }
                if self.bar_vis > 0.01 {
                    let v = smoothstep(self.bar_vis);
                    let shift = (1.0 - v) * if bottom { 8.0 } else { -8.0 };
                    let bar = bar.translate(Vec2::new(0.0, shift));
                    busy |= self.draw_bar(ui, &p, &f, bar, now, op * v, dt);
                    if cfg.show_bg && cfg.real_blur {
                        add(&mut blur_area, bar);
                    }
                    if self.bar_vis > 0.5 {
                        hit.solid.push(px(bar));
                        let grip = Rect::from_min_max(bar.min, Pos2::new(bar.right() - 152.0, bar.max.y));
                        hit.drag = Some(px(grip));
                        ui.interact(grip, ui.id().with("grip"), Sense::hover()).on_hover_cursor(CursorIcon::Grab);
                        add(&mut used, bar);
                    }
                }
                hit.bar = Some(px(bar));
                if bottom {
                    area.max.y = bar.top() - 12.0;
                } else {
                    area.min.y = bar.bottom() + 12.0;
                }
            }

            // Skip-ad pill pushes the lyrics aside smoothly.
            busy |= approach(&mut self.ad_vis, f.ad_skippable as u8 as f32, dt / 0.22);
            if self.ad_vis > 0.0 {
                let v = smoothstep(self.ad_vis);
                let y = if bottom { area.bottom() - 14.0 } else { area.top() + 14.0 };
                let r = Rect::from_center_size(Pos2::new(rect.center().x, y), Vec2::new(128.0, 28.0));
                let (click, h, d) = Self::button(ui, r, "skip_ad", "Lewati iklan YouTube");
                let fill = mix([20, 22, 28], cfg.active_color, h);
                p.rect_filled(r.expand(h - d * 1.5), Rounding::same(15.0), rgba(fill, 0.9 * op * v));
                p.rect_stroke(r.expand(h - d * 1.5), Rounding::same(15.0), Stroke::new(1.0_f32, rgba(cfg.active_color, 0.75 * op * v)));
                let g = p.layout_no_wrap("Lewati Iklan  »".into(), paint::bold(12.0), Color32::PLACEHOLDER);
                paint::text(&p, g, r.center(), 1.0, rgba(mix([255; 3], [15, 16, 20], h), op * v), 1.0, TextFx::default());
                if click {
                    send("/api/control?cmd=skip_ad", &self.poke);
                }
                hit.solid.push(px(r));
                add(&mut used, r);
                if bottom {
                    area.max.y -= 34.0 * v;
                } else {
                    area.min.y += 34.0 * v;
                }
            }

            if cfg.lyrics_bg && cfg.show_controls {
                let room = match cfg.lyrics_bg_mode {
                    BgMode::Feather => 14.0,
                    BgMode::Capsule => 4.0,
                    BgMode::Box => 8.0,
                };
                if bottom {
                    area.max.y -= room;
                } else {
                    area.min.y += room;
                }
            }
            let t = self.clock(now) + f.offset;
            match self.draw_lyrics(&p, cfg, now, area, t, op, dt) {
                Some(w) if w <= 0.0 => busy = true,
                Some(w) => next = Some(next.map_or(w, |n: f64| n.min(w))),
                None => {}
            }
            if self.lines_key.1 == 3 {
                next = Some(next.map_or(1.0, |n| n.min(1.0)));
            }
            if let Some(r) = self.bg_rect.filter(|_| cfg.real_blur) {
                add(&mut blur_area, r);
            }
            if !self.lines.is_empty() {
                let half = if bottom { Rect::from_min_max(Pos2::new(area.left(), area.center().y), area.max) } else { Rect::from_min_max(area.min, Pos2::new(area.right(), area.center().y)) };
                add(&mut used, half.shrink2(Vec2::new(area.width() * 0.12, 0.0)));
            }
            hit.all = used.map(px);

            if sh.move_mode.load(Relaxed) {
                if let Some(r) = used {
                    p.rect(r.expand(3.0), Rounding::same(14.0), rgba(cfg.active_color, 0.10 * op), Stroke::new(1.5_f32, rgba(cfg.active_color, 0.8 * op)));
                }
            }

            // Short confirmation for hotkeys.
            let mut toast = sh.toast.lock().unwrap();
            if let Some((msg, at)) = toast.as_ref() {
                let age = now.duration_since(*at).as_secs_f32();
                let a = smoothstep(age / 0.15) * smoothstep((1.9 - age) / 0.35) * smoothstep(self.vis);
                let g = p.layout_no_wrap(msg.clone(), paint::bold(12.0), Color32::PLACEHOLDER);
                let y = if bottom { rect.top() + 20.0 } else { rect.bottom() - 20.0 };
                let r = Rect::from_center_size(Pos2::new(rect.center().x, y), g.size() + Vec2::new(26.0, 12.0));
                p.rect_filled(r, Rounding::same(14.0), rgba([16, 17, 22], 0.92 * a));
                paint::text(&p, g, r.center(), 1.0, rgba([255; 3], a), 1.0, TextFx::default());
                busy = true;
                if age > 1.9 {
                    *toast = None;
                }
            }
            drop(toast);
            *sh.hit.lock().unwrap() = hit;

            let req = blur_area.filter(|_| hwnd != 0).map(|r| {
                // The lyrics background changes shape all the time: take a margin and coarse steps,
                // so there is always a finished picture behind it, whatever it grows into.
                let b = px(if self.bg_rect.is_some() { r.expand(24.0).intersect(rect) } else { r.intersect(rect) });
                let b = RectI { left: b.left & !63, top: b.top & !63, right: (b.right + 63) & !63, bottom: (b.bottom + 63) & !63 };
                blur::Request {
                    hwnd,
                    area: RectI { left: wr.left + b.left, top: wr.top + b.top, right: wr.left + b.right, bottom: wr.top + b.bottom },
                    radius_px: cfg.blur_radius * ppp,
                    glass: cfg.glass,
                    light_text: cfg.text_color.iter().map(|c| *c as u32).sum::<u32>() > 330,
                    fps: cfg.blur_fps,
                    shrink: cfg.blur_shrink,
                }
            });
            if req.is_none() {
                self.plate = None;
            }
            self.backdrop.request(req);
        });

        // Capped frame rate: the GPU belongs to the game.
        // While the scene behind the glass moves, draw as often as the blur updates, or its motion
        // would be cut down to the animation frame rate.
        let blur_fps = match cfg.blur_fps {
            0 => 240, // vsync brings this down to the monitor's rate
            n => n,
        };
        let live = self.plate.is_some() && now.duration_since(self.plate_at) < Duration::from_millis(150);
        let frame = 1.0 / if live { cfg.max_fps.max(blur_fps) } else { cfg.max_fps } as f64;
        // The progress line advances slowly on its own.
        let slow = (f.playing && cfg.show_progress && cfg.show_controls && self.bar_vis > 0.0).then_some(0.5);
        let wait = if busy { Some(frame) } else { [next, slow].into_iter().flatten().reduce(f64::min).map(|w| w.clamp(frame, 5.0)) };
        sh.animating.store(busy, Relaxed);
        if let Some(w) = wait {
            // Count from the start of this frame, a little early so vsync does not skip a beat.
            let delay = (w - now.elapsed().as_secs_f64() - 0.002).max(0.0);
            // egui wakes up one predicted frame ahead of the requested time, which silently
            // disabled the limit. Add it back.
            let early = ctx.input(|i| i.predicted_dt) as f64;
            ctx.request_repaint_after(Duration::from_secs_f64(delay + early));
        }
    }
}

fn main() {
    // Replace a leftover instance (e.g. after a backend restart) instead of stacking two overlays.
    let old = win::find_window(TITLE);
    if win::is_window(old) {
        win::request_close(old);
        for _ in 0..40 {
            if !win::is_window(old) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    let sh = Arc::new(Shared::default());
    let (poke, rx) = mpsc::channel();
    let options = eframe::NativeOptions {
        multisampling: 0,
        vsync: true,
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_transparent(true)
            .with_decorations(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_active(false)
            .with_inner_size([500.0, 300.0]),
        ..Default::default()
    };
    let _ = eframe::run_native(
        TITLE,
        options,
        Box::new(move |cc| {
            let (s, c) = (Arc::clone(&sh), cc.egui_ctx.clone());
            thread::spawn(move || feed_thread(s, c, rx));
            let (s, c) = (Arc::clone(&sh), cc.egui_ctx.clone());
            thread::spawn(move || spectrum_thread(s, c));
            let (s, c, k) = (Arc::clone(&sh), cc.egui_ctx.clone(), poke.clone());
            thread::spawn(move || input_thread(s, c, k));
            Ok(Box::new(App::new(cc, sh, poke)))
        }),
    );
}
