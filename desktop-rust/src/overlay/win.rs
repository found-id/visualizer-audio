//! Thin Win32 layer for the overlay window.
//!
//! winit rewrites *all* extended styles whenever one of its own flags changes and has no concept of
//! "never take focus", so click-through, visibility, z-order and position are handled here instead.
//! Every call is safe to make from any thread of this process.

#![allow(clippy::upper_case_acronyms)]

type Hwnd = isize;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct RectI {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI {
    pub fn w(&self) -> i32 {
        self.right - self.left
    }
    pub fn h(&self) -> i32 {
        self.bottom - self.top
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: RectI,
    work: RectI,
    flags: u32,
}

#[link(name = "user32")]
extern "system" {
    fn FindWindowW(class: *const u16, title: *const u16) -> Hwnd;
    fn IsWindow(hwnd: Hwnd) -> i32;
    fn GetAsyncKeyState(vk: i32) -> i16;
    fn GetCursorPos(p: *mut Point) -> i32;
    fn GetWindowRect(hwnd: Hwnd, r: *mut RectI) -> i32;
    fn GetWindowLongPtrW(hwnd: Hwnd, idx: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: Hwnd, idx: i32, v: isize) -> isize;
    fn SetWindowPos(hwnd: Hwnd, after: Hwnd, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    fn PostMessageW(hwnd: Hwnd, msg: u32, w: usize, l: isize) -> i32;
    fn MonitorFromPoint(p: Point, flags: u32) -> isize;
    fn MonitorFromWindow(hwnd: Hwnd, flags: u32) -> isize;
    fn GetMonitorInfoW(mon: isize, info: *mut MonitorInfo) -> i32;
    fn SetWindowDisplayAffinity(hwnd: Hwnd, affinity: u32) -> i32;
}

const GWL_EXSTYLE: i32 = -20;
const WS_EX_TRANSPARENT: isize = 0x20;
const WS_EX_TOOLWINDOW: isize = 0x80;
const WS_EX_LAYERED: isize = 0x8_0000;
const WS_EX_NOACTIVATE: isize = 0x0800_0000;

const HWND_TOPMOST: Hwnd = -1;
const SWP_NOSIZE: u32 = 0x1;
const SWP_NOMOVE: u32 = 0x2;
const SWP_NOZORDER: u32 = 0x4;
const SWP_NOACTIVATE: u32 = 0x10;
const SWP_NOOWNERZORDER: u32 = 0x200;
const SWP_ASYNC: u32 = 0x4000;

pub fn find_window(title: &str) -> Hwnd {
    let t: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    unsafe { FindWindowW(std::ptr::null(), t.as_ptr()) }
}

pub fn is_window(hwnd: Hwnd) -> bool {
    hwnd != 0 && unsafe { IsWindow(hwnd) != 0 }
}

pub fn request_close(hwnd: Hwnd) {
    unsafe {
        PostMessageW(hwnd, 0x10, 0, 0);
    }
}

pub fn key_down(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

pub fn cursor() -> Option<(i32, i32)> {
    let mut p = Point::default();
    unsafe { (GetCursorPos(&mut p) != 0).then_some((p.x, p.y)) }
}

pub fn window_rect(hwnd: Hwnd) -> Option<RectI> {
    let mut r = RectI::default();
    unsafe { (GetWindowRect(hwnd, &mut r) != 0).then_some(r) }
}

/// Click-through on/off, while keeping the window out of Alt+Tab and unable to take keyboard focus
/// (stealing focus minimises many fullscreen games).
pub fn set_input_mode(hwnd: Hwnd, passthrough: bool) {
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let mut want = cur | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED;
        if passthrough {
            want |= WS_EX_TRANSPARENT;
        } else {
            want &= !WS_EX_TRANSPARENT;
        }
        if want != cur {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, want);
        }
    }
}

/// Borderless games regularly push themselves above other topmost windows.
pub fn assert_topmost(hwnd: Hwnd) {
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNC,
        );
    }
}

pub fn show(hwnd: Hwnd, visible: bool) {
    // 8 = SW_SHOWNA: show without activating.
    unsafe {
        ShowWindow(hwnd, if visible { 8 } else { 0 });
    }
}

pub fn move_to(hwnd: Hwnd, x: i32, y: i32) {
    unsafe {
        SetWindowPos(
            hwnd,
            0,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNC,
        );
    }
}

pub fn place(hwnd: Hwnd, x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        SetWindowPos(hwnd, 0, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
    }
}

fn monitor_rect(mon: isize) -> Option<RectI> {
    if mon == 0 {
        return None;
    }
    let mut info = MonitorInfo {
        size: std::mem::size_of::<MonitorInfo>() as u32,
        monitor: RectI::default(),
        work: RectI::default(),
        flags: 0,
    };
    unsafe { (GetMonitorInfoW(mon, &mut info) != 0).then_some(info.monitor) }
}

/// Monitor containing the point, or None when that monitor is no longer connected.
pub fn monitor_at(x: i32, y: i32) -> Option<RectI> {
    monitor_rect(unsafe { MonitorFromPoint(Point { x, y }, 0) })
}

pub fn monitor_of(hwnd: Hwnd) -> Option<RectI> {
    monitor_rect(unsafe { MonitorFromWindow(hwnd, 1) })
}

/// Hides the overlay from screen capture so the backdrop blur does not blur itself.
pub fn exclude_from_capture(hwnd: Hwnd, exclude: bool) -> bool {
    unsafe { SetWindowDisplayAffinity(hwnd, if exclude { 0x11 } else { 0 }) != 0 }
}

fn parse_vk(token: &str) -> Option<i32> {
    let t = token.trim().to_ascii_uppercase();
    if t.len() == 1 && t.as_bytes()[0].is_ascii_alphanumeric() {
        return Some(t.as_bytes()[0] as i32);
    }
    if let Some(n) = t.strip_prefix('F').and_then(|n| n.parse::<i32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(0x70 + n - 1);
        }
    }
    Some(match t.as_str() {
        "SPACE" | "" => 0x20,
        "TAB" => 0x09,
        "INSERT" => 0x2D,
        "DELETE" => 0x2E,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGEUP" => 0x21,
        "PAGEDOWN" => 0x22,
        "ARROWLEFT" => 0x25,
        "ARROWUP" => 0x26,
        "ARROWRIGHT" => 0x27,
        "ARROWDOWN" => 0x28,
        "`" => 0xC0,
        "-" => 0xBD,
        "=" => 0xBB,
        "[" => 0xDB,
        "]" => 0xDD,
        "\\" => 0xDC,
        ";" => 0xBA,
        "'" => 0xDE,
        "," => 0xBC,
        "." => 0xBE,
        "/" => 0xBF,
        _ => return None,
    })
}

#[derive(Clone, PartialEq, Debug)]
pub struct Hotkey {
    ctrl: bool,
    alt: bool,
    shift: bool,
    vk: i32,
}

impl Hotkey {
    pub fn parse(s: &str) -> Option<Self> {
        let mut hk = Hotkey { ctrl: false, alt: false, shift: false, vk: 0 };
        for part in s.split('+') {
            match part.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => hk.ctrl = true,
                "alt" => hk.alt = true,
                "shift" => hk.shift = true,
                _ => hk.vk = parse_vk(part)?,
            }
        }
        (hk.vk != 0).then_some(hk)
    }

    pub fn is_down(&self) -> bool {
        key_down(self.vk)
            && self.ctrl == key_down(0x11)
            && self.alt == key_down(0x12)
            && self.shift == key_down(0x10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkeys() {
        let h = Hotkey::parse("Ctrl+Shift+L").unwrap();
        assert!(h.ctrl && h.shift && !h.alt && h.vk == 0x4C);
        assert_eq!(Hotkey::parse("F8").unwrap().vk, 0x77);
        assert_eq!(Hotkey::parse("Alt+ ").unwrap().vk, 0x20);
        assert!(Hotkey::parse("Alt+Nope").is_none());
        assert!(Hotkey::parse("Alt").is_none());
    }
}
