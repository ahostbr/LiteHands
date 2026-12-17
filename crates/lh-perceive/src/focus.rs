//! Where keyboard input lands right now: the text caret when the focused app
//! shows a system caret, and the foreground window. Virtual-desktop pixels
//! (the process is per-monitor DPI aware, see `capture::set_dpi_awareness`).
//! Read-only: nothing here sends input or changes focus.

use windows_sys::Win32::{
    Foundation::{POINT, RECT},
    Graphics::Gdi::ClientToScreen,
    UI::WindowsAndMessaging::{GUITHREADINFO, GetForegroundWindow, GetGUIThreadInfo, GetWindowRect, GetWindowThreadProcessId},
};

/// A rectangle in virtual-desktop pixels, `left..right` by `top..bottom`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    fn of(r: RECT) -> Option<ScreenRect> {
        (r.right > r.left && r.bottom > r.top).then_some(ScreenRect { left: r.left, top: r.top, right: r.right, bottom: r.bottom })
    }

    pub fn center(&self) -> (i32, i32) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }
}

/// The foreground window's rectangle.
pub fn foreground() -> Option<ScreenRect> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut r: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut r) == 0 {
            return None;
        }
        ScreenRect::of(r)
    }
}

/// Any top-level window's rectangle, by handle.
pub fn window_rect(hwnd: isize) -> Option<ScreenRect> {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd as _, &mut r) == 0 {
            return None;
        }
        ScreenRect::of(r)
    }
}

/// The text caret of the foreground window's thread, when it has one. Many
/// modern apps (WinUI, browsers) draw their own caret and report none.
pub fn caret() -> Option<ScreenRect> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return None;
        }
        let thread = GetWindowThreadProcessId(fg, std::ptr::null_mut());
        let mut info: GUITHREADINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        if GetGUIThreadInfo(thread, &mut info) == 0 || info.hwndCaret.is_null() {
            return None;
        }
        let r = info.rcCaret;
        let mut a = POINT { x: r.left, y: r.top };
        let mut b = POINT { x: r.right.max(r.left + 1), y: r.bottom };
        if ClientToScreen(info.hwndCaret, &mut a) == 0 || ClientToScreen(info.hwndCaret, &mut b) == 0 {
            return None;
        }
        ScreenRect::of(RECT { left: a.x, top: a.y, right: b.x, bottom: b.y })
    }
}
