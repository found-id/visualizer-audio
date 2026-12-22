//! Real backdrop blur, computed on its own thread.
//!
//! The UI publishes which part of the window needs a backdrop; the worker copies those screen pixels,
//! downsamples, blurs and hands back one image. The UI samples it with UV coordinates, so moving or
//! resizing a pill never needs a new capture and rendering never waits for the screen copy.

use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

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

/// Averages `f`x`f` blocks of BGRA into RGB with 6 extra bits of precision. Blurring in plain 8 bits
/// darkens the picture a little on every pass and leaves visible bands in smooth gradients.
fn downsample(src: &[u8], stride: usize, w: usize, h: usize, f: usize, out: &mut Vec<u16>) -> (usize, usize) {
    let (ow, oh) = (w / f, h / f);
    out.clear();
    out.reserve(ow * oh * 3);
    let n = (f * f) as u32;
    for y in 0..oh {
        for x in 0..ow {
            let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
            for sy in 0..f {
                let row = (y * f + sy) * stride + x * f * 4;
                for px in src[row..row + f * 4].chunks_exact(4) {
                    b += px[0] as u32;
                    g += px[1] as u32;
                    r += px[2] as u32;
                }
            }
            out.extend([r, g, b].map(|v| (v * 64 / n) as u16));
        }
    }
    (ow, oh)
}

/// Horizontal box blur that writes its result transposed, so running it twice blurs both axes and
/// always reads memory in order.
fn box_transpose(src: &[u16], dst: &mut [u16], w: usize, h: usize, r: usize) {
    let mul = (1u32 << 16) / (r as u32 * 2 + 1);
    for y in 0..h {
        let row = &src[y * w * 3..(y + 1) * w * 3];
        let at = |i: isize, c: usize| row[i.clamp(0, w as isize - 1) as usize * 3 + c] as u32;
        let mut sum = [0u32; 3];
        for i in -(r as isize)..=r as isize {
            for (c, s) in sum.iter_mut().enumerate() {
                *s += at(i, c);
            }
        }
        for x in 0..w {
            let o = (x * h + y) * 3;
            let (add, del) = (x as isize + r as isize + 1, x as isize - r as isize);
            for (c, s) in sum.iter_mut().enumerate() {
                dst[o + c] = ((*s * mul + 0x8000) >> 16) as u16;
                *s = *s + at(add, c) - at(del, c);
            }
        }
    }
}

/// Three box passes per axis are visually indistinguishable from a gaussian.
fn blur(img: &mut Vec<u16>, tmp: &mut Vec<u16>, w: usize, h: usize, r: usize) {
    tmp.resize(img.len(), 0);
    for _ in 0..3 {
        box_transpose(img, tmp, w, h, r);
        box_transpose(tmp, img, h, w, r);
    }
}

/// Final colours. Glass gets richer colour, and very bright (or, for dark text, very dark) areas are
/// pulled towards the middle so the text stays readable on snow, skies or flashes.
fn finish(img: &[u16], w: usize, glass: bool, light_text: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(img.len() / 3 * 4);
    for (i, px) in img.chunks_exact(3).enumerate() {
        let mut c = [px[0] as f32 / 64.0, px[1] as f32 / 64.0, px[2] as f32 / 64.0];
        if glass {
            let l = 0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2];
            let t = l / 255.0;
            let target = if light_text { l * (1.0 - 0.36 * t * t) } else { l + (255.0 - l) * 0.36 * (1.0 - t) * (1.0 - t) };
            c = c.map(|v| target + (v - l) * 1.35 * if light_text { target / l.max(1.0) } else { 1.0 });
        }
        // A fixed, invisible grain hides the remaining 8-bit steps.
        let (x, y) = ((i % w) as u32, (i / w) as u32);
        let grain = ((x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77)).wrapping_mul(0xC2B2_AE3D) >> 24) as f32 / 256.0;
        out.extend(c.map(|v| (v + grain).clamp(0.0, 255.0) as u8));
        out.push(255);
    }
    out
}

fn fingerprint(img: &[u16]) -> u64 {
    // Ignore the lowest bits: video dithering must not count as a change.
    img.iter().fold(0xcbf2_9ce4_8422_2325, |h, v| (h ^ (v >> 8) as u64).wrapping_mul(0x0100_0000_01b3))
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
}

pub struct Output {
    /// Area covered by the image, in screen pixels.
    pub area: RectI,
    pub w: usize,
    pub h: usize,
    pub rgba: Vec<u8>,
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

#[derive(Default)]
struct Capture {
    surface: Option<Surface>,
    img: Vec<u16>,
    tmp: Vec<u16>,
    last: Option<(Request, u64)>,
}

impl Capture {
    fn run(&mut self, req: &Request) -> Option<Output> {
        let f = if req.radius_px >= 9.0 { 4 } else { 2 };
        // Take some surroundings too, so colours bleed in from outside like real frosted glass.
        let pad = (req.radius_px * 1.5) as i32 + 8;
        let (vx, vy) = unsafe { (GetSystemMetrics(76), GetSystemMetrics(77)) };
        let (vw, vh) = unsafe { (GetSystemMetrics(78), GetSystemMetrics(79)) };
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
        if self.surface.as_ref().map_or(true, |s| s.w < scr.w() || s.h < scr.h()) {
            self.surface = Surface::new((scr.w() + 63) & !63, (scr.h() + 63) & !63);
        }
        let (px, stride) = self.surface.as_mut()?.grab(scr)?;
        let (w, h) = downsample(px, stride, scr.w() as usize, scr.h() as usize, f, &mut self.img);
        let fp = fingerprint(&self.img);
        if self.last == Some((*req, fp)) {
            return None;
        }
        self.last = Some((*req, fp));
        let r = ((req.radius_px / f as f32 * 0.55).round() as usize).clamp(1, 24);
        blur(&mut self.img, &mut self.tmp, w, h, r);
        Some(Output { area: scr, w, h, rgba: finish(&self.img, w, req.glass, req.light_text) })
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
            let mut flat = [90u16 * 64, 140 * 64, 255 * 64].repeat(w * h);
            blur(&mut flat, &mut tmp, w, h, r);
            let out = finish(&flat, w, false, true);
            for p in out.chunks_exact(4) {
                assert!(p[0].abs_diff(90) <= 1 && p[1].abs_diff(140) <= 1 && p[2] >= 254, "r{r}: {p:?}");
            }
        }
        let mut edge: Vec<u16> = (0..w * h * 3).map(|i| if (i / 3) % w < w / 2 { 0 } else { 255 * 64 }).collect();
        blur(&mut edge, &mut tmp, w, h, 3);
        let row: Vec<u16> = (0..w).map(|x| edge[(8 * w + x) * 3] / 64).collect();
        assert!(row.windows(2).all(|p| p[0] <= p[1]), "monotonic ramp: {row:?}");
        assert!(row[w / 2] > 100 && row[w / 2] < 170 && row[0] < 2 && row[w - 1] > 253);
    }

    #[test]
    fn downsample_swaps_channels() {
        let src = [10u8, 20, 30, 0].repeat(16);
        let mut out = Vec::new();
        assert_eq!(downsample(&src, 16, 4, 4, 2, &mut out), (2, 2));
        assert_eq!(&out[..3], &[30 * 64, 20 * 64, 10 * 64]);
    }

    #[test]
    fn glass_keeps_text_readable() {
        let white = finish(&[255 * 64; 3], 1, true, true);
        assert!(white[0] < 175, "white backdrop is dimmed for white text: {white:?}");
        assert!(finish(&[0; 3], 1, true, false)[0] > 85, "black backdrop is lifted for dark text");
        assert!(finish(&[40 * 64; 3], 1, true, true)[0] >= 38, "dark scenes stay as they are");
    }

    /// `cargo test --release --bin lyrics-overlay -- --ignored --nocapture blur_cost`
    #[test]
    #[ignore]
    fn blur_cost() {
        for (name, area, radius_px) in [
            ("bar", RectI { left: 600, top: 10, right: 1100, bottom: 80 }, 12.0),
            ("bar + lyrics", RectI { left: 600, top: 10, right: 1300, bottom: 430 }, 12.0),
            ("small radius", RectI { left: 600, top: 10, right: 1300, bottom: 430 }, 6.0),
        ] {
            let mut cap = Capture::default();
            let req = Request { hwnd: 0, area, radius_px, glass: true, light_text: true };
            cap.run(&req);
            let (mut grab, mut all) = (Vec::new(), Vec::new());
            for _ in 0..40 {
                cap.last = None;
                let t = Instant::now();
                cap.run(&req).unwrap();
                all.push(t.elapsed().as_secs_f64() * 1e3);
                let t = Instant::now();
                cap.surface.as_mut().unwrap().grab(area).unwrap();
                grab.push(t.elapsed().as_secs_f64() * 1e3);
                thread::sleep(Duration::from_millis(15));
            }
            all.sort_by(f64::total_cmp);
            grab.sort_by(f64::total_cmp);
            println!("{name}: total {:.2} ms (p95 {:.2}), of which screen copy {:.2} ms", all[20], all[37], grab[20]);
        }
    }
}
