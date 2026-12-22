//! Real backdrop blur, computed on its own thread.
//!
//! The UI publishes which part of the window needs a backdrop; the worker copies those screen pixels,
//! downsamples, blurs and hands back one image. The UI samples it with UV coordinates, so moving or
//! resizing a pill never needs a new capture and rendering never waits for the screen copy.

use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::Color32;

use super::dda::{Duplicator, Next};
use super::win::{self, RectI};

type Handle = isize;

#[repr(C)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    xppm: i32,
    yppm: i32,
    clr_used: u32,
    clr_important: u32,
    colors: [u32; 1],
}

#[link(name = "user32")]
extern "system" {
    fn GetDC(hwnd: Handle) -> Handle;
    fn ReleaseDC(hwnd: Handle, dc: Handle) -> i32;
    fn GetSystemMetrics(i: i32) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(dc: Handle) -> Handle;
    fn DeleteDC(dc: Handle) -> i32;
    fn CreateDIBSection(dc: Handle, bmi: *const BitmapInfoHeader, usage: u32, bits: *mut *mut c_void, sec: Handle, off: u32) -> Handle;
    fn SelectObject(dc: Handle, h: Handle) -> Handle;
    fn DeleteObject(h: Handle) -> i32;
    fn BitBlt(dst: Handle, x: i32, y: i32, w: i32, h: i32, src: Handle, sx: i32, sy: i32, rop: u32) -> i32;
    fn GdiFlush() -> i32;
}

/// Reusable capture surface; only reallocated when the captured size grows.
struct Surface {
    mem_dc: Handle,
    bmp: Handle,
    old: Handle,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Surface {
    fn new(w: i32, h: i32) -> Option<Self> {
        unsafe {
            let mem_dc = CreateCompatibleDC(0);
            if mem_dc == 0 {
                return None;
            }
            let bmi = BitmapInfoHeader {
                size: 40,
                width: w,
                height: -h,
                planes: 1,
                bit_count: 32,
                compression: 0,
                size_image: 0,
                xppm: 0,
                yppm: 0,
                clr_used: 0,
                clr_important: 0,
                colors: [0],
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(mem_dc, &bmi, 0, &mut bits, 0, 0);
            if bmp == 0 || bits.is_null() {
                DeleteDC(mem_dc);
                return None;
            }
            let old = SelectObject(mem_dc, bmp);
            Some(Self { mem_dc, bmp, old, bits: bits as *mut u8, w, h })
        }
    }

    /// Copies screen pixels; returns (BGRA bytes, stride).
    fn grab(&mut self, r: RectI) -> Option<(&[u8], usize)> {
        unsafe {
            let screen = GetDC(0);
            if screen == 0 {
                return None;
            }
            let ok = BitBlt(self.mem_dc, 0, 0, r.w(), r.h(), screen, r.left, r.top, 0x00CC_0020);
            ReleaseDC(0, screen);
            if ok == 0 {
                return None;
            }
            GdiFlush();
            let stride = self.w as usize * 4;
            Some((std::slice::from_raw_parts(self.bits, stride * self.h as usize), stride))
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.mem_dc);
        }
    }
}

/// One RGB pixel (0..255) plus padding, the shape SIMD registers like. Floats also keep the passes
/// from darkening the picture or leaving bands in smooth gradients, which 8-bit maths does.
type Px = [f32; 4];

fn add(a: Px, b: Px) -> Px {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3]]
}
fn mix(a: Px, k: f32, b: Px, l: f32) -> Px {
    [a[0] * k + b[0] * l, a[1] * k + b[1] * l, a[2] * k + b[2] * l, a[3] * k + b[3] * l]
}

/// Averages `f`x`f` blocks of BGRA bytes.
fn downsample(src: &[u8], stride: usize, w: usize, h: usize, f: usize, out: &mut Vec<Px>) -> (usize, usize) {
    let (ow, oh) = (w / f, h / f);
    out.clear();
    out.reserve(ow * oh);
    if f == 1 {
        for row in src.chunks_exact(stride).take(oh) {
            out.extend(row[..ow * 4].chunks_exact(4).map(|p| [p[2] as f32, p[1] as f32, p[0] as f32, 0.0]));
        }
        return (ow, oh);
    }
    let k = 1.0 / (f * f) as f32;
    for y in 0..oh {
        for x in 0..ow {
            let mut c = [0u32; 3];
            for sy in 0..f {
                let row = (y * f + sy) * stride + x * f * 4;
                for px in src[row..row + f * 4].chunks_exact(4) {
                    c[0] += px[2] as u32;
                    c[1] += px[1] as u32;
                    c[2] += px[0] as u32;
                }
            }
            out.push([c[0] as f32 * k, c[1] as f32 * k, c[2] as f32 * k, 0.0]);
        }
    }
    (ow, oh)
}

/// Horizontal box blur that writes its result transposed, so running it twice blurs both axes and
/// always reads memory in order.
fn box_transpose(src: &[Px], dst: &mut [Px], w: usize, h: usize, r: usize, line: &mut Vec<Px>) {
    let k = 1.0 / (r * 2 + 1) as f32;
    for (y, row) in src.chunks_exact(w).enumerate().take(h) {
        // Repeat the border pixels, so the loop below needs no special cases.
        line.clear();
        line.resize(r, row[0]);
        line.extend_from_slice(row);
        line.resize(w + r * 2 + 1, row[w - 1]);
        let mut sum = line[..r * 2 + 1].iter().fold([0.0; 4], |a, b| add(a, *b));
        for (x, (old, new)) in line.iter().zip(&line[r * 2 + 1..]).enumerate().take(w) {
            dst[x * h + y] = mix(sum, k, [0.0; 4], 0.0);
            sum = add(sum, mix(*new, 1.0, *old, -1.0));
        }
    }
}

/// Three box passes per axis are visually indistinguishable from a gaussian.
fn blur(img: &mut Vec<Px>, tmp: &mut Vec<Px>, w: usize, h: usize, r: usize) {
    tmp.resize(img.len(), [0.0; 4]);
    let mut line = Vec::new();
    for _ in 0..3 {
        box_transpose(img, tmp, w, h, r, &mut line);
        box_transpose(tmp, img, h, w, r, &mut line);
    }
}

/// Final colours. Glass gets richer colour, and very bright (or, for dark text, very dark) areas are
/// pulled towards the middle so the text stays readable on snow, skies or flashes.
fn finish(img: &[Px], w: usize, glass: bool, light_text: bool) -> Vec<Color32> {
    // A fixed, invisible grain hides the remaining 8-bit steps.
    static GRAIN: OnceLock<Vec<f32>> = OnceLock::new();
    let grain = GRAIN.get_or_init(|| {
        let mut v = 0x9E37_79B1u32;
        let mut next = || {
            v ^= v << 13;
            v ^= v >> 17;
            v ^= v << 5;
            (v >> 8) as f32 / (1u32 << 24) as f32
        };
        (0..64 * 64).map(|_| next()).collect()
    });
    let mut out = Vec::with_capacity(img.len());
    for (y, row) in img.chunks_exact(w).enumerate() {
        for (x, px) in row.iter().enumerate() {
            let mut c = *px;
            if glass {
                let l = 0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2];
                let t = l / 255.0;
                let (to, sat) = if light_text {
                    let k = 1.0 - 0.36 * t * t;
                    (l * k, 1.35 * k)
                } else {
                    (l + (255.0 - l) * 0.36 * (1.0 - t) * (1.0 - t), 1.35)
                };
                c = c.map(|v| to + (v - l) * sat);
            }
            let g = grain[(y & 63) * 64 + (x & 63)];
            let [r, g, b, _] = c.map(|v| (v + g) as u8);
            out.push(Color32::from_rgb(r, g, b));
        }
    }
    out
}

fn fingerprint(img: &[Px]) -> u64 {
    // Whole steps of 4: video dithering must not count as a change.
    img.iter().fold(0xcbf2_9ce4_8422_2325, |h, p| {
        let v = (p[0] as u64 >> 2) | (p[1] as u64 >> 2) << 8 | (p[2] as u64 >> 2) << 16;
        (h ^ v).wrapping_mul(0x0100_0000_01b3)
    })
}

#[derive(Clone, Copy, PartialEq, Default)]
pub struct Request {
    pub hwnd: isize,
    /// Area that needs a backdrop, in screen pixels. Anchoring the picture to the screen instead of
    /// the window keeps it in place while the overlay is dragged.
    pub area: RectI,
    pub radius_px: f32,
    pub glass: bool,
    pub light_text: bool,
    /// Updates per second; 0 follows the monitor.
    pub fps: u32,
    /// How much the picture is shrunk before blurring: 2 (finest), 4 or 8.
    pub shrink: usize,
}

pub struct Output {
    /// Area covered by the image, in screen pixels.
    pub area: RectI,
    pub w: usize,
    pub h: usize,
    pub pixels: Vec<Color32>,
}

#[derive(Default)]
struct Slot {
    req: Option<Request>,
    out: Option<Output>,
}

#[derive(Clone, Default)]
pub struct Backdrop {
    slot: Arc<(Mutex<Slot>, Condvar)>,
}

impl Backdrop {
    /// `wake` is called whenever a new image is ready.
    pub fn spawn(wake: impl Fn() + Send + 'static) -> Self {
        let me = Self::default();
        let slot = Arc::clone(&me.slot);
        thread::spawn(move || worker(slot, wake));
        me
    }

    pub fn request(&self, req: Option<Request>) {
        let mut s = self.slot.0.lock().unwrap();
        if s.req != req {
            s.req = req;
            self.slot.1.notify_one();
        }
    }

    pub fn take(&self) -> Option<Output> {
        self.slot.0.lock().unwrap().out.take()
    }
}

fn worker(slot: Arc<(Mutex<Slot>, Condvar)>, wake: impl Fn()) {
    const FAST: Duration = Duration::from_millis(30);
    const IDLE: Duration = Duration::from_millis(110);
    let mut cap = Capture::default();
    let mut excluded: isize = 0;
    let mut unchanged = 0u32;
    let mut due = Instant::now();

    loop {
        let req = {
            let mut g = slot.0.lock().unwrap();
            loop {
                if let Some(r) = g.req {
                    break r;
                }
                if excluded != 0 {
                    // Blur is off: make the overlay visible to screenshots/OBS again.
                    win::exclude_from_capture(excluded, false);
                    excluded = 0;
                    cap = Capture::default();
                }
                g = slot.1.wait(g).unwrap();
            }
        };
        if excluded != req.hwnd {
            if !win::exclude_from_capture(req.hwnd, true) {
                thread::sleep(Duration::from_millis(500));
                continue;
            }
            excluded = req.hwnd;
        }

        let started = Instant::now();
        // GPU path: sleeps until the desktop changes, so it costs nothing while the screen is still.
        cap.open_gpu(&req);
        if let Some(gpu) = &mut cap.gpu {
            let moved = cap.last.map_or(true, |(r, _)| r != req);
            match gpu.next(if moved { 8 } else { 50 }) {
                Next::Lost => {
                    cap.gpu = None;
                    cap.gpu_retry = Some(Instant::now() + Duration::from_millis(300));
                    continue;
                }
                Next::Unchanged if !moved => continue,
                _ => {}
            }
            let work = Instant::now();
            if let Some(out) = cap.run(&req) {
                slot.0.lock().unwrap().out = Some(out);
                wake();
            }
            let now = Instant::now();
            due = next_due(due, now, now - work, req.fps);
            thread::sleep(due.saturating_duration_since(now));
            continue;
        }

        // GDI fallback.
        if let Some(out) = cap.run(&req) {
            unchanged = 0;
            slot.0.lock().unwrap().out = Some(out);
            wake();
        } else {
            unchanged = unchanged.saturating_add(1);
        }
        // Expensive screen copies: stay below ~10% of the time.
        let spent = started.elapsed();
        let least = Duration::from_millis(12).max(spent * 5);
        thread::sleep(least);
        // Static backdrop: slow down, but react at once when the overlay moves or changes.
        let base = if unchanged > 10 { IDLE } else { FAST };
        let rest = base.max(spent * 9).min(Duration::from_millis(400)).saturating_sub(least + spent);
        let g = slot.0.lock().unwrap();
        if g.req == Some(req) && !rest.is_zero() {
            let _ = slot.1.wait_timeout(g, rest);
        }
    }
}

/// When the next GPU update may start. Counting from the previous deadline instead of from now keeps
/// the average rate exact, although every update also waits for the monitor. An update that takes
/// long means the GPU is busy with the game: rest twice as long, so the blur steps back by itself.
fn next_due(due: Instant, now: Instant, spent: Duration, fps: u32) -> Instant {
    let frame = if fps > 0 { Duration::from_secs_f64(1.0 / fps as f64) } else { Duration::ZERO };
    let rest = if spent > Duration::from_millis(3) { spent * 2 } else { Duration::ZERO };
    // After a pause, do not rush to catch up on missed updates.
    let next = due + frame;
    if next + frame < now { now + rest } else { next.max(now + rest) }
}

#[derive(Default)]
struct Capture {
    surface: Option<Surface>,
    img: Vec<Px>,
    tmp: Vec<Px>,
    last: Option<(Request, u64)>,
    gpu: Option<Duplicator>,
    gpu_retry: Option<Instant>,
}

impl Capture {
    /// (Re)opens GPU capture for the monitor the overlay is on. Failures are retried now and then:
    /// a game switching display modes, or a locked screen, only blocks it for a while.
    fn open_gpu(&mut self, req: &Request) {
        let (x, y) = ((req.area.left + req.area.right) / 2, (req.area.top + req.area.bottom) / 2);
        let on = |m: &RectI| x >= m.left && x < m.right && y >= m.top && y < m.bottom;
        if self.gpu.as_ref().is_some_and(|g| !on(&g.monitor)) {
            self.gpu = None;
        }
        if self.gpu.is_none() && self.gpu_retry.map_or(true, |t| Instant::now() >= t) {
            self.gpu = Duplicator::open(x, y);
            self.gpu_retry = Some(Instant::now() + Duration::from_secs(5));
        }
    }

    fn run(&mut self, req: &Request) -> Option<Output> {
        let f = if req.radius_px >= 9.0 { req.shrink.clamp(2, 8) } else { 2 };
        // Take some surroundings too, so colours bleed in from outside like real frosted glass.
        let pad = (req.radius_px * 1.5) as i32 + 8;
        let screen = match &self.gpu {
            Some(g) => g.monitor,
            None => unsafe {
                let (x, y) = (GetSystemMetrics(76), GetSystemMetrics(77));
                RectI { left: x, top: y, right: x + GetSystemMetrics(78), bottom: y + GetSystemMetrics(79) }
            },
        };
        let (vx, vy, vw, vh) = (screen.left, screen.top, screen.w(), screen.h());
        // The sampling grid is fixed to the screen; a wandering grid makes the blur shimmer.
        let scr = RectI {
            left: (req.area.left - pad).max(vx) & !7,
            top: (req.area.top - pad).max(vy) & !7,
            right: ((req.area.right + pad).min(vx + vw) + 7) & !7,
            bottom: ((req.area.bottom + pad).min(vy + vh) + 7) & !7,
        };
        // Rounding may step over the screen edge, where the copy would be black.
        let scr = RectI {
            left: if scr.left < vx { scr.left + 8 } else { scr.left },
            top: if scr.top < vy { scr.top + 8 } else { scr.top },
            right: if scr.right > vx + vw { scr.right - 8 } else { scr.right },
            bottom: if scr.bottom > vy + vh { scr.bottom - 8 } else { scr.bottom },
        };
        if scr.w() < 16 || scr.h() < 16 {
            return None;
        }
        let (sw, sh) = (scr.w() as usize, scr.h() as usize);
        let img = &mut self.img;
        let from_gpu = self.gpu.as_mut().filter(|g| g.has_frame()).and_then(|g| {
            g.read(scr, f.trailing_zeros(), |px, stride| downsample(px, stride, sw / f, sh / f, 1, img))
        });
        let (w, h) = match from_gpu {
            Some(size) => size,
            None => {
                if self.surface.as_ref().map_or(true, |s| s.w < scr.w() || s.h < scr.h()) {
                    self.surface = Surface::new((scr.w() + 63) & !63, (scr.h() + 63) & !63);
                }
                let (px, stride) = self.surface.as_mut()?.grab(scr)?;
                downsample(px, stride, sw, sh, f, &mut self.img)
            }
        };
        let fp = fingerprint(&self.img);
        if self.last == Some((*req, fp)) {
            return None;
        }
        self.last = Some((*req, fp));
        let r = ((req.radius_px / f as f32 * 0.55).round() as usize).clamp(1, 24);
        blur(&mut self.img, &mut self.tmp, w, h, r);
        Some(Output { area: scr, w, h, pixels: finish(&self.img, w, req.glass, req.light_text) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blur_keeps_flat_colour_and_spreads_edges() {
        let (w, h) = (40, 16);
        let mut tmp = Vec::new();
        for r in [1, 4, 24] {
            let mut flat = vec![[90.0, 140.0, 255.0, 0.0]; w * h];
            blur(&mut flat, &mut tmp, w, h, r);
            for p in finish(&flat, w, false, true) {
                assert!(p.r().abs_diff(90) <= 1 && p.g().abs_diff(140) <= 1 && p.b() >= 254, "r{r}: {p:?}");
            }
        }
        let mut edge: Vec<Px> = (0..w * h).map(|i| if i % w < w / 2 { [0.0; 4] } else { [255.0; 4] }).collect();
        blur(&mut edge, &mut tmp, w, h, 3);
        let row: Vec<f32> = (0..w).map(|x| edge[8 * w + x][0]).collect();
        assert!(row.windows(2).all(|p| p[0] <= p[1] + 0.01), "monotonic ramp: {row:?}");
        assert!((row[w / 2 - 1] + row[w / 2] - 255.0).abs() < 0.5, "edge stays centred: {row:?}");
        assert!(row[0] < 2.0 && row[w - 1] > 253.0);
    }

    #[test]
    fn pacing_is_exact_and_yields_to_a_busy_gpu() {
        let (t0, ms) = (Instant::now(), Duration::from_millis);
        // 100 fps on a 144 Hz monitor: starts are late by up to 6.9 ms, the average must not be.
        let (mut due, mut now, mut n) = (t0, t0, 0);
        while now < t0 + ms(2000) {
            due = next_due(due, now, ms(1), 100);
            let ticks = (due.max(now) - t0).as_secs_f64() * 144.0;
            now = t0 + Duration::from_secs_f64((ticks.floor() + 1.0) / 144.0);
            n += 1;
        }
        assert!((196..=204).contains(&n), "{n} updates in 2 s");
        assert_eq!(next_due(t0, t0, ms(1), 0), t0, "follows the monitor");
        assert_eq!(next_due(t0, t0, ms(10), 0), t0 + ms(20), "steps back when slow");
        let late = t0 + ms(5000);
        assert_eq!(next_due(t0, late, ms(1), 60), late, "no burst after a pause");
    }

    #[test]
    fn downsample_swaps_channels() {
        let src = [10u8, 20, 30, 0].repeat(16);
        for (f, n) in [(1, 4), (2, 2)] {
            let mut out = Vec::new();
            assert_eq!(downsample(&src, 16, 4, 4, f, &mut out), (n, n));
            assert_eq!(out.len(), n * n);
            assert_eq!(out[0], [30.0, 20.0, 10.0, 0.0]);
        }
    }

    #[test]
    fn glass_keeps_text_readable() {
        assert!(finish(&[[255.0; 4]], 1, true, true)[0].r() < 175, "white backdrop is dimmed for white text");
        assert!(finish(&[[0.0; 4]], 1, true, false)[0].r() > 85, "black backdrop is lifted for dark text");
        assert!(finish(&[[40.0; 4]], 1, true, true)[0].r() >= 38, "dark scenes stay as they are");
    }

    /// `cargo test --release --bin lyrics-overlay -- --ignored --nocapture blur_cost`
    #[test]
    #[ignore]
    fn blur_cost() {
        for (name, gpu, shrink) in [("GDI", false, 4), ("GPU light", true, 8), ("GPU standard", true, 4), ("GPU fine", true, 2)] {
            let mut cap = Capture::default();
            let area = RectI { left: 600, top: 10, right: 1300, bottom: 430 };
            let req = Request { hwnd: 0, area, radius_px: 12.0, glass: true, light_text: true, fps: 0, shrink };
            if gpu {
                cap.open_gpu(&req);
                let Some(g) = &mut cap.gpu else {
                    println!("{name}: not available here");
                    continue;
                };
                g.next(500);
                println!("{name}: frame {}", g.has_frame());
            }
            cap.run(&req);
            let mut all = Vec::new();
            for _ in 0..40 {
                cap.last = None;
                let t = Instant::now();
                cap.run(&req).unwrap();
                all.push(t.elapsed().as_secs_f64() * 1e3);
                thread::sleep(Duration::from_millis(15));
            }
            all.sort_by(f64::total_cmp);
            println!("{name}: {:.2} ms per update (p95 {:.2})", all[20], all[37]);
        }
    }
}
