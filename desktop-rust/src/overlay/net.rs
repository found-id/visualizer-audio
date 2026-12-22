//! Talks to cobra-backend (feed, lyrics, commands) and audio-bridge (spectrum).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const BACKEND: ([u8; 4], u16) = ([127, 0, 0, 1], 19847);
const AUDIO: ([u8; 4], u16) = ([127, 0, 0, 1], 19848);
pub const LOW_BINS: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub pos: String,
    pub bar_width: f32,
    pub scale: f32,
    pub opacity: f32,
    pub show_prev_next: bool,
    pub dof_blur: bool,
    pub karaoke: bool,
    pub anim: Anim,
    pub click_through: bool,
    pub click_through_hotkey: String,
    pub show_bg: bool,
    pub glass: bool,
    pub real_blur: bool,
    pub blur_radius: f32,
    pub blur_fps: u32,
    pub blur_shrink: usize,
    pub bar_radius: f32,
    pub bg_color: [u8; 3],
    pub bg_opacity: f32,
    pub show_outline: bool,
    pub outline_color: [u8; 3],
    pub text_color: [u8; 3],
    pub active_color: [u8; 3],
    pub shadow: f32,
    pub text_glow: bool,
    pub text_outline: bool,
    pub show_spectrum: bool,
    pub spectrum_from_bottom: bool,
    pub spectrum_bars: usize,
    pub spectrum_gain: f32,
    pub spectrum_color: [u8; 3],
    pub lyrics_bg: bool,
    pub lyrics_bg_mode: BgMode,
    pub lyrics_bg_opacity: f32,
    pub show_controls: bool,
    pub auto_hide_bar: bool,
    pub show_progress: bool,
    pub max_fps: u32,
    pub reset_pos_token: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Anim {
    Dynamic,
    Apple,
    Cobra,
    Soft,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BgMode {
    Feather,
    Capsule,
    Box,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            pos: "top".into(),
            bar_width: 460.0,
            scale: 1.15,
            opacity: 0.95,
            show_prev_next: true,
            dof_blur: false,
            karaoke: false,
            anim: Anim::Dynamic,
            click_through: false,
            click_through_hotkey: "Alt+T".into(),
            show_bg: true,
            glass: true,
            real_blur: false,
            blur_radius: 10.0,
            blur_fps: 60,
            blur_shrink: 4,
            bar_radius: 16.0,
            bg_color: [15, 16, 20],
            bg_opacity: 0.68,
            show_outline: true,
            outline_color: [255; 3],
            text_color: [255; 3],
            active_color: [125, 211, 252],
            shadow: 0.65,
            text_glow: false,
            text_outline: false,
            show_spectrum: false,
            spectrum_from_bottom: false,
            spectrum_bars: 7,
            spectrum_gain: 1.35,
            spectrum_color: [255; 3],
            lyrics_bg: false,
            lyrics_bg_mode: BgMode::Feather,
            lyrics_bg_opacity: 0.45,
            show_controls: true,
            auto_hide_bar: false,
            show_progress: true,
            max_fps: 60,
            reset_pos_token: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Feed {
    pub seq: u64,
    pub at: Instant,
    pub active: bool,
    pub playing: bool,
    pub loading: bool,
    pub title: String,
    pub artist: String,
    pub cover_version: u64,
    pub pos: f64,
    pub duration: f64,
    pub offset: f64,
    pub lyrics_version: u64,
    pub ad_skippable: bool,
    pub cfg: Config,
}

impl Default for Feed {
    fn default() -> Self {
        Self {
            seq: 0,
            at: Instant::now(),
            active: false,
            playing: false,
            loading: false,
            title: String::new(),
            artist: String::new(),
            cover_version: 0,
            pos: 0.0,
            duration: 0.0,
            offset: 0.0,
            lyrics_version: 0,
            ad_skippable: false,
            cfg: Config::default(),
        }
    }
}

fn hex(s: &str, fallback: [u8; 3]) -> [u8; 3] {
    let h = s.trim().trim_start_matches('#');
    match u32::from_str_radix(h, 16) {
        Ok(v) if h.len() == 6 => [(v >> 16) as u8, (v >> 8) as u8, v as u8],
        _ => fallback,
    }
}

pub fn parse_feed(body: &str) -> Feed {
    let mut f = Feed::default();
    let mut shadow_on = true;
    let num = |v: &str, d: f32, lo: f32, hi: f32| v.parse::<f32>().ok().filter(|n| n.is_finite()).unwrap_or(d).clamp(lo, hi);
    for (k, v) in body.lines().filter_map(|l| l.split_once('=')) {
        let on = v == "1";
        let c = &mut f.cfg;
        match k {
            "active" => f.active = on,
            "playing" => f.playing = on,
            "loading" => f.loading = on,
            "title" => f.title = v.into(),
            "artist" => f.artist = v.into(),
            "cover_version" => f.cover_version = v.parse().unwrap_or(0),
            "pos_ms" => f.pos = v.parse::<f64>().unwrap_or(0.0) / 1000.0,
            "dur_ms" => f.duration = v.parse::<f64>().unwrap_or(0.0) / 1000.0,
            "offset_ms" => f.offset = v.parse::<f64>().unwrap_or(0.0) / 1000.0,
            "lyrics_version" => f.lyrics_version = v.parse().unwrap_or(0),
            "ad_skippable" => f.ad_skippable = on,
            "pos" => c.pos = v.into(),
            "bar_w" => c.bar_width = num(v, 460.0, 320.0, 760.0),
            "scale" => c.scale = num(v, 1.15, 0.7, 2.2),
            "opacity" => c.opacity = num(v, 0.95, 0.25, 1.0),
            "show_prev_next" => c.show_prev_next = on,
            "dof_blur" => c.dof_blur = on,
            "lyrics_style" => c.karaoke = v == "karaoke",
            "anim_style" => {
                c.anim = match v {
                    "dynamic" => Anim::Dynamic,
                    "apple" => Anim::Apple,
                    "soft" => Anim::Soft,
                    "none" => Anim::None,
                    _ => Anim::Cobra,
                }
            }
            "click_through" => c.click_through = on,
            "click_through_hotkey" if !v.is_empty() => c.click_through_hotkey = v.into(),
            "show_bg" => c.show_bg = on,
            "glass_effect" => c.glass = on,
            "real_blur" => c.real_blur = on,
            "blur_radius" => c.blur_radius = num(v, 10.0, 2.0, 40.0),
            "blur_fps" => c.blur_fps = v.parse().unwrap_or(60).min(240),
            "blur_quality" => {
                c.blur_shrink = match v {
                    "light" => 8,
                    "fine" => 2,
                    _ => 4,
                }
            }
            "bar_radius" => c.bar_radius = num(v, 16.0, 4.0, 28.0),
            "bg_color" => c.bg_color = hex(v, c.bg_color),
            "bg_opacity" => c.bg_opacity = num(v, 0.68, 0.0, 1.0),
            "show_outline" => c.show_outline = on,
            "outline_color" => c.outline_color = hex(v, c.outline_color),
            "text_color" => c.text_color = hex(v, c.text_color),
            "active_color" => c.active_color = hex(v, c.active_color),
            "text_shadow" => shadow_on = on,
            "shadow_strength" => c.shadow = num(v, 0.65, 0.0, 1.0),
            "text_glow" => c.text_glow = on,
            "text_outline" => c.text_outline = on,
            "show_spectrum" => c.show_spectrum = on,
            "spectrum_style" => c.spectrum_from_bottom = v == "bars",
            "spectrum_bars" => c.spectrum_bars = v.parse().unwrap_or(7).clamp(3, 12),
            "spectrum_gain" => c.spectrum_gain = num(v, 1.35, 0.5, 3.0),
            "spectrum_color" => c.spectrum_color = hex(v, c.spectrum_color),
            "lyrics_bg" => c.lyrics_bg = on,
            "lyrics_bg_mode" => {
                c.lyrics_bg_mode = match v {
                    "capsule" => BgMode::Capsule,
                    "box" => BgMode::Box,
                    _ => BgMode::Feather,
                }
            }
            "lyrics_bg_opacity" => c.lyrics_bg_opacity = num(v, 0.45, 0.0, 1.0),
            "show_controls" => c.show_controls = on,
            "auto_hide_bar" => c.auto_hide_bar = on,
            "show_progress" => c.show_progress = on,
            "max_fps" => c.max_fps = v.parse().unwrap_or(60).clamp(24, 240),
            "reset_pos_token" => c.reset_pos_token = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    if !shadow_on {
        f.cfg.shadow = 0.0;
    }
    f
}

/// Minimal GET for our own loopback servers, which always answer with Content-Length + close.
pub fn get(path: &str) -> Option<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&SocketAddr::from(BACKEND), Duration::from_millis(250)).ok()?;
    s.set_read_timeout(Some(Duration::from_millis(900))).ok()?;
    s.write_all(format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1:19847\r\nConnection: close\r\n\r\n").as_bytes()).ok()?;
    let mut raw = Vec::with_capacity(4096);
    s.read_to_end(&mut raw).ok()?;
    if !raw.get(..16)?.windows(5).any(|w| w == b" 200 ") {
        return None;
    }
    let sep = raw.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    raw.drain(..sep);
    Some(raw)
}

/// Persistent spectrum connection: replaces ~28 short-lived HTTP connections per second.
pub struct SpectrumStream(TcpStream);

impl SpectrumStream {
    pub fn open() -> Option<Self> {
        let mut s = TcpStream::connect_timeout(&SocketAddr::from(AUDIO), Duration::from_millis(200)).ok()?;
        s.set_read_timeout(Some(Duration::from_millis(1500))).ok()?;
        s.write_all(b"GET /low-stream HTTP/1.0\r\nHost: 127.0.0.1:19848\r\n\r\n").ok()?;
        let mut head = Vec::with_capacity(256);
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).ok()?;
            head.push(b[0]);
            if head.len() > 2048 {
                return None;
            }
        }
        String::from_utf8_lossy(&head).contains("octet-stream").then_some(Self(s))
    }

    pub fn read(&mut self) -> Option<[u8; LOW_BINS]> {
        let mut f = [0u8; LOW_BINS];
        self.0.read_exact(&mut f).ok()?;
        Some(f)
    }
}

/// Folds the low FFT bins into logarithmic bars, bass (left) to high voice (right).
pub fn bars(bins: &[u8; LOW_BINS], gain: f32, n: usize) -> [f32; 12] {
    let mut out = [0.0; 12];
    let n = n.clamp(3, 12);
    let edge = |i: usize| (LOW_BINS as f32).powf(i as f32 / n as f32);
    for (i, o) in out.iter_mut().enumerate().take(n) {
        let s = edge(i).floor() as usize;
        let e = (edge(i + 1).ceil() as usize).max(s + 1).min(LOW_BINS);
        let band = &bins[s.min(e - 1)..e];
        let peak = band.iter().copied().max().unwrap_or(0) as f32 / 255.0;
        let avg = band.iter().map(|&v| v as f32).sum::<f32>() / band.len() as f32 / 255.0;
        let tilt = 1.0 + i as f32 / n as f32 * 0.65;
        *o = ((avg * 0.45 + peak * 0.55).powf(0.75) * gain * tilt).clamp(0.0, 1.0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_parsing() {
        let f = parse_feed("active=1\ntitle=a=b\npos_ms=1500\nscale=NaN\nbg_color=#ff8000\ntext_shadow=0\nshadow_strength=0.9\nanim_style=apple\nlyrics_bg_mode=box");
        assert!(f.active && f.title == "a=b" && f.pos == 1.5);
        assert_eq!(f.cfg.scale, 1.15);
        assert_eq!(f.cfg.bg_color, [255, 128, 0]);
        assert_eq!(f.cfg.shadow, 0.0);
        assert_eq!(f.cfg.anim, Anim::Apple);
        assert_eq!(f.cfg.lyrics_bg_mode, BgMode::Box);
    }

    #[test]
    fn bars_cover_all_counts() {
        for n in 3..=12 {
            let b = bars(&[255; LOW_BINS], 1.0, n);
            assert!(b[..n].iter().all(|v| *v > 0.9) && b[n..].iter().all(|v| *v == 0.0));
        }
        assert_eq!(bars(&[0; LOW_BINS], 3.0, 12), [0.0; 12]);
    }
}
