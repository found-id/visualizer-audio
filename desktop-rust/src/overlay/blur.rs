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

/// Averages `f`x`f` blocks of BGRA into an RGBA buffer.
fn downsample(src: &[u8], stride: usize, w: usize, h: usize, f: usize, out: &mut Vec<u8>) -> (usize, usize) {
    let (ow, oh) = ((w / f).max(1), (h / f).max(1));
    out.clear();
    out.resize(ow * oh * 4, 255);
    let (bw, bh) = (f.min(w), f.min(h));
    let n = (bw * bh) as u32;
    for y in 0..oh {
        for x in 0..ow {
            let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
            for sy in 0..bh {
                let row = (y * f + sy) * stride + x * f * 4;
                for px in src[row..row + bw * 4].chunks_exact(4) {
                    b += px[0] as u32;
                    g += px[1] as u32;
                    r += px[2] as u32;
                }
            }
            let o = (y * ow + x) * 4;
            out[o] = (r / n) as u8;
            out[o + 1] = (g / n) as u8;
            out[o + 2] = (b / n) as u8;
        }
    }
    (ow, oh)
}

/// One box-blur pass along lines of `n` pixels spaced `step` bytes apart.
fn box_pass(src: &[u8], dst: &mut [u8], lines: usize, line_step: usize, n: usize, step: usize, r: usize) {
    let div = (r * 2 + 1) as u32;
    let mul = (1u32 << 16) / div + 1;
    for l in 0..lines {
        let base = l * line_step;
        for c in 0..3 {
            let at = |i: isize| src[base + i.clamp(0, n as isize - 1) as usize * step + c] as u32;
            let mut sum: u32 = (-(r as isize)..=r as isize).map(at).sum();
            for i in 0..n {
                dst[base + i * step + c] = ((sum * mul) >> 16).min(255) as u8;
                sum = sum + at(i as isize + r as isize + 1) - at(i as isize - r as isize);
            }
        }
    }
}

/// Three box passes per axis are visually indistinguishable from a gaussian.
fn blur(img: &mut Vec<u8>, tmp: &mut Vec<u8>, w: usize, h: usize, r: usize) {
    tmp.clear();
    tmp.resize(img.len(), 255);
    for _ in 0..3 {
        box_pass(img, tmp, h, w * 4, w, 4, r);
        box_pass(tmp, img, w, 4, h, w * 4, r);
    }
}

/// Richer colour behind the glass, like OS "vibrancy" materials.
fn vibrancy(img: &mut [u8], sat: f32) {
    for px in img.chunks_exact_mut(4) {
        let (r, g, b) = (px[0] as f32, px[1] as f32, px[2] as f32);
        let l = 0.299 * r + 0.587 * g + 0.114 * b;
        px[0] = (l + (r - l) * sat).clamp(0.0, 255.0) as u8;
        px[1] = (l + (g - l) * sat).clamp(0.0, 255.0) as u8;
        px[2] = (l + (b - l) * sat).clamp(0.0, 255.0) as u8;
    }
}

fn fingerprint(img: &[u8]) -> u64 {
    img.chunks_exact(4).fold(0xcbf2_9ce4_8422_2325, |h, p| {
        // Ignore the lowest bits: video dithering must not count as a change.
        let v = (p[0] >> 2) as u64 | ((p[1] >> 2) as u64) << 8 | ((p[2] >> 2) as u64) << 16;
        (h ^ v).wrapping_mul(0x0100_0000_01b3)
    })
}

#[derive(Clone, Copy, PartialEq, Default)]
pub struct Request {
    pub hwnd: isize,
    /// Area that needs a backdrop, in physical pixels relative to the window.
    pub area: RectI,
    pub radius_px: f32,
    pub glass: bool,
}

pub struct Output {
    /// Area covered by the image, in physical pixels relative to the window.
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
    const FAST: Duration = Duration::from_millis(40);
    const IDLE: Duration = Duration::from_millis(160);
    let mut surface: Option<Surface> = None;
    let mut excluded: isize = 0;
    let mut last: Option<(Request, RectI, u64)> = None;
    let mut unchanged = 0u32;
    let mut tmp = Vec::new();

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
                    surface = None;
                    last = None;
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
        if let Some(out) = capture(&req, &mut surface, &mut last, &mut tmp) {
            unchanged = 0;
            slot.0.lock().unwrap().out = Some(out);
            wake();
        } else {
            unchanged = unchanged.saturating_add(1);
        }
        // Static backdrop: slow down. Expensive screen copies: stay below ~10% of one core.
        let base = if unchanged > 6 { IDLE } else { FAST };
        thread::sleep(base.max(started.elapsed() * 9).min(Duration::from_millis(400)));
    }
}

fn capture(
    req: &Request,
    surface: &mut Option<Surface>,
    last: &mut Option<(Request, RectI, u64)>,
    tmp: &mut Vec<u8>,
) -> Option<Output> {
    let wr = win::window_rect(req.hwnd)?;
    // Take some surroundings too, so colours bleed in from outside like real frosted glass.
    let pad = (req.radius_px * 1.5) as i32;
    let (vx, vy) = unsafe { (GetSystemMetrics(76), GetSystemMetrics(77)) };
    let (vw, vh) = unsafe { (GetSystemMetrics(78), GetSystemMetrics(79)) };
    let scr = RectI {
        left: (wr.left + req.area.left - pad).max(vx),
        top: (wr.top + req.area.top - pad).max(vy),
        right: (wr.left + req.area.right + pad).min(vx + vw),
        bottom: (wr.top + req.area.bottom + pad).min(vy + vh),
    };
    if scr.w() < 8 || scr.h() < 8 {
        return None;
    }
    if surface.as_ref().map_or(true, |s| s.w < scr.w() || s.h < scr.h()) {
        *surface = Surface::new((scr.w() + 63) & !63, (scr.h() + 63) & !63);
    }
    let f = if req.radius_px >= 14.0 { 4 } else { 2 };
    let mut img = Vec::new();
    let (w, h) = {
        let (px, stride) = surface.as_mut()?.grab(scr)?;
        downsample(px, stride, scr.w() as usize, scr.h() as usize, f, &mut img)
    };
    let fp = fingerprint(&img);
    if last.as_ref().is_some_and(|(r, s, p)| r == req && *s == scr && *p == fp) {
        return None;
    }
    *last = Some((*req, scr, fp));

    let r = ((req.radius_px / f as f32 * 0.55).round() as usize).clamp(1, 24);
    blur(&mut img, tmp, w, h, r);
    if req.glass {
        vibrancy(&mut img, 1.4);
    }
    Some(Output {
        area: RectI {
            left: scr.left - wr.left,
            top: scr.top - wr.top,
            right: scr.left - wr.left + (w * f) as i32,
            bottom: scr.top - wr.top + (h * f) as i32,
        },
        w,
        h,
        rgba: img,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blur_keeps_flat_colour_and_spreads_edges() {
        let (w, h) = (32, 16);
        let mut flat = [90u8, 140, 200, 255].repeat(w * h);
        let mut tmp = Vec::new();
        blur(&mut flat, &mut tmp, w, h, 4);
        for p in flat.chunks_exact(4) {
            assert!(p[0].abs_diff(90) <= 1 && p[1].abs_diff(140) <= 1 && p[2].abs_diff(200) <= 1);
        }
        let mut edge = vec![255u8; w * h * 4];
        for y in 0..h {
            for x in 0..w / 2 {
                edge[(y * w + x) * 4] = 0;
            }
        }
        blur(&mut edge, &mut tmp, w, h, 3);
        let row: Vec<u8> = (0..w).map(|x| edge[(8 * w + x) * 4]).collect();
        assert!(row.windows(2).all(|p| p[0] <= p[1].saturating_add(1)), "monotonic ramp: {row:?}");
        assert!(row[w / 2] > 60 && row[w / 2] < 200);
    }

    #[test]
    fn downsample_swaps_channels() {
        let src = [10u8, 20, 30, 0].repeat(16);
        let mut out = Vec::new();
        assert_eq!(downsample(&src, 16, 4, 4, 2, &mut out), (2, 2));
        assert_eq!(&out[..4], &[30, 20, 10, 255]);
    }
}
