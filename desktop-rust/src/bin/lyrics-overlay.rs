#![windows_subsystem = "windows"]

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CursorIcon, FontData, FontDefinitions, FontFamily,
    FontId, Galley, Pos2, Rect, Rounding, Sense, Shape, Stroke, TextureHandle, TextureOptions,
    Vec2,
};

#[cfg(target_os = "windows")]
mod backdrop_blur {
    use std::ffi::c_void;

    type Hwnd = isize;
    type Hdc = isize;
    type Hbitmap = isize;
    type Hgdiobj = isize;
    type Bool = i32;

    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    const SRCCOPY: u32 = 0x00CC_0020;
    const HALFTONE: i32 = 4;
    const DIB_RGB_COLORS: u32 = 0;

    #[repr(C)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[repr(C)]
    struct BitmapInfo {
        bmi_header: BitmapInfoHeader,
        bmi_colors: [u32; 1],
    }

    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(class_name: *const u16, window_name: *const u16) -> Hwnd;
        fn SetWindowDisplayAffinity(hwnd: Hwnd, affinity: u32) -> Bool;
        fn GetWindowRect(hwnd: Hwnd, rect: *mut WinRect) -> Bool;
        fn GetDC(hwnd: Hwnd) -> Hdc;
        fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
        fn DeleteDC(hdc: Hdc) -> Bool;
        fn CreateDIBSection(
            hdc: Hdc,
            pbmi: *const BitmapInfo,
            usage: u32,
            ppv_bits: *mut *mut c_void,
            h_section: isize,
            offset: u32,
        ) -> Hbitmap;
        fn SelectObject(hdc: Hdc, h: Hgdiobj) -> Hgdiobj;
        fn DeleteObject(ho: Hgdiobj) -> Bool;
        fn SetStretchBltMode(hdc: Hdc, mode: i32) -> i32;
        fn StretchBlt(
            hdc_dest: Hdc,
            x_dest: i32,
            y_dest: i32,
            w_dest: i32,
            h_dest: i32,
            hdc_src: Hdc,
            x_src: i32,
            y_src: i32,
            w_src: i32,
            h_src: i32,
            rop: u32,
        ) -> Bool;
    }

    pub fn find_overlay_hwnd() -> isize {
        let title: Vec<u16> = "Cobra Audio Overlay\0".encode_utf16().collect();
        unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) }
    }

    pub fn set_exclude_from_capture(hwnd: isize, exclude: bool) -> bool {
        if hwnd == 0 {
            return false;
        }
        let flag = if exclude { WDA_EXCLUDEFROMCAPTURE } else { 0 };
        unsafe { SetWindowDisplayAffinity(hwnd, flag) != 0 }
    }

    fn box_blur_h(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
        let inv = 1.0_f32 / ((r * 2 + 1) as f32);
        for y in 0..h {
            let row = y * w;
            let mut sr = 0u32;
            let mut sg = 0u32;
            let mut sb = 0u32;
            for dx in -(r as isize)..=(r as isize) {
                let x = dx.clamp(0, (w - 1) as isize) as usize;
                let idx = (row + x) * 4;
                sr += src[idx] as u32;
                sg += src[idx + 1] as u32;
                sb += src[idx + 2] as u32;
            }
            for x in 0..w {
                let out_idx = (row + x) * 4;
                dst[out_idx] = (sr as f32 * inv).round().clamp(0.0, 255.0) as u8;
                dst[out_idx + 1] = (sg as f32 * inv).round().clamp(0.0, 255.0) as u8;
                dst[out_idx + 2] = (sb as f32 * inv).round().clamp(0.0, 255.0) as u8;
                dst[out_idx + 3] = 255;

                let x_sub = (x as isize - r as isize).clamp(0, (w - 1) as isize) as usize;
                let x_add = (x as isize + r as isize + 1).clamp(0, (w - 1) as isize) as usize;
                let i_sub = (row + x_sub) * 4;
                let i_add = (row + x_add) * 4;
                sr = sr + src[i_add] as u32 - src[i_sub] as u32;
                sg = sg + src[i_add + 1] as u32 - src[i_sub + 1] as u32;
                sb = sb + src[i_add + 2] as u32 - src[i_sub + 2] as u32;
            }
        }
    }

    fn box_blur_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
        let inv = 1.0_f32 / ((r * 2 + 1) as f32);
        for x in 0..w {
            let mut sr = 0u32;
            let mut sg = 0u32;
            let mut sb = 0u32;
            for dy in -(r as isize)..=(r as isize) {
                let y = dy.clamp(0, (h - 1) as isize) as usize;
                let idx = (y * w + x) * 4;
                sr += src[idx] as u32;
                sg += src[idx + 1] as u32;
                sb += src[idx + 2] as u32;
            }
            for y in 0..h {
                let out_idx = (y * w + x) * 4;
                dst[out_idx] = (sr as f32 * inv).round().clamp(0.0, 255.0) as u8;
                dst[out_idx + 1] = (sg as f32 * inv).round().clamp(0.0, 255.0) as u8;
                dst[out_idx + 2] = (sb as f32 * inv).round().clamp(0.0, 255.0) as u8;
                dst[out_idx + 3] = 255;

                let y_sub = (y as isize - r as isize).clamp(0, (h - 1) as isize) as usize;
                let y_add = (y as isize + r as isize + 1).clamp(0, (h - 1) as isize) as usize;
                let i_sub = (y_sub * w + x) * 4;
                let i_add = (y_add * w + x) * 4;
                sr = sr + src[i_add] as u32 - src[i_sub] as u32;
                sg = sg + src[i_add + 1] as u32 - src[i_sub + 1] as u32;
                sb = sb + src[i_add + 2] as u32 - src[i_sub + 2] as u32;
            }
        }
    }

    fn apply_rounded_mask_rect(bytes: &mut [u8], w: usize, h: usize, radius: f32) {
        let wf = w as f32;
        let hf = h as f32;
        let r = radius.min(wf * 0.5).min(hf * 0.5);
        for y in 0..h {
            let py = y as f32 + 0.5;
            let dy = if py < r {
                r - py
            } else if py > hf - r {
                py - (hf - r)
            } else {
                0.0
            };
            if dy <= 0.0 {
                continue;
            }
            for x in 0..w {
                let px = x as f32 + 0.5;
                let dx = if px < r {
                    r - px
                } else if px > wf - r {
                    px - (wf - r)
                } else {
                    0.0
                };
                if dx > 0.0 {
                    let dist = (dx * dx + dy * dy).sqrt();
                    let idx = (y * w + x) * 4 + 3;
                    if dist > r + 0.75 {
                        bytes[idx] = 0;
                    } else if dist > r - 0.75 {
                        let cov = ((r + 0.75 - dist) / 1.5).clamp(0.0, 1.0);
                        bytes[idx] = (bytes[idx] as f32 * cov).round() as u8;
                    }
                }
            }
        }
    }

    fn apply_feathered_tint_mask(
        bytes: &mut [u8],
        w: usize,
        h: usize,
        tint_rgb: [u8; 3],
        tint_opacity: f32,
        feather_px: f32,
    ) {
        let wf = w as f32;
        let hf = h as f32;
        let r = (hf * 0.5).min(wf * 0.5).max(1.0);
        let f = feather_px.min(r).max(4.0);
        let inner_r = (r - f).max(0.0);
        let t = tint_opacity.clamp(0.0, 1.0);
        let inv_t = 1.0 - t;
        let tr = tint_rgb[0] as f32 * t;
        let tg = tint_rgb[1] as f32 * t;
        let tb = tint_rgb[2] as f32 * t;

        for y in 0..h {
            let py = y as f32 + 0.5;
            let dy = (py - hf * 0.5).abs();
            for x in 0..w {
                let px = x as f32 + 0.5;
                let dx = if px < r {
                    r - px
                } else if px > wf - r {
                    px - (wf - r)
                } else {
                    0.0
                };
                let dist = (dx * dx + dy * dy).sqrt();
                let u = ((dist - inner_r) / f).clamp(0.0, 1.0);
                let alpha_mask = 0.5 + 0.5 * (u * std::f32::consts::PI).cos();

                let idx = (y * w + x) * 4;
                bytes[idx] = (bytes[idx] as f32 * inv_t + tr).round().clamp(0.0, 255.0) as u8;
                bytes[idx + 1] = (bytes[idx + 1] as f32 * inv_t + tg).round().clamp(0.0, 255.0) as u8;
                bytes[idx + 2] = (bytes[idx + 2] as f32 * inv_t + tb).round().clamp(0.0, 255.0) as u8;
                bytes[idx + 3] = (255.0 * alpha_mask).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    pub fn build_feathered_tint_image(
        phys_w: i32,
        phys_h: i32,
        tint_rgb: [u8; 3],
        tint_opacity: f32,
    ) -> Option<(usize, usize, Vec<u8>)> {
        if phys_w < 16 || phys_h < 12 {
            return None;
        }
        let cap_w = ((phys_w / 2).clamp(64, 420)) as usize;
        let cap_h = ((phys_h / 2).clamp(16, 128)) as usize;
        let wf = cap_w as f32;
        let hf = cap_h as f32;
        let r = (hf * 0.5).min(wf * 0.5).max(1.0);
        let f = (hf * 0.44).clamp(6.0, 28.0).min(r);
        let inner_r = (r - f).max(0.0);
        let base_a = 255.0 * tint_opacity.clamp(0.0, 1.0);

        let mut rgba = vec![0u8; cap_w * cap_h * 4];
        for y in 0..cap_h {
            let py = y as f32 + 0.5;
            let dy = (py - hf * 0.5).abs();
            for x in 0..cap_w {
                let px = x as f32 + 0.5;
                let dx = if px < r {
                    r - px
                } else if px > wf - r {
                    px - (wf - r)
                } else {
                    0.0
                };
                let dist = (dx * dx + dy * dy).sqrt();
                let u = ((dist - inner_r) / f).clamp(0.0, 1.0);
                let alpha_mask = 0.5 + 0.5 * (u * std::f32::consts::PI).cos();
                let idx = (y * cap_w + x) * 4;
                rgba[idx] = tint_rgb[0];
                rgba[idx + 1] = tint_rgb[1];
                rgba[idx + 2] = tint_rgb[2];
                rgba[idx + 3] = (base_a * alpha_mask).round().clamp(0.0, 255.0) as u8;
            }
        }
        Some((cap_w, cap_h, rgba))
    }

    pub fn capture_blurred_bar(
        hwnd: isize,
        rel_left_px: i32,
        rel_top_px: i32,
        phys_w: i32,
        phys_h: i32,
        blur_radius_px: f32,
        corner_radius_px: f32,
    ) -> Option<(usize, usize, Vec<u8>)> {
        capture_blurred_region_inner(
            hwnd,
            rel_left_px,
            rel_top_px,
            phys_w,
            phys_h,
            48,
            blur_radius_px,
            corner_radius_px,
            None,
        )
    }

    pub fn capture_blurred_lyrics(
        hwnd: isize,
        rel_left_px: i32,
        rel_top_px: i32,
        phys_w: i32,
        phys_h: i32,
        blur_radius_px: f32,
        corner_radius_px: f32,
        feathered_tint: Option<([u8; 3], f32)>,
    ) -> Option<(usize, usize, Vec<u8>)> {
        capture_blurred_region_inner(
            hwnd,
            rel_left_px,
            rel_top_px,
            phys_w,
            phys_h,
            128,
            blur_radius_px,
            corner_radius_px,
            feathered_tint,
        )
    }

    fn capture_blurred_region_inner(
        hwnd: isize,
        rel_left_px: i32,
        rel_top_px: i32,
        phys_w: i32,
        phys_h: i32,
        max_cap_h: i32,
        blur_radius_px: f32,
        corner_radius_px: f32,
        feathered_tint: Option<([u8; 3], f32)>,
    ) -> Option<(usize, usize, Vec<u8>)> {
        if hwnd == 0 || phys_w < 16 || phys_h < 12 {
            return None;
        }
        let mut wr = WinRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe {
            if GetWindowRect(hwnd, &mut wr) == 0 {
                return None;
            }
        }
        let src_x = wr.left + rel_left_px;
        let src_y = wr.top + rel_top_px;
        let cap_w = ((phys_w / 2).clamp(64, 420)) as usize;
        let cap_h = ((phys_h / 2).clamp(16, max_cap_h)) as usize;

        unsafe {
            let screen_dc = GetDC(0);
            if screen_dc == 0 {
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc == 0 {
                ReleaseDC(0, screen_dc);
                return None;
            }
            let bmi = BitmapInfo {
                bmi_header: BitmapInfoHeader {
                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    bi_width: cap_w as i32,
                    bi_height: -(cap_h as i32), // top-down DIB
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: 0,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                bmi_colors: [0],
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0);
            if hbmp == 0 || bits.is_null() {
                DeleteDC(mem_dc);
                ReleaseDC(0, screen_dc);
                return None;
            }
            let old = SelectObject(mem_dc, hbmp);
            SetStretchBltMode(mem_dc, HALFTONE);
            let ok = StretchBlt(
                mem_dc,
                0,
                0,
                cap_w as i32,
                cap_h as i32,
                screen_dc,
                src_x,
                src_y,
                phys_w,
                phys_h,
                SRCCOPY,
            );
            let mut rgba = Vec::new();
            if ok != 0 {
                let len = cap_w * cap_h * 4;
                let raw = std::slice::from_raw_parts(bits as *const u8, len);
                rgba.resize(len, 255);
                for i in (0..len).step_by(4) {
                    rgba[i] = raw[i + 2];     // R
                    rgba[i + 1] = raw[i + 1]; // G
                    rgba[i + 2] = raw[i];     // B
                    rgba[i + 3] = 255;
                }
            }
            SelectObject(mem_dc, old);
            DeleteObject(hbmp);
            DeleteDC(mem_dc);
            ReleaseDC(0, screen_dc);

            if rgba.is_empty() || rgba.iter().step_by(4).all(|&r| r == rgba[0]) {
                return None;
            }

            let r = ((blur_radius_px * 0.45).round() as usize).clamp(1, 14);
            let mut tmp = vec![255u8; rgba.len()];
            // 2-pass separable box blur approximates smooth Gaussian blur
            box_blur_h(&rgba, &mut tmp, cap_w, cap_h, r);
            box_blur_v(&tmp, &mut rgba, cap_w, cap_h, r);
            box_blur_h(&rgba, &mut tmp, cap_w, cap_h, (r / 2).max(1));
            box_blur_v(&tmp, &mut rgba, cap_w, cap_h, (r / 2).max(1));

            if let Some((tint_rgb, tint_opacity)) = feathered_tint {
                let feather_px = (cap_h as f32 * 0.44).clamp(6.0, 28.0);
                apply_feathered_tint_mask(&mut rgba, cap_w, cap_h, tint_rgb, tint_opacity, feather_px);
            } else {
                let half_rad = (corner_radius_px * 0.5).max(2.0);
                apply_rounded_mask_rect(&mut rgba, cap_w, cap_h, half_rad);
            }
            Some((cap_w, cap_h, rgba))
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod backdrop_blur {
    pub fn find_overlay_hwnd() -> isize { 0 }
    pub fn set_exclude_from_capture(_hwnd: isize, _exclude: bool) -> bool { false }
    pub fn build_feathered_tint_image(
        _phys_w: i32,
        _phys_h: i32,
        _tint_rgb: [u8; 3],
        _tint_opacity: f32,
    ) -> Option<(usize, usize, Vec<u8>)> {
        None
    }
    pub fn capture_blurred_bar(
        _hwnd: isize,
        _rel_left_px: i32,
        _rel_top_px: i32,
        _phys_w: i32,
        _phys_h: i32,
        _blur_radius_px: f32,
        _corner_radius_px: f32,
    ) -> Option<(usize, usize, Vec<u8>)> {
        None
    }
    pub fn capture_blurred_lyrics(
        _hwnd: isize,
        _rel_left_px: i32,
        _rel_top_px: i32,
        _phys_w: i32,
        _phys_h: i32,
        _blur_radius_px: f32,
        _corner_radius_px: f32,
        _feathered_tint: Option<([u8; 3], f32)>,
    ) -> Option<(usize, usize, Vec<u8>)> {
        None
    }
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct WinPoint {
    x: i32,
    y: i32,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct WinHitRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[cfg(target_os = "windows")]
extern "system" {
    fn GetAsyncKeyState(vKey: i32) -> i16;
    fn GetCursorPos(lpPoint: *mut WinPoint) -> i32;
    fn GetWindowRect(hwnd: isize, lpRect: *mut WinHitRect) -> i32;
}

#[cfg(target_os = "windows")]
fn is_cursor_in_rects(hwnd: isize, r1: Option<Rect>, r2: Option<Rect>, ppp: f32) -> bool {
    if hwnd == 0 {
        return true;
    }
    unsafe {
        let mut pt = WinPoint { x: 0, y: 0 };
        let mut wr = WinHitRect { left: 0, top: 0, right: 0, bottom: 0 };
        if GetCursorPos(&mut pt) == 0 || GetWindowRect(hwnd, &mut wr) == 0 {
            return true;
        }
        let pad = 6.0;
        let px = pt.x as f32;
        let py = pt.y as f32;
        let hit = |rect: Rect| {
            let l = wr.left as f32 + (rect.min.x - pad) * ppp;
            let t = wr.top as f32 + (rect.min.y - pad) * ppp;
            let r = wr.left as f32 + (rect.max.x + pad) * ppp;
            let b = wr.top as f32 + (rect.max.y + pad) * ppp;
            px >= l && px <= r && py >= t && py <= b
        };
        r1.map(hit).unwrap_or(false) || r2.map(hit).unwrap_or(false)
    }
}

#[cfg(not(target_os = "windows"))]
fn is_cursor_in_rects(_hwnd: isize, _r1: Option<Rect>, _r2: Option<Rect>, _ppp: f32) -> bool {
    true
}

#[cfg(target_os = "windows")]
fn parse_vk(token: &str) -> Option<i32> {
    let t = token.trim().to_ascii_uppercase();
    if t.len() == 1 {
        let b = t.as_bytes()[0];
        if b.is_ascii_alphanumeric() {
            return Some(b as i32);
        }
    }
    if let Some(num) = t.strip_prefix('F') {
        if let Ok(n) = num.parse::<i32>() {
            if (1..=12).contains(&n) {
                return Some(0x70 + n - 1);
            }
        }
    }
    match t.as_str() {
        "SPACE" | " " => Some(0x20),
        "TAB" => Some(0x09),
        "INSERT" => Some(0x2D),
        "DELETE" => Some(0x2E),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
fn is_custom_hotkey_down(hotkey: &str) -> bool {
    let mut need_ctrl = false;
    let mut need_alt = false;
    let mut need_shift = false;
    let mut main_vk: Option<i32> = None;
    for part in hotkey.split('+') {
        let p = part.trim().to_ascii_lowercase();
        match p.as_str() {
            "ctrl" | "control" => need_ctrl = true,
            "alt" => need_alt = true,
            "shift" => need_shift = true,
            _ => main_vk = parse_vk(part),
        }
    }
    let Some(vk) = main_vk else {
        return false;
    };
    unsafe {
        let down = |k: i32| (GetAsyncKeyState(k) as u16 & 0x8000) != 0;
        if need_ctrl != down(0x11) {
            return false;
        }
        if need_alt != down(0x12) {
            return false;
        }
        if need_shift != down(0x10) {
            return false;
        }
        down(vk)
    }
}

#[cfg(not(target_os = "windows"))]
fn is_custom_hotkey_down(_hotkey: &str) -> bool {
    false
}

#[cfg(target_os = "windows")]
fn is_toggle_hotkey_down() -> bool {
    // Ctrl + Shift + L  OR  Alt + O
    unsafe {
        let ctrl = (GetAsyncKeyState(0x11) as u16 & 0x8000) != 0;
        let shift = (GetAsyncKeyState(0x10) as u16 & 0x8000) != 0;
        let key_l = (GetAsyncKeyState(0x4C) as u16 & 0x8000) != 0;
        let alt = (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0;
        let key_o = (GetAsyncKeyState(0x4F) as u16 & 0x8000) != 0;
        (ctrl && shift && key_l) || (alt && key_o)
    }
}

#[cfg(not(target_os = "windows"))]
fn is_toggle_hotkey_down() -> bool {
    false
}

#[derive(Clone, PartialEq)]
struct WordEntry {
    text: String,
    state: u8, // 0 = upcoming, 1 = spoken, 2 = active
}

#[derive(Clone, PartialEq)]
struct OverlayFeed {
    active: bool,
    playing: bool,
    loading: bool,
    title: String,
    artist: String,
    cover_version: u64,
    prev: String,
    curr: String,
    curr2: String,
    sub_curr: String,
    next: String,
    words: Vec<WordEntry>,
    words2: Vec<WordEntry>,
    pos: String,
    bar_width: f32,
    scale: f32,
    opacity: f32,
    show_prev_next: bool,
    dof_blur: bool,
    lyrics_style: String,
    anim_style: String,
    click_through: bool,
    click_through_hotkey: String,
    show_bg: bool,
    glass_effect: bool,
    real_blur: bool,
    blur_radius: f32,
    bar_radius: f32,
    bg_color: [u8; 3],
    bg_opacity: f32,
    show_outline: bool,
    outline_color: [u8; 3],
    text_color: [u8; 3],
    active_color: [u8; 3],
    text_shadow: bool,
    shadow_strength: f32,
    text_glow: bool,
    text_outline: bool,
    show_spectrum: bool,
    spectrum_style: String,
    spectrum_bars: usize,
    spectrum_gain: f32,
    spectrum_color: [u8; 3],
    lyrics_bg: bool,
    lyrics_bg_mode: String,
    lyrics_bg_opacity: f32,
    show_controls: bool,
    reset_pos_token: u64,
    ad_active: bool,
    ad_skippable: bool,
}

impl Default for OverlayFeed {
    fn default() -> Self {
        Self {
            active: false,
            playing: false,
            loading: false,
            title: String::new(),
            artist: String::new(),
            cover_version: 0,
            prev: String::new(),
            curr: "Menunggu musik...".to_string(),
            curr2: String::new(),
            sub_curr: String::new(),
            next: String::new(),
            words: Vec::new(),
            words2: Vec::new(),
            pos: "top".to_string(),
            bar_width: 460.0,
            scale: 1.15,
            opacity: 0.95,
            show_prev_next: true,
            dof_blur: false,
            lyrics_style: "cinema".to_string(),
            anim_style: "apple".to_string(),
            click_through: false,
            click_through_hotkey: "Alt+T".to_string(),
            show_bg: true,
            glass_effect: true,
            real_blur: true,
            blur_radius: 10.0,
            bar_radius: 16.0,
            bg_color: [15, 16, 20],
            bg_opacity: 0.68,
            show_outline: true,
            outline_color: [255, 255, 255],
            text_color: [255, 255, 255],
            active_color: [125, 211, 252],
            text_shadow: true,
            shadow_strength: 0.65,
            text_glow: false,
            text_outline: false,
            show_spectrum: true,
            spectrum_style: "pill".to_string(),
            spectrum_bars: 7,
            spectrum_gain: 1.35,
            spectrum_color: [255, 255, 255],
            lyrics_bg: false,
            lyrics_bg_mode: "feather".to_string(),
            lyrics_bg_opacity: 0.45,
            show_controls: true,
            reset_pos_token: 0,
            ad_active: false,
            ad_skippable: false,
        }
    }
}

fn parse_hex_color(s: &str, fallback: [u8; 3]) -> [u8; 3] {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        ) {
            return [r, g, b];
        }
    }
    fallback
}

fn http_get_bytes(path: &str) -> Option<Vec<u8>> {
    let addr: SocketAddr = "127.0.0.1:19847".parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(450)));
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:19847\r\nConnection: close\r\n\r\n",
        path
    );
    stream.write_all(req.as_bytes()).ok()?;

    let mut raw = Vec::with_capacity(4096);
    let _ = stream.read_to_end(&mut raw);
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)?;
    let header_str = String::from_utf8_lossy(&raw[..sep]);
    let body = &raw[sep..];
    if header_str.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        let mut decoded = Vec::with_capacity(body.len());
        let mut idx = 0usize;
        while idx < body.len() {
            let Some(rel_crlf) = body[idx..].windows(2).position(|w| w == b"\r\n") else {
                break;
            };
            let size_str = String::from_utf8_lossy(&body[idx..idx + rel_crlf]);
            let size_hex = size_str.split(';').next().unwrap_or("").trim();
            let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
                break;
            };
            idx += rel_crlf + 2;
            if chunk_len == 0 || idx + chunk_len > body.len() {
                break;
            }
            decoded.extend_from_slice(&body[idx..idx + chunk_len]);
            idx += chunk_len + 2;
        }
        return Some(decoded);
    }
    Some(body.to_vec())
}

fn fetch_bass_spectrum(gain: f32, num_bars: usize) -> Option<[f32; 12]> {
    let addr: SocketAddr = "127.0.0.1:19848".parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(80)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(120)));
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:19848\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut raw = Vec::with_capacity(8192);
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    let freq_pos = text.find("\"freq\":[")?;
    let rest = &text[freq_pos + 8..];
    let end_pos = rest.find(']')?;
    let nums_str = &rest[..end_pos];

    // Take first 256 FFT bins (Sub-bass ~20Hz up to High Voice ~4.5kHz) and group logarithmically
    let mut bins = [0.0_f32; 256];
    let mut count = 0usize;
    for part in nums_str.split(',').take(256) {
        if let Ok(v) = part.trim().parse::<f32>() {
            bins[count] = v / 255.0;
            count += 1;
        }
    }
    if count < 12 {
        return None;
    }
    let nb = num_bars.clamp(3, 12);
    let mut out = [0.0_f32; 12];
    let min_bin = 1.0_f32;
    let max_bin = (count as f32).max(16.0);
    for i in 0..nb {
        let t0 = (i as f32) / (nb as f32);
        let t1 = ((i + 1) as f32) / (nb as f32);
        let s = (min_bin * (max_bin / min_bin).powf(t0)).floor() as usize;
        let e = ((min_bin * (max_bin / min_bin).powf(t1)).ceil() as usize)
            .max(s + 1)
            .min(count);
        let mut peak = 0.0_f32;
        let mut sum = 0.0_f32;
        for &v in &bins[s..e] {
            sum += v;
            if v > peak {
                peak = v;
            }
        }
        let avg = sum / (e - s).max(1) as f32;
        let raw_lvl = (avg * 0.45 + peak * 0.55).clamp(0.0, 1.0);
        // Perceptual boost + slight high-band tilt so mid/high voice bars move vividly alongside bass
        let tilt = 1.0 + (i as f32 / nb.max(1) as f32) * 0.65;
        out[i] = (raw_lvl.powf(0.75) * gain * tilt).clamp(0.0, 1.0);
    }
    Some(out)
}

fn send_bridge_get(path: String) {
    thread::spawn(move || {
        let _ = http_get_bytes(&path);
    });
}

fn send_media_cmd(cmd: &'static str) {
    send_bridge_get(format!("/api/control?cmd={}", cmd));
}

fn fetch_overlay_feed() -> Option<OverlayFeed> {
    let bytes = http_get_bytes("/api/overlay-feed")?;
    let body = String::from_utf8_lossy(&bytes);

    let mut feed = OverlayFeed::default();
    for line in body.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k {
                "active" => feed.active = v == "1",
                "playing" => feed.playing = v == "1",
                "loading" => feed.loading = v == "1",
                "title" => feed.title = v.to_string(),
                "artist" => feed.artist = v.to_string(),
                "cover_version" => feed.cover_version = v.parse::<u64>().unwrap_or(0),
                "prev" => feed.prev = v.to_string(),
                "curr" => feed.curr = v.to_string(),
                "curr2" => feed.curr2 = v.to_string(),
                "sub_curr" => feed.sub_curr = v.to_string(),
                "next" => feed.next = v.to_string(),
                "pos" => feed.pos = v.to_string(),
                "bar_w" => feed.bar_width = v.parse::<f32>().unwrap_or(460.0).clamp(320.0, 760.0),
                "scale" => feed.scale = v.parse::<f32>().unwrap_or(1.15).clamp(0.7, 2.2),
                "opacity" => feed.opacity = v.parse::<f32>().unwrap_or(0.95).clamp(0.25, 1.0),
                "show_prev_next" => feed.show_prev_next = v == "1",
                "dof_blur" => feed.dof_blur = v == "1",
                "lyrics_style" => feed.lyrics_style = v.to_string(),
                "anim_style" => feed.anim_style = v.to_string(),
                "click_through" => feed.click_through = v == "1",
                "click_through_hotkey" => {
                    if !v.is_empty() {
                        feed.click_through_hotkey = v.to_string();
                    }
                }
                "show_bg" => feed.show_bg = v == "1",
                "glass_effect" => feed.glass_effect = v == "1",
                "real_blur" => feed.real_blur = v == "1",
                "blur_radius" => feed.blur_radius = v.parse::<f32>().unwrap_or(10.0).clamp(2.0, 24.0),
                "bar_radius" => feed.bar_radius = v.parse::<f32>().unwrap_or(16.0).clamp(4.0, 28.0),
                "bg_color" => feed.bg_color = parse_hex_color(v, [15, 16, 20]),
                "bg_opacity" => feed.bg_opacity = v.parse::<f32>().unwrap_or(0.68).clamp(0.0, 1.0),
                "show_outline" => feed.show_outline = v == "1",
                "outline_color" => feed.outline_color = parse_hex_color(v, [255, 255, 255]),
                "text_color" => feed.text_color = parse_hex_color(v, [255, 255, 255]),
                "active_color" => feed.active_color = parse_hex_color(v, [125, 211, 252]),
                "text_shadow" => feed.text_shadow = v == "1",
                "shadow_strength" => feed.shadow_strength = v.parse::<f32>().unwrap_or(0.65).clamp(0.0, 1.0),
                "text_glow" => feed.text_glow = v == "1",
                "text_outline" => feed.text_outline = v == "1",
                "show_spectrum" => feed.show_spectrum = v == "1",
                "spectrum_style" => feed.spectrum_style = v.to_string(),
                "spectrum_bars" => feed.spectrum_bars = v.parse::<usize>().unwrap_or(7).clamp(3, 12),
                "spectrum_gain" => feed.spectrum_gain = v.parse::<f32>().unwrap_or(1.35).clamp(0.5, 3.0),
                "spectrum_color" => feed.spectrum_color = parse_hex_color(v, [255, 255, 255]),
                "lyrics_bg" => feed.lyrics_bg = v == "1",
                "lyrics_bg_mode" => {
                    if !v.is_empty() {
                        feed.lyrics_bg_mode = v.to_string();
                    }
                }
                "lyrics_bg_opacity" => feed.lyrics_bg_opacity = v.parse::<f32>().unwrap_or(0.45).clamp(0.0, 1.0),
                "show_controls" => feed.show_controls = v == "1",
                "reset_pos_token" => feed.reset_pos_token = v.parse::<u64>().unwrap_or(0),
                "ad_active" => feed.ad_active = v == "1",
                "ad_skippable" => feed.ad_skippable = v == "1",
                "words" => {
                    feed.words.clear();
                    if !v.is_empty() {
                        for item in v.split('\t') {
                            if let Some((wt, ws)) = item.split_once('\x1f') {
                                if !wt.is_empty() {
                                    feed.words.push(WordEntry {
                                        text: wt.to_string(),
                                        state: ws.parse::<u8>().unwrap_or(0),
                                    });
                                }
                            }
                        }
                    }
                }
                "words2" => {
                    feed.words2.clear();
                    if !v.is_empty() {
                        for item in v.split('\t') {
                            if let Some((wt, ws)) = item.split_once('\x1f') {
                                if !wt.is_empty() {
                                    feed.words2.push(WordEntry {
                                        text: wt.to_string(),
                                        state: ws.parse::<u8>().unwrap_or(0),
                                    });
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Some(feed)
}

fn install_app_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let regular_candidates = [
        r"assets\fonts\Satoshi-Regular.ttf",
        r"assets\fonts\Satoshi-Medium.ttf",
        r"C:\Windows\Fonts\Satoshi-Regular.ttf",
        r"C:\Windows\Fonts\SegUIVar.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ];
    let bold_candidates = [
        r"assets\fonts\Satoshi-Bold.ttf",
        r"assets\fonts\Satoshi-Black.ttf",
        r"C:\Windows\Fonts\Satoshi-Bold.ttf",
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\SegUIVar.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
    ];

    for path in regular_candidates {
        if let Ok(bytes) = fs::read(path) {
            fonts
                .font_data
                .insert("app_regular".to_owned(), FontData::from_owned(bytes));
            if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
                fam.insert(0, "app_regular".to_owned());
            }
            break;
        }
    }

    let mut bold_loaded = false;
    for path in bold_candidates {
        if let Ok(bytes) = fs::read(path) {
            fonts
                .font_data
                .insert("app_bold".to_owned(), FontData::from_owned(bytes));
            fonts
                .families
                .insert(FontFamily::Name("bold".into()), vec!["app_bold".to_owned()]);
            bold_loaded = true;
            break;
        }
    }
    if !bold_loaded {
        fonts.families.insert(
            FontFamily::Name("bold".into()),
            fonts
                .families
                .get(&FontFamily::Proportional)
                .cloned()
                .unwrap_or_default(),
        );
    }

    // CJK (Chinese / Japanese / Korean) fallback fonts so foreign lyrics never render as boxes
    let cjk_candidates = [
        ("cjk_zh", r"C:\Windows\Fonts\msyh.ttc"),
        ("cjk_jp", r"C:\Windows\Fonts\YuGothM.ttc"),
        ("cjk_kr", r"C:\Windows\Fonts\malgun.ttf"),
    ];
    for (name, path) in cjk_candidates {
        if let Ok(bytes) = fs::read(path) {
            fonts
                .font_data
                .insert(name.to_owned(), FontData::from_owned(bytes));
            if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
                fam.push(name.to_owned());
            }
            if let Some(fam) = fonts.families.get_mut(&FontFamily::Name("bold".into())) {
                fam.push(name.to_owned());
            }
        }
    }

    ctx.set_fonts(fonts);
}

fn bold_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

fn reg_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{}…", head)
    }
}

/// Smooth cubic-bezier(0.22, 1, 0.36, 1)-like ease-out curve
fn ease_out_expo_like(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    1.0 - (1.0 - c).powi(3)
}

fn ease_in_out_cubic(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    // Smooth cosine ease-in-out for fluid, non-stiff motion
    0.5 - 0.5 * (c * std::f32::consts::PI).cos()
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

fn lerp_rgb(a: [u8; 3], b: [u8; 3], t: f32, alpha: u8) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    Color32::from_rgba_unmultiplied(
        lerp(a[0] as f32, b[0] as f32, t).round() as u8,
        lerp(a[1] as f32, b[1] as f32, t).round() as u8,
        lerp(a[2] as f32, b[2] as f32, t).round() as u8,
        alpha,
    )
}

fn apply_rounded_mask_96(bytes: &mut [u8], radius: f32) {
    let size = 96.0_f32;
    let r = radius;
    for y in 0..96 {
        for x in 0..96 {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let dx = if px < r {
                r - px
            } else if px > size - r {
                px - (size - r)
            } else {
                0.0
            };
            let dy = if py < r {
                r - py
            } else if py > size - r {
                py - (size - r)
            } else {
                0.0
            };
            if dx > 0.0 && dy > 0.0 {
                let dist = (dx * dx + dy * dy).sqrt();
                if dist > r + 0.75 {
                    bytes[(y * 96 + x) * 4 + 3] = 0;
                } else if dist > r - 0.75 {
                    let cov = ((r + 0.75 - dist) / 1.5).clamp(0.0, 1.0);
                    let idx = (y * 96 + x) * 4 + 3;
                    bytes[idx] = (bytes[idx] as f32 * cov).round() as u8;
                }
            }
        }
    }
}

fn draw_icon_prev(painter: &egui::Painter, c: Pos2, col: Color32) {
    let bar = Rect::from_center_size(Pos2::new(c.x - 4.2, c.y), Vec2::new(1.8, 9.5));
    painter.rect_filled(bar, Rounding::same(0.9), col);
    let tri = vec![
        Pos2::new(c.x - 2.2, c.y),
        Pos2::new(c.x + 4.8, c.y - 4.8),
        Pos2::new(c.x + 4.8, c.y + 4.8),
    ];
    painter.add(Shape::convex_polygon(tri, col, Stroke::NONE));
}

fn draw_icon_next(painter: &egui::Painter, c: Pos2, col: Color32) {
    let tri = vec![
        Pos2::new(c.x + 2.2, c.y),
        Pos2::new(c.x - 4.8, c.y - 4.8),
        Pos2::new(c.x - 4.8, c.y + 4.8),
    ];
    painter.add(Shape::convex_polygon(tri, col, Stroke::NONE));
    let bar = Rect::from_center_size(Pos2::new(c.x + 4.2, c.y), Vec2::new(1.8, 9.5));
    painter.rect_filled(bar, Rounding::same(0.9), col);
}

fn draw_icon_play(painter: &egui::Painter, c: Pos2, col: Color32) {
    let tri = vec![
        Pos2::new(c.x - 3.3, c.y - 5.2),
        Pos2::new(c.x + 5.2, c.y),
        Pos2::new(c.x - 3.3, c.y + 5.2),
    ];
    painter.add(Shape::convex_polygon(tri, col, Stroke::NONE));
}

fn draw_icon_pause(painter: &egui::Painter, c: Pos2, col: Color32) {
    let left = Rect::from_center_size(Pos2::new(c.x - 2.7, c.y), Vec2::new(2.6, 9.6));
    let right = Rect::from_center_size(Pos2::new(c.x + 2.7, c.y), Vec2::new(2.6, 9.6));
    painter.rect_filled(left, Rounding::same(1.0), col);
    painter.rect_filled(right, Rounding::same(1.0), col);
}

fn draw_icon_studio(painter: &egui::Painter, c: Pos2, col: Color32) {
    let frame = Rect::from_center_size(c, Vec2::new(12.0, 10.2));
    painter.rect_stroke(frame, Rounding::same(2.4), Stroke::new(1.4_f32, col));
    painter.line_segment(
        [
            Pos2::new(frame.left() + 0.8, frame.top() + 3.2),
            Pos2::new(frame.right() - 0.8, frame.top() + 3.2),
        ],
        Stroke::new(1.1_f32, col),
    );
    let b1 = Rect::from_min_max(
        Pos2::new(c.x - 3.2, c.y + 0.6),
        Pos2::new(c.x - 1.7, c.y + 3.4),
    );
    let b2 = Rect::from_min_max(
        Pos2::new(c.x - 0.7, c.y - 0.6),
        Pos2::new(c.x + 0.8, c.y + 3.4),
    );
    let b3 = Rect::from_min_max(
        Pos2::new(c.x + 1.8, c.y + 1.2),
        Pos2::new(c.x + 3.3, c.y + 3.4),
    );
    painter.rect_filled(b1, Rounding::same(0.5), col);
    painter.rect_filled(b2, Rounding::same(0.5), col);
    painter.rect_filled(b3, Rounding::same(0.5), col);
}

fn draw_icon_close(painter: &egui::Painter, c: Pos2, col: Color32) {
    let d = 4.2;
    let stroke = Stroke::new(1.65_f32, col);
    painter.line_segment([Pos2::new(c.x - d, c.y - d), Pos2::new(c.x + d, c.y + d)], stroke);
    painter.line_segment([Pos2::new(c.x + d, c.y - d), Pos2::new(c.x - d, c.y + d)], stroke);
}

fn draw_icon_note(painter: &egui::Painter, c: Pos2, col: Color32) {
    painter.circle_filled(Pos2::new(c.x - 3.5, c.y + 4.5), 2.7, col);
    painter.circle_filled(Pos2::new(c.x + 4.2, c.y + 3.2), 2.7, col);
    painter.line_segment(
        [Pos2::new(c.x - 1.3, c.y + 4.5), Pos2::new(c.x - 1.3, c.y - 5.5)],
        Stroke::new(1.8_f32, col),
    );
    painter.line_segment(
        [Pos2::new(c.x + 6.4, c.y + 3.2), Pos2::new(c.x + 6.4, c.y - 6.8)],
        Stroke::new(1.8_f32, col),
    );
    painter.line_segment(
        [Pos2::new(c.x - 1.8, c.y - 5.5), Pos2::new(c.x + 6.9, c.y - 6.8)],
        Stroke::new(2.4_f32, col),
    );
}

fn draw_galley_effects(
    painter: &egui::Painter,
    top_left: Pos2,
    galley: Arc<Galley>,
    main_color: Color32,
    shadow_alpha: u8,
    text_outline: bool,
    outline_alpha: u8,
    glow_col: Option<Color32>,
) {
    if text_outline && outline_alpha > 2 {
        let ol = Color32::from_rgba_unmultiplied(0, 0, 0, outline_alpha);
        for (dx, dy) in [(-1.0_f32, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)] {
            painter.galley(top_left + Vec2::new(dx, dy), Arc::clone(&galley), ol);
        }
    }
    if shadow_alpha > 2 {
        let sh = Color32::from_rgba_unmultiplied(0, 0, 0, shadow_alpha);
        painter.galley(top_left + Vec2::new(0.0, 1.8), Arc::clone(&galley), sh);
    }
    if let Some(gc) = glow_col {
        for (dx, dy) in [(-0.85_f32, -0.85), (0.85, 0.85)] {
            painter.galley(top_left + Vec2::new(dx, dy), Arc::clone(&galley), gc);
        }
    }
    painter.galley(top_left, galley, main_color);
}

fn layout_wrapped_centered(
    ctx: &egui::Context,
    text: &str,
    font: FontId,
    max_width: f32,
) -> Arc<Galley> {
    let mut job = egui::text::LayoutJob::simple(
        text.to_string(),
        font,
        Color32::PLACEHOLDER,
        max_width.max(120.0),
    );
    job.halign = Align::Center;
    ctx.fonts(|f| f.layout_job(job))
}

fn draw_wrapped_subline(
    ctx: &egui::Context,
    painter: &egui::Painter,
    cx: f32,
    cy: f32,
    max_width: f32,
    text: &str,
    font: FontId,
    rgb: [u8; 3],
    base_alpha: f32,
    shadow_strength: f32,
    text_outline: bool,
    soft_fade: bool,
) -> f32 {
    if text.is_empty() || base_alpha <= 0.01 {
        return 0.0;
    }
    let galley = layout_wrapped_centered(ctx, text, font, max_width);
    let size = galley.size();
    // With Align::Center, galley.rect is already centered around x = 0
    let anchor = Pos2::new(cx, cy - size.y * 0.5);

    let sh_a = (165.0 * shadow_strength * base_alpha).round().clamp(0.0, 255.0) as u8;
    let ol_a = (150.0 * base_alpha).round().clamp(0.0, 255.0) as u8;
    let main_a = if soft_fade {
        (105.0 * base_alpha).round().clamp(0.0, 255.0) as u8
    } else {
        (135.0 * base_alpha).round().clamp(0.0, 255.0) as u8
    };
    let main_col = Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], main_a);
    let glow_col = if soft_fade {
        let ga = (28.0 * base_alpha).round().clamp(0.0, 255.0) as u8;
        Some(Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], ga))
    } else {
        None
    };

    draw_galley_effects(
        painter,
        anchor,
        galley,
        main_col,
        sh_a,
        text_outline,
        ol_a,
        glow_col,
    );
    size.y
}

#[derive(Clone)]
struct WordAnim {
    state: u8,
    changed_at: Instant,
}

struct LyricsOverlayApp {
    state: Arc<Mutex<OverlayFeed>>,
    cover_rgba: Arc<Mutex<Option<(u64, Vec<u8>)>>>,
    bass_targets: Arc<Mutex<[f32; 12]>>,
    bass_levels: [f32; 12],
    hidden_by_hotkey: Arc<AtomicBool>,
    bar_hit_rect: Arc<Mutex<(Option<Rect>, Option<Rect>, f32)>>,
    cover_tex: Option<TextureHandle>,
    loaded_cover_ver: u64,
    backdrop_tex: Option<TextureHandle>,
    lyrics_backdrop_tex: Option<TextureHandle>,
    prev_backdrop_tex: Option<TextureHandle>,
    next_backdrop_tex: Option<TextureHandle>,
    last_feathered_sig: (i32, i32, [u8; 3], u8),
    overlay_hwnd: isize,
    capture_excluded: bool,
    last_backdrop_at: Instant,
    last_lyrics_backdrop_at: Instant,
    last_pos_mode: String,
    last_click_through: bool,
    last_hidden_state: bool,
    last_mon_size: Vec2,
    last_win_size: Vec2,
    last_reset_token: u64,
    user_moved: bool,
    optimistic_playing: Option<(bool, Instant)>,
    // Animation tracking matching app.js + style.css
    last_curr_text: String,
    last_prev_text: String,
    prev_outgoing_text: String,
    line_enter_at: Instant,
    word_anims: Vec<WordAnim>,
}

impl LyricsOverlayApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        state: Arc<Mutex<OverlayFeed>>,
        cover_rgba: Arc<Mutex<Option<(u64, Vec<u8>)>>>,
        hidden_by_hotkey: Arc<AtomicBool>,
        bar_hit_rect: Arc<Mutex<(Option<Rect>, Option<Rect>, f32)>>,
        bass_targets: Arc<Mutex<[f32; 12]>>,
    ) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        install_app_fonts(&cc.egui_ctx);
        Self {
            state,
            cover_rgba,
            bass_targets,
            bass_levels: [0.0; 12],
            hidden_by_hotkey,
            bar_hit_rect,
            cover_tex: None,
            loaded_cover_ver: 0,
            backdrop_tex: None,
            lyrics_backdrop_tex: None,
            prev_backdrop_tex: None,
            next_backdrop_tex: None,
            last_feathered_sig: (0, 0, [0, 0, 0], 0),
            overlay_hwnd: 0,
            capture_excluded: false,
            last_backdrop_at: Instant::now() - Duration::from_secs(1),
            last_lyrics_backdrop_at: Instant::now() - Duration::from_secs(1),
            last_pos_mode: String::new(),
            last_click_through: false,
            last_hidden_state: false,
            last_mon_size: Vec2::ZERO,
            last_win_size: Vec2::ZERO,
            last_reset_token: 0,
            user_moved: false,
            optimistic_playing: None,
            last_curr_text: String::new(),
            last_prev_text: String::new(),
            prev_outgoing_text: String::new(),
            line_enter_at: Instant::now() - Duration::from_secs(2),
            word_anims: Vec::new(),
        }
    }
}

impl eframe::App for LyricsOverlayApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let is_hidden = self.hidden_by_hotkey.load(Ordering::Relaxed);
        if is_hidden != self.last_hidden_state {
            self.last_hidden_state = is_hidden;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(!is_hidden));
            ctx.send_viewport_cmd(egui::ViewportCommand::MousePassthrough(
                is_hidden || self.last_click_through,
            ));
        }
        if is_hidden {
            return;
        }

        let feed = self.state.lock().unwrap().clone();
        let now = Instant::now();

        // Track line enter animation (0.48s lineRiseIn / 0.56s dynamic ease-in-out)
        if feed.curr != self.last_curr_text {
            self.prev_outgoing_text = self.last_prev_text.clone();
            self.last_prev_text = feed.prev.clone();
            self.last_curr_text = feed.curr.clone();
            self.line_enter_at = now;
            self.word_anims = feed
                .words
                .iter()
                .map(|w| WordAnim {
                    state: w.state,
                    changed_at: now,
                })
                .collect();
        } else if self.word_anims.len() != feed.words.len() {
            self.word_anims = feed
                .words
                .iter()
                .map(|w| WordAnim {
                    state: w.state,
                    changed_at: now,
                })
                .collect();
        } else {
            for (i, w) in feed.words.iter().enumerate() {
                if self.word_anims[i].state != w.state {
                    self.word_anims[i].state = w.state;
                    self.word_anims[i].changed_at = now;
                }
            }
        }

        // Determine if any animation is still running for 60fps vs idle efficiency
        let mut anim_running = now.duration_since(self.line_enter_at).as_secs_f32() < 0.62;
        if !anim_running {
            for wa in &self.word_anims {
                if now.duration_since(wa.changed_at).as_secs_f32() < 0.72 {
                    anim_running = true;
                    break;
                }
            }
        }
        if let Some((opt_val, at)) = self.optimistic_playing {
            if opt_val == feed.playing || at.elapsed() > Duration::from_millis(1200) {
                self.optimistic_playing = None;
            }
        }
        let effective_playing = self
            .optimistic_playing
            .map(|(v, _)| v)
            .unwrap_or(feed.playing);

        let mut spec_active = false;
        if feed.show_controls && feed.show_spectrum {
            let targets = *self.bass_targets.lock().unwrap();
            for i in 0..12 {
                let t = targets[i];
                let rate = if t > self.bass_levels[i] { 0.52 } else { 0.22 };
                self.bass_levels[i] += (t - self.bass_levels[i]) * rate;
                if self.bass_levels[i] > 0.008 || t > 0.008 {
                    spec_active = true;
                }
            }
        } else {
            for i in 0..12 {
                self.bass_levels[i] *= 0.80;
            }
        }

        if anim_running || feed.loading {
            ctx.request_repaint();
        } else if spec_active {
            ctx.request_repaint_after(Duration::from_millis(16));
        }

        // Update album cover texture if a new 96x96 RGBA thumbnail arrived
        if let Some((ver, mut bytes)) = self.cover_rgba.lock().unwrap().take() {
            if bytes.len() == 96 * 96 * 4 {
                apply_rounded_mask_96(&mut bytes, 18.0);
                let img = ColorImage::from_rgba_unmultiplied([96, 96], &bytes);
                self.cover_tex = Some(ctx.load_texture(
                    "overlay_cover",
                    img,
                    TextureOptions::LINEAR,
                ));
                self.loaded_cover_ver = ver;
            }
        }
        if feed.cover_version == 0 && self.loaded_cover_ver != 0 {
            self.cover_tex = None;
            self.loaded_cover_ver = 0;
        }

        if feed.reset_pos_token != self.last_reset_token {
            self.last_reset_token = feed.reset_pos_token;
            self.user_moved = false;
        }

        let mon_size = ctx
            .input(|i| i.viewport().monitor_size)
            .unwrap_or(Vec2::new(1920.0, 1080.0));
        let min_content_w = if feed.show_controls {
            feed.bar_width + 24.0
        } else {
            (420.0 * feed.scale.clamp(0.85, 1.25)).max(360.0)
        };
        let win_w = min_content_w.min(mon_size.x - 32.0).max(340.0);
        let est_curr_chars = feed.curr.chars().count() as f32;
        let est_chars_per_line = ((win_w - 36.0) / (11.5 * feed.scale)).max(16.0);
        let est_extra_lines = ((est_curr_chars / est_chars_per_line).ceil() - 1.0).clamp(0.0, 2.0)
            + if !feed.curr2.is_empty() { 1.0 } else { 0.0 };
        let extra_h = est_extra_lines * (26.0 * feed.scale);
        let pn_h = if feed.show_prev_next { 44.0 } else { 0.0 };
        let ad_h = if feed.ad_skippable { 34.0 } else { 0.0 };
        let win_h = if feed.show_controls {
            (132.0 + pn_h + ad_h + 28.0 * feed.scale + extra_h).clamp(156.0, 360.0)
        } else {
            (72.0 + pn_h + ad_h + 28.0 * feed.scale + extra_h).clamp(108.0, 290.0)
        };
        let target_win_size = Vec2::new(win_w, win_h);

        if (!self.user_moved && self.last_mon_size != mon_size) || self.last_pos_mode != feed.pos {
            self.last_pos_mode = feed.pos.clone();
            self.last_mon_size = mon_size;
            self.last_win_size = target_win_size;
            let x = (mon_size.x - win_w) * 0.5;
            let y = match feed.pos.as_str() {
                "bottom" => (mon_size.y - win_h - 36.0).max(16.0),
                "center" => (mon_size.y - win_h) * 0.5,
                _ => 18.0,
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(target_win_size));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2::new(x, y)));
        } else if (self.last_win_size - target_win_size).length_sq() > 4.0 {
            self.last_win_size = target_win_size;
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(target_win_size));
        }

        if self.last_click_through != feed.click_through {
            self.last_click_through = feed.click_through;
            if feed.click_through {
                ctx.send_viewport_cmd(egui::ViewportCommand::MousePassthrough(true));
            }
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().inner_margin(0.0).fill(Color32::TRANSPARENT))
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                let painter = ui.painter();
                let cx = rect.center().x;
                let scale = feed.scale;
                let op = feed.opacity;

                let mut lyr_top_anchor = rect.top() + 18.0;
                let mut cur_bar_hit: Option<Rect> = None;
                let mut cur_ad_hit: Option<Rect> = None;

                // 1. Draggable & Clickable Control Center Pill
                if feed.show_controls {
                    let bar_w = feed.bar_width.clamp(320.0, 760.0).min(rect.width() - 16.0);
                    let bar_h = 54.0_f32;
                    let bar_rect = Rect::from_center_size(
                        Pos2::new(cx, rect.top() + 33.0),
                        Vec2::new(bar_w, bar_h),
                    );
                    cur_bar_hit = Some(bar_rect);
                    lyr_top_anchor = bar_rect.bottom() + 14.0;

                    let bar_rad = Rounding::same(feed.bar_radius.clamp(4.0, 28.0));
                    if feed.show_bg && feed.glass_effect {
                        // Subtle outer ambient shadow
                        painter.rect_filled(
                            bar_rect.expand(1.5).translate(Vec2::new(0.0, 2.0)),
                            bar_rad,
                            Color32::from_rgba_unmultiplied(0, 0, 0, (48.0 * op) as u8),
                        );
                    }

                    let bg_fill = if feed.show_bg {
                        let a = (255.0 * feed.bg_opacity * op).round().clamp(0.0, 255.0) as u8;
                        Color32::from_rgba_unmultiplied(
                            feed.bg_color[0],
                            feed.bg_color[1],
                            feed.bg_color[2],
                            a,
                        )
                    } else {
                        Color32::TRANSPARENT
                    };
                    let outline_stroke = if feed.show_outline {
                        let a = if feed.glass_effect {
                            (68.0 * op).round().clamp(0.0, 255.0) as u8
                        } else {
                            (48.0 * op).round().clamp(0.0, 255.0) as u8
                        };
                        Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(
                                feed.outline_color[0],
                                feed.outline_color[1],
                                feed.outline_color[2],
                                a,
                            ),
                        )
                    } else {
                        Stroke::NONE
                    };

                    // Real Backdrop Blur: capture live screen pixels behind bar_rect (excluding overlay itself)
                    let bar_blur_interval = Duration::from_millis(if effective_playing || anim_running || spec_active {
                        45
                    } else {
                        180
                    });
                    if feed.show_bg && feed.real_blur {
                        if self.overlay_hwnd == 0 {
                            self.overlay_hwnd = backdrop_blur::find_overlay_hwnd();
                        }
                        if self.overlay_hwnd != 0 && !self.capture_excluded {
                            self.capture_excluded =
                                backdrop_blur::set_exclude_from_capture(self.overlay_hwnd, true);
                        }
                        if !anim_running
                            && self.capture_excluded
                            && self.last_backdrop_at.elapsed() >= bar_blur_interval
                        {
                            self.last_backdrop_at = now;
                            let ppp = ctx.pixels_per_point();
                            let rel_l = (bar_rect.left() * ppp).round() as i32;
                            let rel_t = (bar_rect.top() * ppp).round() as i32;
                            let phys_w = (bar_rect.width() * ppp).round() as i32;
                            let phys_h = (bar_rect.height() * ppp).round() as i32;
                            if let Some((cw, ch, rgba)) = backdrop_blur::capture_blurred_bar(
                                self.overlay_hwnd,
                                rel_l,
                                rel_t,
                                phys_w,
                                phys_h,
                                feed.blur_radius,
                                feed.bar_radius * ppp,
                            ) {
                                let img = ColorImage::from_rgba_unmultiplied([cw, ch], &rgba);
                                if let Some(tex) = &mut self.backdrop_tex {
                                    tex.set(img, TextureOptions::LINEAR);
                                } else {
                                    self.backdrop_tex = Some(ctx.load_texture(
                                        "overlay_real_backdrop",
                                        img,
                                        TextureOptions::LINEAR,
                                    ));
                                }
                            }
                        }
                        if let Some(tex) = &self.backdrop_tex {
                            painter.image(
                                tex.id(),
                                bar_rect,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::from_rgba_unmultiplied(
                                    255,
                                    255,
                                    255,
                                    (255.0 * op).round().clamp(0.0, 255.0) as u8,
                                ),
                            );
                        }
                        ctx.request_repaint_after(bar_blur_interval);
                    } else {
                        if self.backdrop_tex.is_some() {
                            self.backdrop_tex = None;
                        }
                        if !feed.lyrics_bg && self.capture_excluded && self.overlay_hwnd != 0 {
                            backdrop_blur::set_exclude_from_capture(self.overlay_hwnd, false);
                            self.capture_excluded = false;
                        }
                    }

                    painter.rect(bar_rect, bar_rad, bg_fill, outline_stroke);

                    // Sleek animated loading bar along bottom edge of control pill during track/lyrics load
                    if feed.loading {
                        let t = ctx.input(|i| i.time) as f32;
                        let prog = (t * 1.45) % 1.0;
                        let track_left = bar_rect.left() + 14.0;
                        let track_right = bar_rect.right() - 14.0;
                        let track_w = (track_right - track_left).max(40.0);
                        let seg_w = (track_w * 0.28).max(36.0);
                        let seg_x = track_left + (track_w - seg_w) * (0.5 - 0.5 * (prog * std::f32::consts::TAU).cos());
                        let load_rect = Rect::from_min_size(
                            Pos2::new(seg_x, bar_rect.bottom() - 2.5),
                            Vec2::new(seg_w, 2.0),
                        );
                        painter.rect_filled(
                            load_rect,
                            Rounding::same(1.0),
                            Color32::from_rgba_unmultiplied(
                                feed.active_color[0],
                                feed.active_color[1],
                                feed.active_color[2],
                                (225.0 * op) as u8,
                            ),
                        );
                    }

                    // Album cover thumbnail
                    let cov_rect = Rect::from_min_size(
                        Pos2::new(bar_rect.left() + 8.0, bar_rect.top() + 7.0),
                        Vec2::splat(40.0),
                    );
                    if let Some(tex) = &self.cover_tex {
                        painter.image(
                            tex.id(),
                            cov_rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::from_rgba_unmultiplied(255, 255, 255, (255.0 * op) as u8),
                        );
                        painter.rect_stroke(
                            cov_rect,
                            Rounding::same(8.0),
                            Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(255, 255, 255, (36.0 * op) as u8),
                            ),
                        );
                    } else {
                        painter.rect_filled(
                            cov_rect,
                            Rounding::same(8.5),
                            Color32::from_rgba_unmultiplied(255, 255, 255, 22),
                        );
                        draw_icon_note(
                            painter,
                            cov_rect.center(),
                            Color32::from_rgba_unmultiplied(255, 255, 255, (185.0 * op) as u8),
                        );
                    }

                    // Track title & artist (dynamically fitted to custom bar_w & spectrum)
                    let text_left = cov_rect.right() + 10.0;
                    let nb_vis = feed.spectrum_bars.clamp(3, 12);
                    let spec_reserve = if feed.show_spectrum {
                        (nb_vis as f32) * 5.8 + 10.0
                    } else {
                        0.0
                    };
                    let max_title_chars = ((bar_w - 208.0 - spec_reserve).max(60.0) / 7.2).round() as usize;
                    let max_artist_chars = ((bar_w - 208.0 - spec_reserve).max(60.0) / 6.2).round() as usize;
                    let title_str = if feed.active && !feed.title.is_empty() {
                        truncate_str(&feed.title, max_title_chars.clamp(10, 64))
                    } else {
                        "Cobra Audio".to_string()
                    };
                    let artist_str = if feed.active && !feed.artist.is_empty() {
                        truncate_str(&feed.artist, max_artist_chars.clamp(12, 72))
                    } else {
                        "Geser bar untuk pindah • Alt+O".to_string()
                    };

                    painter.text(
                        Pos2::new(text_left, bar_rect.top() + 11.0),
                        Align2::LEFT_TOP,
                        title_str,
                        bold_font(13.0),
                        Color32::from_rgba_unmultiplied(
                            feed.text_color[0],
                            feed.text_color[1],
                            feed.text_color[2],
                            (245.0 * op) as u8,
                        ),
                    );
                    painter.text(
                        Pos2::new(text_left, bar_rect.top() + 29.0),
                        Align2::LEFT_TOP,
                        artist_str,
                        reg_font(11.0),
                        Color32::from_rgba_unmultiplied(
                            feed.text_color[0],
                            feed.text_color[1],
                            feed.text_color[2],
                            (165.0 * op) as u8,
                        ),
                    );

                    // Transport & action buttons on right side (crisp vector icons)
                    let btn_y = bar_rect.center().y;
                    let close_rect = Rect::from_center_size(Pos2::new(bar_rect.right() - 20.0, btn_y), Vec2::splat(24.0));
                    let studio_rect = Rect::from_center_size(Pos2::new(bar_rect.right() - 47.0, btn_y), Vec2::splat(24.0));
                    let next_rect = Rect::from_center_size(Pos2::new(bar_rect.right() - 76.0, btn_y), Vec2::splat(24.0));
                    let play_rect = Rect::from_center_size(Pos2::new(bar_rect.right() - 106.0, btn_y), Vec2::splat(28.0));
                    let prev_rect = Rect::from_center_size(Pos2::new(bar_rect.right() - 136.0, btn_y), Vec2::splat(24.0));

                    // Configurable 3-12 Bar Bass-to-High-Voice Spectrum (right before Prev button)
                    if feed.show_spectrum {
                        let nb = feed.spectrum_bars.clamp(3, 12);
                        let spec_right = prev_rect.left() - 10.0;
                        let bar_w_px = 3.0_f32;
                        let bar_gap = 2.6_f32;
                        let total_spec_w = (nb as f32) * bar_w_px + ((nb - 1) as f32) * bar_gap;
                        let spec_left = spec_right - total_spec_w;
                        let max_h = 24.0_f32;
                        let min_h = 3.5_f32;
                        let spec_col = Color32::from_rgba_unmultiplied(
                            feed.spectrum_color[0],
                            feed.spectrum_color[1],
                            feed.spectrum_color[2],
                            (235.0 * op) as u8,
                        );
                        for i in 0..nb {
                            let lvl = self.bass_levels[i].clamp(0.0, 1.0);
                            let h = min_h + (max_h - min_h) * lvl;
                            let bx = spec_left + i as f32 * (bar_w_px + bar_gap);
                            let r = if feed.spectrum_style == "bars" {
                                let bottom = btn_y + max_h * 0.5;
                                Rect::from_min_max(
                                    Pos2::new(bx, bottom - h),
                                    Pos2::new(bx + bar_w_px, bottom),
                                )
                            } else {
                                Rect::from_center_size(
                                    Pos2::new(bx + bar_w_px * 0.5, btn_y),
                                    Vec2::new(bar_w_px, h),
                                )
                            };
                            painter.rect_filled(r, Rounding::same(1.5), spec_col);
                        }
                    }

                    let draw_vec_btn = |r: Rect,
                                        filled: bool,
                                        id_str: &str,
                                        hint: &str,
                                        draw_fn: &dyn Fn(&egui::Painter, Pos2, Color32)|
                     -> bool {
                        let resp = ui
                            .interact(r, ui.id().with(id_str), Sense::click())
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(hint);
                        if filled {
                            let bg = if resp.hovered() {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 255)
                            } else {
                                Color32::from_rgba_unmultiplied(244, 246, 252, (242.0 * op) as u8)
                            };
                            painter.circle_filled(r.center(), 13.5, bg);
                            draw_fn(painter, r.center(), Color32::from_rgb(16, 17, 22));
                        } else {
                            if resp.hovered() {
                                painter.circle_filled(
                                    r.center(),
                                    12.0,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 34),
                                );
                            }
                            let icon_col = Color32::from_rgba_unmultiplied(
                                feed.text_color[0],
                                feed.text_color[1],
                                feed.text_color[2],
                                if resp.hovered() { 255 } else { (222.0 * op) as u8 },
                            );
                            draw_fn(painter, r.center(), icon_col);
                        }
                        resp.clicked()
                    };

                    if draw_vec_btn(prev_rect, false, "btn_prev", "Sebelumnya", &draw_icon_prev) {
                        send_media_cmd("prev");
                    }
                    let play_icon_fn: &dyn Fn(&egui::Painter, Pos2, Color32) = if effective_playing {
                        &draw_icon_pause
                    } else {
                        &draw_icon_play
                    };
                    if draw_vec_btn(play_rect, true, "btn_play", "Play / Pause", play_icon_fn) {
                        self.optimistic_playing = Some((!effective_playing, now));
                        send_media_cmd("playpause");
                    }
                    if draw_vec_btn(next_rect, false, "btn_next", "Selanjutnya", &draw_icon_next) {
                        send_media_cmd("next");
                    }
                    if draw_vec_btn(studio_rect, false, "btn_studio", "Buka Konsol Cobra", &draw_icon_studio) {
                        send_bridge_get("/api/open-studio".to_string());
                    }
                    if draw_vec_btn(close_rect, false, "btn_close", "Tutup Overlay", &draw_icon_close) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }

                    // Drag zone = left/middle of Control Center (starts drag ONCE on drag_started!)
                    let drag_rect = Rect::from_min_max(
                        bar_rect.min,
                        Pos2::new(prev_rect.left() - 6.0, bar_rect.max.y),
                    );
                    let drag_resp = ui
                        .interact(drag_rect, ui.id().with("drag_bar"), Sense::click_and_drag())
                        .on_hover_cursor(CursorIcon::Grab);
                    if drag_resp.drag_started() {
                        self.user_moved = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                } else {
                    // When control bar is hidden, allow dragging from the lyrics area when not click-through
                    let drag_resp = ui
                        .interact(rect, ui.id().with("drag_lyrics"), Sense::click_and_drag())
                        .on_hover_cursor(CursorIcon::Grab);
                    if drag_resp.drag_started() {
                        self.user_moved = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                }

                // 2. App-Matched Animated Lyrics (Dynamic Flow / Cinema Smooth Slide / Cobra Bounce / Soft Fade / Static)
                let line_elapsed = now.duration_since(self.line_enter_at).as_secs_f32();
                let is_dynamic = feed.anim_style == "dynamic";
                let dynamic_e = if is_dynamic {
                    ease_in_out_cubic((line_elapsed / 0.48).min(1.0))
                } else {
                    1.0
                };
                let apple_slide_e = if feed.anim_style == "apple" {
                    ease_out_expo_like((line_elapsed / 0.50).min(1.0))
                } else {
                    1.0
                };
                let (line_y_enter, line_scale_enter, line_alpha_enter) = match feed.anim_style.as_str() {
                    "none" => (0.0_f32, 1.0_f32, 1.0_f32),
                    "soft" => {
                        let t = (line_elapsed / 0.40).min(1.0);
                        let e = ease_out_expo_like(t);
                        ((1.0 - e) * 4.5 * scale, 1.0, e)
                    }
                    "dynamic" => {
                        // Next -> Main: glides from next_base_y up to lyr_center_y while scaling up from sub_size -> base_curr_size
                        let start_offset = 21.5 * scale * 1.24 * 0.5 + 29.0 * scale * 0.65;
                        let glide = (1.0 - dynamic_e) * start_offset;
                        let start_scale = 13.6_f32 / 21.5_f32;
                        (glide, lerp(start_scale, 1.0, dynamic_e), lerp(0.55, 1.0, dynamic_e))
                    }
                    "apple" => {
                        // Apple Music / Spotify Cinema glide: silky upward flow + soft scale & crossfade
                        let glide = (1.0 - apple_slide_e) * (15.5 * scale);
                        (glide, lerp(0.945, 1.0, apple_slide_e), lerp(0.12, 1.0, apple_slide_e))
                    }
                    _ => {
                        // Exact Cobra Audio in-app lineRiseIn: 0.48s, 10px rise, 0.96 -> 1.0 scale
                        let t = (line_elapsed / 0.48).min(1.0);
                        let e = ease_out_expo_like(t);
                        ((1.0 - e) * 10.0 * scale, lerp(0.96, 1.0, e), e)
                    }
                };
                let is_cinema = feed.lyrics_style != "karaoke";
                let active_rgb = if is_cinema {
                    feed.text_color
                } else {
                    feed.active_color
                };
                let eff_shadow = if feed.text_shadow {
                    feed.shadow_strength.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let max_text_w = (rect.width() - 36.0).max(200.0);

                let sub_size = 13.6 * scale;
                let base_curr_size = 21.5 * scale;
                let curr_size = base_curr_size * line_scale_enter;
                let line_gap = 29.0 * scale;
                let row_gap = 4.0 * scale;
                let base_row_h = base_curr_size * 1.24;
                let sub_font = reg_font(sub_size);
                let curr_font = bold_font(curr_size);

                // Measure & wrap current line using fixed base_row_h so Prev/Next NEVER shift when words scale
                let row_count: usize;
                struct LayoutWord {
                    galley: Arc<Galley>,
                    base_w: f32,
                    scaled_w: f32,
                    height: f32,
                    y_off: f32,
                    col: Color32,
                    glow_col: Option<Color32>,
                }
                let mut word_rows: Vec<(Vec<LayoutWord>, f32, f32)> = Vec::new();
                let mut plain_curr_galley: Option<(Arc<Galley>, Color32, Option<Color32>)> = None;

                if !feed.words.is_empty() {
                    let space_w = painter
                        .layout_no_wrap(" ".to_string(), curr_font.clone(), Color32::WHITE)
                        .size()
                        .x
                        .max(5.5 * scale);

                    let mut current_row: Vec<LayoutWord> = Vec::new();
                    let mut row_w = 0.0_f32;
                    let mut row_h = 0.0_f32;

                    for (idx, w) in feed.words.iter().enumerate() {
                        let wa_elapsed = self
                            .word_anims
                            .get(idx)
                            .map(|wa| now.duration_since(wa.changed_at).as_secs_f32())
                            .unwrap_or(1.0);

                        let (y_off, w_scale, col, glow_strength) = match w.state {
                            2 => {
                                let (yb, sb) = match feed.anim_style.as_str() {
                                    "cobra" => {
                                        // Cobra bounce pop with smooth settle-back so last word never stays stuck raised
                                        if wa_elapsed < 0.16 {
                                            let k = ease_out_expo_like(wa_elapsed / 0.16);
                                            (lerp(0.0, -4.0 * scale, k), lerp(1.0, 1.08, k))
                                        } else if wa_elapsed < 0.36 {
                                            let k = ease_out_expo_like((wa_elapsed - 0.16) / 0.20);
                                            (lerp(-4.0 * scale, -1.2 * scale, k), lerp(1.08, 1.025, k))
                                        } else if wa_elapsed < 0.68 {
                                            let k = ease_out_expo_like((wa_elapsed - 0.36) / 0.32);
                                            (lerp(-1.2 * scale, 0.0, k), lerp(1.025, 1.0, k))
                                        } else {
                                            (0.0, 1.0)
                                        }
                                    }
                                    "apple" | "dynamic" => {
                                        // Silky smoothstep lift + graceful settle back to baseline
                                        if wa_elapsed < 0.28 {
                                            let p = (wa_elapsed / 0.28).clamp(0.0, 1.0);
                                            let k = p * p * (3.0 - 2.0 * p);
                                            (lerp(0.0, -2.2 * scale, k), lerp(1.0, 1.035, k))
                                        } else if wa_elapsed < 0.66 {
                                            let p = ((wa_elapsed - 0.28) / 0.38).clamp(0.0, 1.0);
                                            let k = p * p * (3.0 - 2.0 * p);
                                            (lerp(-2.2 * scale, 0.0, k), lerp(1.035, 1.0, k))
                                        } else {
                                            (0.0, 1.0)
                                        }
                                    }
                                    _ => (0.0, 1.0),
                                };
                                let color_t = match feed.anim_style.as_str() {
                                    "none" => 1.0,
                                    "apple" => {
                                        let p = (wa_elapsed / 0.28).clamp(0.0, 1.0);
                                        p * p * (3.0 - 2.0 * p)
                                    }
                                    _ => ease_out_expo_like((wa_elapsed / 0.24).clamp(0.0, 1.0)),
                                };
                                let alpha = (255.0 * op * line_alpha_enter).round().clamp(0.0, 255.0) as u8;
                                let c = lerp_rgb(feed.text_color, active_rgb, color_t, alpha);
                                (yb, sb, c, color_t)
                            }
                            1 => {
                                let dur = if feed.anim_style == "apple" { 0.34 } else { 0.28 };
                                let k = ease_out_expo_like((wa_elapsed / dur).clamp(0.0, 1.0));
                                let start_y = if feed.anim_style == "apple" { -2.2 * scale } else { -0.8 * scale };
                                let start_s = if feed.anim_style == "apple" { 1.035 } else { 1.018 };
                                let yb = lerp(start_y, 0.0, k);
                                let sb = lerp(start_s, 1.0, k);
                                let alpha = (255.0 * op * line_alpha_enter).round().clamp(0.0, 255.0) as u8;
                                let c = Color32::from_rgba_unmultiplied(
                                    feed.text_color[0],
                                    feed.text_color[1],
                                    feed.text_color[2],
                                    alpha,
                                );
                                (yb, sb, c, 0.25 * (1.0 - k * 0.5))
                            }
                            _ => {
                                let alpha = (135.0 * op * line_alpha_enter).round().clamp(0.0, 255.0) as u8;
                                let c = Color32::from_rgba_unmultiplied(
                                    feed.text_color[0],
                                    feed.text_color[1],
                                    feed.text_color[2],
                                    alpha,
                                );
                                (0.0, 1.0, c, 0.0)
                            }
                        };

                        let base_g = painter.layout_no_wrap(w.text.clone(), bold_font(base_curr_size), Color32::PLACEHOLDER);
                        let base_w = base_g.size().x;
                        let galley = if (w_scale - 1.0).abs() < 0.002 && (line_scale_enter - 1.0).abs() < 0.002 {
                            base_g
                        } else {
                            let w_font = bold_font(curr_size * w_scale);
                            painter.layout_no_wrap(w.text.clone(), w_font, Color32::PLACEHOLDER)
                        };
                        let gw = galley.size().x;
                        let gh = galley.size().y;

                        let glow_base = if feed.text_glow {
                            44.0
                        } else if feed.anim_style == "apple" && w.state == 2 {
                            22.0
                        } else {
                            0.0
                        };
                        let glow_col = if glow_base > 0.0 && glow_strength > 0.04 {
                            let ga = (glow_base * glow_strength * op * line_alpha_enter)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                            Some(Color32::from_rgba_unmultiplied(
                                active_rgb[0],
                                active_rgb[1],
                                active_rgb[2],
                                ga,
                            ))
                        } else {
                            None
                        };

                        let needed_w = if current_row.is_empty() {
                            base_w
                        } else {
                            space_w + base_w
                        };
                        if !current_row.is_empty() && row_w + needed_w > max_text_w {
                            word_rows.push((current_row, row_w, row_h));
                            current_row = Vec::new();
                            row_w = 0.0;
                            row_h = 0.0;
                        }
                        if !current_row.is_empty() {
                            row_w += space_w;
                        }
                        row_w += base_w;
                        row_h = row_h.max(gh);
                        current_row.push(LayoutWord {
                            galley,
                            base_w,
                            scaled_w: gw,
                            height: gh,
                            y_off,
                            col,
                            glow_col,
                        });
                    }
                    if !current_row.is_empty() {
                        word_rows.push((current_row, row_w, row_h));
                    }
                    row_count = word_rows.len().max(1);
                } else {
                    let display_curr = if feed.loading && (feed.curr.is_empty() || feed.curr.contains("Memuat")) {
                        let t = ctx.input(|i| i.time) as usize;
                        let dots = match (t * 2) % 4 {
                            0 => "",
                            1 => ".",
                            2 => "..",
                            _ => "...",
                        };
                        format!("Memuat lirik{}", dots)
                    } else {
                        feed.curr.clone()
                    };
                    let galley = layout_wrapped_centered(ctx, &display_curr, curr_font, max_text_w);
                    row_count = galley.rows.len().max(1);
                    let alpha = (255.0 * op * line_alpha_enter).round().clamp(0.0, 255.0) as u8;
                    let col = Color32::from_rgba_unmultiplied(
                        feed.text_color[0],
                        feed.text_color[1],
                        feed.text_color[2],
                        alpha,
                    );
                    let glow_col = if feed.text_glow {
                        let ga = (36.0 * op * line_alpha_enter).round().clamp(0.0, 255.0) as u8;
                        Some(Color32::from_rgba_unmultiplied(
                            active_rgb[0],
                            active_rgb[1],
                            active_rgb[2],
                            ga,
                        ))
                    } else {
                        None
                    };
                    plain_curr_galley = Some((galley, col, glow_col));
                }

                // 1b. Clickable "Lewati Iklan" pill when YouTube/YTM ad is skippable
                if feed.ad_skippable {
                    let ad_rect = Rect::from_center_size(
                        Pos2::new(cx, lyr_top_anchor + 13.0),
                        Vec2::new(124.0, 26.0),
                    );
                    cur_ad_hit = Some(ad_rect);
                    let ad_resp = ui.interact(ad_rect, ui.id().with("skip_ad_btn"), Sense::click());
                    let hovered = ad_resp.hovered();
                    if hovered {
                        ctx.set_cursor_icon(CursorIcon::PointingHand);
                    }
                    let bg_col = if hovered {
                        Color32::from_rgba_unmultiplied(125, 211, 252, (235.0 * op) as u8)
                    } else {
                        Color32::from_rgba_unmultiplied(20, 22, 28, (220.0 * op) as u8)
                    };
                    let fg_col = if hovered {
                        Color32::from_rgb(15, 16, 20)
                    } else {
                        Color32::WHITE
                    };
                    painter.rect_filled(ad_rect, Rounding::same(13.0), bg_col);
                    painter.rect_stroke(
                        ad_rect,
                        Rounding::same(13.0),
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(125, 211, 252, (190.0 * op) as u8)),
                    );
                    painter.text(
                        ad_rect.center(),
                        Align2::CENTER_CENTER,
                        "Lewati Iklan >>",
                        bold_font(12.0),
                        fg_col,
                    );
                    if ad_resp.clicked() {
                        send_media_cmd("skip_ad");
                    }
                    lyr_top_anchor += 34.0;
                }
                *self.bar_hit_rect.lock().unwrap() = (cur_bar_hit, cur_ad_hit, ctx.pixels_per_point());

                let base_curr_h = row_count as f32 * base_row_h
                    + (row_count.saturating_sub(1) as f32) * row_gap;
                let lyr_center_y = lyr_top_anchor
                    + (if feed.show_prev_next {
                        line_gap + base_curr_h * 0.5
                    } else {
                        base_curr_h * 0.5 + 8.0
                    });

                let prev_base_y = lyr_center_y - base_curr_h * 0.5 - line_gap * 0.65;
                let next_base_y = lyr_center_y + base_curr_h * 0.5 + line_gap * 0.65;
                let line_y_enter = if is_dynamic {
                    (1.0 - dynamic_e) * (base_curr_h * 0.5 + line_gap * 0.65)
                } else {
                    line_y_enter
                };
                let prev_draw_y = if is_dynamic {
                    lerp(lyr_center_y, prev_base_y, dynamic_e)
                } else if feed.anim_style == "apple" {
                    lerp(prev_base_y + line_gap * 0.48, prev_base_y, apple_slide_e)
                } else {
                    prev_base_y
                };
                let next_draw_y = if is_dynamic {
                    lerp(next_base_y + line_gap * 0.65, next_base_y, dynamic_e)
                } else if feed.anim_style == "apple" {
                    lerp(next_base_y + line_gap * 0.36, next_base_y, apple_slide_e)
                } else {
                    next_base_y
                };

                // Adaptive Lyrics Background + Real Backdrop Blur (3 Modes: feather / capsule / box)
                if feed.lyrics_bg {
                    let mut curr_w = 0.0_f32;
                    if let Some((ref g, _, _)) = plain_curr_galley {
                        curr_w = curr_w.max(g.size().x);
                    } else if !word_rows.is_empty() {
                        for (_, rw, _) in &word_rows {
                            curr_w = curr_w.max(*rw);
                        }
                    }
                    let prev_info = if feed.show_prev_next && !feed.prev.is_empty() {
                        let g = layout_wrapped_centered(ctx, &feed.prev, sub_font.clone(), max_text_w);
                        Some((g.size().x, g.size().y))
                    } else {
                        None
                    };
                    let next_info = if feed.show_prev_next && !feed.next.is_empty() {
                        let g = layout_wrapped_centered(ctx, &feed.next, sub_font.clone(), max_text_w);
                        Some((g.size().x, g.size().y))
                    } else {
                        None
                    };
                    let mut max_w = curr_w;
                    if let Some((pw, _)) = prev_info {
                        max_w = max_w.max(pw);
                    }
                    if let Some((nw, _)) = next_info {
                        max_w = max_w.max(nw);
                    }

                    let lyr_blur_interval = Duration::from_millis(if effective_playing || anim_running {
                        50
                    } else {
                        180
                    });

                    if max_w > 10.0 {
                        match feed.lyrics_bg_mode.as_str() {
                            "capsule" => {
                                // Tight per-line capsules hugging each individual text line's width
                                let sub_alpha = (210.0 * feed.lyrics_bg_opacity * op).round().clamp(0.0, 255.0) as u8;
                                let sub_fill = Color32::from_rgba_unmultiplied(
                                    feed.bg_color[0],
                                    feed.bg_color[1],
                                    feed.bg_color[2],
                                    sub_alpha,
                                );
                                let pill_stroke = if feed.show_outline {
                                    Stroke::new(
                                        1.0_f32,
                                        Color32::from_rgba_unmultiplied(
                                            feed.outline_color[0],
                                            feed.outline_color[1],
                                            feed.outline_color[2],
                                            (38.0 * op).round().clamp(0.0, 255.0) as u8,
                                        ),
                                    )
                                } else {
                                    Stroke::NONE
                                };

                                let prev_rect = prev_info.and_then(|(pw, ph)| {
                                    if pw > 6.0 {
                                        let w = (pw + 24.0).min(rect.width() - 16.0);
                                        let h = (ph + 8.0).max(sub_size + 8.0);
                                        Some(Rect::from_center_size(Pos2::new(cx, prev_draw_y), Vec2::new(w, h)))
                                    } else {
                                        None
                                    }
                                });
                                let next_offset_cap = if !feed.curr2.is_empty() { 24.0 * scale } else { 0.0 };
                                let next_rect = next_info.and_then(|(nw, nh)| {
                                    if nw > 6.0 {
                                        let w = (nw + 24.0).min(rect.width() - 16.0);
                                        let h = (nh + 8.0).max(sub_size + 8.0);
                                        Some(Rect::from_center_size(Pos2::new(cx, next_draw_y + next_offset_cap), Vec2::new(w, h)))
                                    } else {
                                        None
                                    }
                                });
                                let curr_rect = if curr_w > 6.0 {
                                    let cw_pill = (curr_w + 32.0).min(rect.width() - 12.0);
                                    let ch_pill = (base_curr_h + 14.0).max(base_curr_size + 12.0);
                                    Some(Rect::from_center_size(
                                        Pos2::new(cx, lyr_center_y + line_y_enter * 0.35),
                                        Vec2::new(cw_pill, ch_pill),
                                    ))
                                } else {
                                    None
                                };

                                if feed.real_blur {
                                    if self.overlay_hwnd == 0 {
                                        self.overlay_hwnd = backdrop_blur::find_overlay_hwnd();
                                    }
                                    if self.overlay_hwnd != 0 && !self.capture_excluded {
                                        self.capture_excluded =
                                            backdrop_blur::set_exclude_from_capture(self.overlay_hwnd, true);
                                    }
                                    if !anim_running
                                        && self.capture_excluded
                                        && self.last_lyrics_backdrop_at.elapsed() >= lyr_blur_interval
                                    {
                                        self.last_lyrics_backdrop_at = now;
                                        self.last_feathered_sig = (0, 0, [0, 0, 0], 0);
                                        let ppp = ctx.pixels_per_point();

                                        if let Some(pr) = prev_rect {
                                            if let Some((cw, ch, rgba)) = backdrop_blur::capture_blurred_lyrics(
                                                self.overlay_hwnd,
                                                (pr.left() * ppp).round() as i32,
                                                (pr.top() * ppp).round() as i32,
                                                (pr.width() * ppp).round() as i32,
                                                (pr.height() * ppp).round() as i32,
                                                feed.blur_radius,
                                                pr.height() * 0.5 * ppp,
                                                None,
                                            ) {
                                                let img = ColorImage::from_rgba_unmultiplied([cw, ch], &rgba);
                                                if let Some(tex) = &mut self.prev_backdrop_tex {
                                                    tex.set(img, TextureOptions::LINEAR);
                                                } else {
                                                    self.prev_backdrop_tex = Some(ctx.load_texture(
                                                        "overlay_prev_backdrop",
                                                        img,
                                                        TextureOptions::LINEAR,
                                                    ));
                                                }
                                            }
                                        }
                                        if let Some(cr) = curr_rect {
                                            if let Some((cw, ch, rgba)) = backdrop_blur::capture_blurred_lyrics(
                                                self.overlay_hwnd,
                                                (cr.left() * ppp).round() as i32,
                                                (cr.top() * ppp).round() as i32,
                                                (cr.width() * ppp).round() as i32,
                                                (cr.height() * ppp).round() as i32,
                                                feed.blur_radius,
                                                cr.height() * 0.5 * ppp,
                                                None,
                                            ) {
                                                let img = ColorImage::from_rgba_unmultiplied([cw, ch], &rgba);
                                                if let Some(tex) = &mut self.lyrics_backdrop_tex {
                                                    tex.set(img, TextureOptions::LINEAR);
                                                } else {
                                                    self.lyrics_backdrop_tex = Some(ctx.load_texture(
                                                        "overlay_lyrics_backdrop",
                                                        img,
                                                        TextureOptions::LINEAR,
                                                    ));
                                                }
                                            }
                                        }
                                        if let Some(nr) = next_rect {
                                            if let Some((cw, ch, rgba)) = backdrop_blur::capture_blurred_lyrics(
                                                self.overlay_hwnd,
                                                (nr.left() * ppp).round() as i32,
                                                (nr.top() * ppp).round() as i32,
                                                (nr.width() * ppp).round() as i32,
                                                (nr.height() * ppp).round() as i32,
                                                feed.blur_radius,
                                                nr.height() * 0.5 * ppp,
                                                None,
                                            ) {
                                                let img = ColorImage::from_rgba_unmultiplied([cw, ch], &rgba);
                                                if let Some(tex) = &mut self.next_backdrop_tex {
                                                    tex.set(img, TextureOptions::LINEAR);
                                                } else {
                                                    self.next_backdrop_tex = Some(ctx.load_texture(
                                                        "overlay_next_backdrop",
                                                        img,
                                                        TextureOptions::LINEAR,
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    self.lyrics_backdrop_tex = None;
                                    self.prev_backdrop_tex = None;
                                    self.next_backdrop_tex = None;
                                }

                                if let Some(pr) = prev_rect {
                                    if feed.real_blur {
                                        if let Some(tex) = &self.prev_backdrop_tex {
                                            painter.image(
                                                tex.id(),
                                                pr,
                                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                                Color32::from_rgba_unmultiplied(255, 255, 255, (230.0 * op) as u8),
                                            );
                                        }
                                    }
                                    painter.rect(pr, Rounding::same(pr.height() * 0.5), sub_fill, Stroke::NONE);
                                }
                                if let Some(nr) = next_rect {
                                    if feed.real_blur {
                                        if let Some(tex) = &self.next_backdrop_tex {
                                            painter.image(
                                                tex.id(),
                                                nr,
                                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                                Color32::from_rgba_unmultiplied(255, 255, 255, (230.0 * op) as u8),
                                            );
                                        }
                                    }
                                    painter.rect(nr, Rounding::same(nr.height() * 0.5), sub_fill, Stroke::NONE);
                                }
                                if let Some(cr) = curr_rect {
                                    if feed.real_blur {
                                        if let Some(tex) = &self.lyrics_backdrop_tex {
                                            painter.image(
                                                tex.id(),
                                                cr,
                                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                                Color32::from_rgba_unmultiplied(255, 255, 255, (255.0 * op) as u8),
                                            );
                                        }
                                    }
                                    let lbg_alpha = (255.0 * feed.lyrics_bg_opacity * op).round().clamp(0.0, 255.0) as u8;
                                    let lbg_fill = Color32::from_rgba_unmultiplied(
                                        feed.bg_color[0],
                                        feed.bg_color[1],
                                        feed.bg_color[2],
                                        lbg_alpha,
                                    );
                                    painter.rect(cr, Rounding::same(cr.height() * 0.5), lbg_fill, pill_stroke);
                                }
                            }
                            "box" => {
                                // Classic unified rounded box around visible lyrics lines
                                let top_y = if prev_info.is_some() {
                                    prev_base_y - sub_size * 0.6
                                } else {
                                    lyr_center_y - base_curr_h * 0.5
                                };
                                let bot_y = if next_info.is_some() {
                                    next_base_y + sub_size * 0.6
                                } else {
                                    lyr_center_y + base_curr_h * 0.5
                                };
                                let pad_x = 18.0_f32;
                                let pad_y = 9.0_f32;
                                let lbg_w = (max_w + pad_x * 2.0).min(rect.width() - 12.0);
                                let lbg_rect = Rect::from_min_max(
                                    Pos2::new(cx - lbg_w * 0.5, (top_y - pad_y).max(rect.top() + 4.0)),
                                    Pos2::new(cx + lbg_w * 0.5, (bot_y + pad_y).min(rect.bottom() - 4.0)),
                                );
                                let lbg_rad = Rounding::same(14.0);

                                if feed.real_blur {
                                    if self.overlay_hwnd == 0 {
                                        self.overlay_hwnd = backdrop_blur::find_overlay_hwnd();
                                    }
                                    if self.overlay_hwnd != 0 && !self.capture_excluded {
                                        self.capture_excluded =
                                            backdrop_blur::set_exclude_from_capture(self.overlay_hwnd, true);
                                    }
                                    if !anim_running
                                        && self.capture_excluded
                                        && self.last_lyrics_backdrop_at.elapsed() >= lyr_blur_interval
                                    {
                                        self.last_lyrics_backdrop_at = now;
                                        self.last_feathered_sig = (0, 0, [0, 0, 0], 0);
                                        let ppp = ctx.pixels_per_point();
                                        if let Some((cw, ch, rgba)) = backdrop_blur::capture_blurred_lyrics(
                                            self.overlay_hwnd,
                                            (lbg_rect.left() * ppp).round() as i32,
                                            (lbg_rect.top() * ppp).round() as i32,
                                            (lbg_rect.width() * ppp).round() as i32,
                                            (lbg_rect.height() * ppp).round() as i32,
                                            feed.blur_radius,
                                            14.0 * ppp,
                                            None,
                                        ) {
                                            let img = ColorImage::from_rgba_unmultiplied([cw, ch], &rgba);
                                            if let Some(tex) = &mut self.lyrics_backdrop_tex {
                                                tex.set(img, TextureOptions::LINEAR);
                                            } else {
                                                self.lyrics_backdrop_tex = Some(ctx.load_texture(
                                                    "overlay_lyrics_backdrop",
                                                    img,
                                                    TextureOptions::LINEAR,
                                                ));
                                            }
                                        }
                                    }
                                    if let Some(tex) = &self.lyrics_backdrop_tex {
                                        painter.image(
                                            tex.id(),
                                            lbg_rect,
                                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, (255.0 * op) as u8),
                                        );
                                    }
                                } else if self.lyrics_backdrop_tex.is_some() {
                                    self.lyrics_backdrop_tex = None;
                                }

                                let lbg_alpha = (255.0 * feed.lyrics_bg_opacity * op).round().clamp(0.0, 255.0) as u8;
                                let lbg_fill = Color32::from_rgba_unmultiplied(
                                    feed.bg_color[0],
                                    feed.bg_color[1],
                                    feed.bg_color[2],
                                    lbg_alpha,
                                );
                                let lbg_stroke = if feed.show_outline {
                                    Stroke::new(
                                        1.0_f32,
                                        Color32::from_rgba_unmultiplied(
                                            feed.outline_color[0],
                                            feed.outline_color[1],
                                            feed.outline_color[2],
                                            (42.0 * op).round().clamp(0.0, 255.0) as u8,
                                        ),
                                    )
                                } else {
                                    Stroke::NONE
                                };
                                painter.rect(lbg_rect, lbg_rad, lbg_fill, lbg_stroke);
                            }
                            _ => {
                                // "feather" (default): Organic Feather / Mist — soft 2D cosine falloff around text, zero rectangular border
                                let top_y = if prev_info.is_some() {
                                    prev_base_y - sub_size * 0.55
                                } else {
                                    lyr_center_y - base_curr_h * 0.5
                                };
                                let bot_y = if next_info.is_some() {
                                    next_base_y + sub_size * 0.55
                                } else {
                                    lyr_center_y + base_curr_h * 0.5
                                };
                                let pad_x = 36.0_f32;
                                let pad_y = 18.0_f32;
                                let lbg_w = (max_w + pad_x * 2.0).min(rect.width() - 6.0);
                                let lbg_rect = Rect::from_min_max(
                                    Pos2::new(cx - lbg_w * 0.5, (top_y - pad_y).max(rect.top() + 2.0)),
                                    Pos2::new(cx + lbg_w * 0.5, (bot_y + pad_y).min(rect.bottom() - 2.0)),
                                );
                                let ppp = ctx.pixels_per_point();
                                let phys_w = (lbg_rect.width() * ppp).round() as i32;
                                let phys_h = (lbg_rect.height() * ppp).round() as i32;

                                if feed.real_blur {
                                    if self.overlay_hwnd == 0 {
                                        self.overlay_hwnd = backdrop_blur::find_overlay_hwnd();
                                    }
                                    if self.overlay_hwnd != 0 && !self.capture_excluded {
                                        self.capture_excluded =
                                            backdrop_blur::set_exclude_from_capture(self.overlay_hwnd, true);
                                    }
                                    if !anim_running
                                        && self.capture_excluded
                                        && self.last_lyrics_backdrop_at.elapsed() >= lyr_blur_interval
                                    {
                                        self.last_lyrics_backdrop_at = now;
                                        self.last_feathered_sig = (0, 0, [0, 0, 0], 0);
                                        if let Some((cw, ch, rgba)) = backdrop_blur::capture_blurred_lyrics(
                                            self.overlay_hwnd,
                                            (lbg_rect.left() * ppp).round() as i32,
                                            (lbg_rect.top() * ppp).round() as i32,
                                            phys_w,
                                            phys_h,
                                            feed.blur_radius,
                                            0.0,
                                            Some((feed.bg_color, feed.lyrics_bg_opacity)),
                                        ) {
                                            let img = ColorImage::from_rgba_unmultiplied([cw, ch], &rgba);
                                            if let Some(tex) = &mut self.lyrics_backdrop_tex {
                                                tex.set(img, TextureOptions::LINEAR);
                                            } else {
                                                self.lyrics_backdrop_tex = Some(ctx.load_texture(
                                                    "overlay_lyrics_backdrop",
                                                    img,
                                                    TextureOptions::LINEAR,
                                                ));
                                            }
                                        }
                                    }
                                } else {
                                    let op_q = (feed.lyrics_bg_opacity * 255.0).round().clamp(0.0, 255.0) as u8;
                                    let sig = ((phys_w / 4), (phys_h / 4), feed.bg_color, op_q);
                                    if self.lyrics_backdrop_tex.is_none() || self.last_feathered_sig != sig {
                                        self.last_feathered_sig = sig;
                                        if let Some((cw, ch, rgba)) = backdrop_blur::build_feathered_tint_image(
                                            phys_w,
                                            phys_h,
                                            feed.bg_color,
                                            feed.lyrics_bg_opacity,
                                        ) {
                                            let img = ColorImage::from_rgba_unmultiplied([cw, ch], &rgba);
                                            if let Some(tex) = &mut self.lyrics_backdrop_tex {
                                                tex.set(img, TextureOptions::LINEAR);
                                            } else {
                                                self.lyrics_backdrop_tex = Some(ctx.load_texture(
                                                    "overlay_lyrics_backdrop",
                                                    img,
                                                    TextureOptions::LINEAR,
                                                ));
                                            }
                                        }
                                    }
                                }

                                if let Some(tex) = &self.lyrics_backdrop_tex {
                                    painter.image(
                                        tex.id(),
                                        lbg_rect,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, (255.0 * op) as u8),
                                    );
                                }
                            }
                        }
                    }
                } else if self.lyrics_backdrop_tex.is_some() {
                    self.lyrics_backdrop_tex = None;
                    self.last_feathered_sig = (0, 0, [0, 0, 0], 0);
                }

                // Outgoing old prev line (fades out & slides up in Dynamic Flow)
                if is_dynamic && feed.show_prev_next && !self.prev_outgoing_text.is_empty() && dynamic_e < 0.99 {
                    let out_y = lerp(prev_base_y, prev_base_y - line_gap * 0.65, dynamic_e);
                    let out_alpha = op * 0.92 * (1.0 - dynamic_e);
                    draw_wrapped_subline(
                        ctx,
                        painter,
                        cx,
                        out_y,
                        max_text_w,
                        &self.prev_outgoing_text,
                        sub_font.clone(),
                        feed.text_color,
                        out_alpha,
                        eff_shadow,
                        feed.text_outline,
                        feed.dof_blur,
                    );
                }

                // Prev line (smooth glide in Dynamic Flow / Cinema Smooth Slide, stationary otherwise)
                if feed.show_prev_next && !feed.prev.is_empty() {
                    let prev_alpha = if is_dynamic {
                        op * lerp(1.65, 0.92, dynamic_e)
                    } else if feed.anim_style == "apple" {
                        op * 0.92 * lerp(0.45, 1.0, apple_slide_e)
                    } else {
                        op * 0.92
                    };
                    let prev_font = if is_dynamic {
                        if dynamic_e < 0.35 {
                            bold_font(lerp(base_curr_size, sub_size, dynamic_e))
                        } else {
                            reg_font(lerp(base_curr_size, sub_size, dynamic_e))
                        }
                    } else {
                        sub_font.clone()
                    };
                    draw_wrapped_subline(
                        ctx,
                        painter,
                        cx,
                        prev_draw_y,
                        max_text_w,
                        &feed.prev,
                        prev_font,
                        feed.text_color,
                        prev_alpha,
                        eff_shadow,
                        feed.text_outline,
                        feed.dof_blur,
                    );
                }

                // Current line
                let sh_a = (205.0 * eff_shadow * op * line_alpha_enter)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                let ol_a = (195.0 * op * line_alpha_enter).round().clamp(0.0, 255.0) as u8;

                if let Some((galley, col, glow_col)) = plain_curr_galley {
                    let gsize = galley.size();
                    // With Align::Center, galley.rect is already centered around x = 0
                    let anchor = Pos2::new(
                        cx,
                        lyr_center_y - gsize.y * 0.5 + line_y_enter,
                    );
                    draw_galley_effects(
                        painter,
                        anchor,
                        galley,
                        col,
                        sh_a,
                        feed.text_outline,
                        ol_a,
                        glow_col,
                    );
                } else if !word_rows.is_empty() {
                    let space_w = painter
                        .layout_no_wrap(" ".to_string(), bold_font(curr_size), Color32::WHITE)
                        .size()
                        .x
                        .max(5.5 * scale);
                    let mut y_cursor = lyr_center_y - (base_curr_h * line_scale_enter) * 0.5 + line_y_enter;
                    let scaled_row_h = base_row_h * line_scale_enter;
                    let scaled_row_gap = row_gap * line_scale_enter;

                    for (row, rw, _rh) in word_rows {
                        let scaled_rw = rw * line_scale_enter;
                        let mut x_cursor = cx - scaled_rw * 0.5;
                        for it in row {
                            let scaled_slot_w = it.base_w * line_scale_enter;
                            let slot_cx = x_cursor + scaled_slot_w * 0.5;
                            let tl = Pos2::new(
                                slot_cx - it.scaled_w * 0.5,
                                y_cursor + (scaled_row_h - it.height) * 0.5 + it.y_off,
                            );
                            draw_galley_effects(
                                painter,
                                tl,
                                it.galley,
                                it.col,
                                sh_a,
                                feed.text_outline,
                                ol_a,
                                it.glow_col,
                            );
                            x_cursor += scaled_slot_w + space_w * line_scale_enter;
                        }
                        y_cursor += scaled_row_h + scaled_row_gap;
                    }
                }

                // Next line (smooth glide in Cinema Smooth Slide, stationary otherwise)
                if !feed.curr2.is_empty() {
                    let duet_y = lyr_center_y + base_curr_h * 0.5 + 14.0 * scale + line_y_enter * 0.5;
                    let duet_text = if !feed.words2.is_empty() {
                        feed.words2.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")
                    } else {
                        feed.curr2.clone()
                    };
                    let duet_galley = layout_wrapped_centered(ctx, &duet_text, bold_font(curr_size * 0.88), max_text_w);
                    let dsize = duet_galley.size();
                    let d_anchor = Pos2::new(cx, duet_y - dsize.y * 0.5);
                    let d_col = Color32::from_rgba_unmultiplied(
                        active_rgb[0],
                        active_rgb[1],
                        active_rgb[2],
                        (245.0 * op * line_alpha_enter).round().clamp(0.0, 255.0) as u8,
                    );
                    draw_galley_effects(
                        painter,
                        d_anchor,
                        duet_galley,
                        d_col,
                        sh_a,
                        feed.text_outline,
                        ol_a,
                        None,
                    );
                }

                if !feed.sub_curr.is_empty() {
                    let sub_y = lyr_center_y
                        + base_curr_h * 0.5
                        + (if !feed.curr2.is_empty() { 34.0 * scale } else { 15.0 * scale })
                        + line_y_enter * 0.4;
                    let sub_galley = layout_wrapped_centered(ctx, &feed.sub_curr, reg_font((curr_size * 0.62).max(11.0)), max_text_w);
                    let ssize = sub_galley.size();
                    let s_anchor = Pos2::new(cx, sub_y - ssize.y * 0.5);
                    let s_col = Color32::from_rgba_unmultiplied(
                        feed.text_color[0],
                        feed.text_color[1],
                        feed.text_color[2],
                        (200.0 * op * line_alpha_enter).round().clamp(0.0, 255.0) as u8,
                    );
                    draw_galley_effects(
                        painter,
                        s_anchor,
                        sub_galley,
                        s_col,
                        sh_a,
                        feed.text_outline,
                        ol_a,
                        None,
                    );
                }

                if feed.show_prev_next && !feed.next.is_empty() {
                    let mut next_offset = if !feed.curr2.is_empty() { 24.0 * scale } else { 0.0 };
                    if !feed.sub_curr.is_empty() {
                        next_offset += 22.0 * scale;
                    }
                    let next_alpha = if is_dynamic {
                        op * 0.92 * dynamic_e
                    } else if feed.anim_style == "apple" {
                        op * 0.92 * lerp(0.18, 1.0, apple_slide_e)
                    } else {
                        op * 0.92
                    };
                    draw_wrapped_subline(
                        ctx,
                        painter,
                        cx,
                        next_draw_y + next_offset,
                        max_text_w,
                        &feed.next,
                        sub_font,
                        feed.text_color,
                        next_alpha,
                        eff_shadow,
                        feed.text_outline,
                        feed.dof_blur,
                    );
                }
            });
    }
}

fn main() {
    let state = Arc::new(Mutex::new(OverlayFeed::default()));
    let state_bg = Arc::clone(&state);
    let cover_rgba = Arc::new(Mutex::new(None));
    let cover_bg = Arc::clone(&cover_rgba);
    let hidden_flag = Arc::new(AtomicBool::new(false));
    let hidden_bg = Arc::clone(&hidden_flag);
    let bar_hit_rect = Arc::new(Mutex::new((None::<Rect>, None::<Rect>, 1.0_f32)));
    let bar_hit_bg = Arc::clone(&bar_hit_rect);
    let bass_targets = Arc::new(Mutex::new([0.0_f32; 12]));
    let bass_bg = Arc::clone(&bass_targets);

    let native_options = eframe::NativeOptions {
        multisampling: 0,
        vsync: true,
        viewport: egui::ViewportBuilder::default()
            .with_title("Cobra Audio Overlay")
            .with_transparent(true)
            .with_decorations(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_mouse_passthrough(false)
            .with_inner_size([484.0, 200.0])
            .with_position([300.0, 18.0]),
        ..Default::default()
    };

    let _ = eframe::run_native(
        "Cobra Audio Overlay",
        native_options,
        Box::new(move |cc| {
            let egui_ctx = cc.egui_ctx.clone();
            thread::spawn(move || {
                let start_time = Instant::now();
                let mut fail_streak = 0u32;
                let mut last_cov_ver = 0u64;
                let mut was_hotkey_down = false;
                let mut was_ct_hotkey_down = false;
                let mut last_passthrough = false;
                let mut cached_hwnd: isize = 0;
                loop {
                    // Global hotkey check (Ctrl+Shift+L or Alt+O)
                    let hk_down = is_toggle_hotkey_down();
                    if hk_down && !was_hotkey_down {
                        let prev = hidden_bg.load(Ordering::Relaxed);
                        hidden_bg.store(!prev, Ordering::Relaxed);
                        egui_ctx.request_repaint();
                    }
                    was_hotkey_down = hk_down;

                    // Global hotkey check for click-through toggle
                    let (ct_hotkey, cur_ct, cur_show_controls, cur_ad_skip) = {
                        let g = state_bg.lock().unwrap();
                        (
                            g.click_through_hotkey.clone(),
                            g.click_through,
                            g.show_controls,
                            g.ad_skippable,
                        )
                    };
                    let ct_down = is_custom_hotkey_down(&ct_hotkey);
                    if ct_down && !was_ct_hotkey_down {
                        {
                            let mut g = state_bg.lock().unwrap();
                            g.click_through = !g.click_through;
                        }
                        send_media_cmd("toggle_clickthrough");
                        egui_ctx.request_repaint();
                    }
                    was_ct_hotkey_down = ct_down;

                    let mut is_playing = false;
                    let mut want_spectrum = false;
                    let mut spec_gain = 1.35_f32;
                    let mut spec_bars = 7usize;
                    if let Some(new_feed) = fetch_overlay_feed() {
                        fail_streak = 0;
                        is_playing = new_feed.playing;
                        want_spectrum = new_feed.show_controls && new_feed.show_spectrum;
                        spec_gain = new_feed.spectrum_gain;
                        spec_bars = new_feed.spectrum_bars;
                        let cov_ver = new_feed.cover_version;
                        if cov_ver > 0 && cov_ver != last_cov_ver {
                            if let Some(bytes) = http_get_bytes("/api/overlay-cover") {
                                if bytes.len() == 96 * 96 * 4 {
                                    *cover_bg.lock().unwrap() = Some((cov_ver, bytes));
                                    last_cov_ver = cov_ver;
                                }
                            }
                        } else if cov_ver == 0 {
                            last_cov_ver = 0;
                        }

                        let mut guard = state_bg.lock().unwrap();
                        if *guard != new_feed {
                            *guard = new_feed;
                            egui_ctx.request_repaint();
                        }
                    } else {
                        fail_streak += 1;
                        if start_time.elapsed() > Duration::from_secs(4) && fail_streak > 120 {
                            egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            break;
                        }
                    }

                    let is_hidden = hidden_bg.load(Ordering::Relaxed);
                    // Smart selective hit-testing: pass clicks through to the game everywhere outside the control bar / skip-ad pill
                    let want_passthrough = if is_hidden || cur_ct || (!cur_show_controls && !cur_ad_skip) {
                        true
                    } else {
                        if cached_hwnd == 0 {
                            cached_hwnd = backdrop_blur::find_overlay_hwnd();
                        }
                        let (r1, r2, ppp) = *bar_hit_bg.lock().unwrap();
                        if r1.is_some() || r2.is_some() {
                            !is_cursor_in_rects(cached_hwnd, r1, r2, ppp)
                        } else {
                            false
                        }
                    };
                    if want_passthrough != last_passthrough {
                        last_passthrough = want_passthrough;
                        egui_ctx.send_viewport_cmd(egui::ViewportCommand::MousePassthrough(want_passthrough));
                    }

                    if !is_hidden && want_spectrum {
                        if let Some(bass) = fetch_bass_spectrum(spec_gain, spec_bars) {
                            *bass_bg.lock().unwrap() = bass;
                            if bass.iter().any(|&v| v > 0.01) {
                                egui_ctx.request_repaint();
                            }
                        }
                    }

                    // Adaptive polling: 35ms when spectrum or skip-ad button is active, 90ms when playing, 220ms/300ms paused/hidden
                    let sleep_ms = if is_hidden {
                        300
                    } else if want_spectrum || cur_ad_skip {
                        35
                    } else if !is_playing {
                        220
                    } else {
                        90
                    };
                    thread::sleep(Duration::from_millis(sleep_ms));
                }
            });
            Ok(Box::new(LyricsOverlayApp::new(cc, state, cover_rgba, hidden_flag, bar_hit_rect, bass_targets)))
        }),
    );
}
