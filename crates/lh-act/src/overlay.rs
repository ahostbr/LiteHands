//! Overlay window (T3.1) + driving indicator (T3.2).
//!
//! One transparent, topmost, CLICK-THROUGH window spanning the virtual
//! desktop: `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW |
//! WS_EX_NOACTIVATE`. It draws the pointer ring, arrows, boxes and captions
//! the model asks for, plus — while input is allowed — a 3 px accent border
//! around every monitor and the caption "LiteHands is driving — Shift+Esc to
//! stop". It never takes focus (Ryan: never force window focus; the ex-style
//! set above is what guarantees it).
//!
//! The drawing core is pure pixel math on a BGRA buffer, so every shape is
//! fixture-tested without a window. Only the window plumbing is Windows.

/// BGRA premultiplied buffer, row-major, `w` columns.
pub type Buffer = Vec<u32>;

/// Accent color for rings, borders and captions (documented choice; the
/// driving indicator border is 3 px of this over every monitor).
pub const ACCENT: (u8, u8, u8) = (88, 196, 255);

/// The action waiting for a yes (Confirm mode): amber, so it never reads as
/// the driving border.
pub const PENDING_COLOR: (u8, u8, u8) = (255, 196, 88);
/// The dark plate behind captions, so they read on any background.
pub const PLATE: (u8, u8, u8, u8) = (16, 18, 24, 200);

pub const DRIVING_CAPTION: &str = "LiteHands is driving — Shift+Esc to stop";
pub const BORDER_THICKNESS: i32 = 3;
pub const RING_RADIUS: i32 = 24;
pub const RING_THICKNESS: i32 = 3;

pub fn clear(buf: &mut Buffer) {
    for px in buf.iter_mut() {
        *px = 0;
    }
}

/// Write one pixel, premultiplying the alpha (layered windows expect it).
pub fn put_pixel(buf: &mut [u32], w: usize, x: i32, y: i32, rgba: (u8, u8, u8, u8)) {
    // Without the `x >= w` test a point off the right edge wrapped onto the
    // next row's left edge.
    if x < 0 || y < 0 || x as usize >= w {
        return;
    }
    let idx = (y as usize) * w + (x as usize);
    let Some(px) = buf.get_mut(idx) else { return };
    let (r, g, b, a) = rgba;
    let premul = |c: u8| (c as u32 * a as u32 / 255) as u32;
    *px = premul(b) | (premul(g) << 8) | (premul(r) << 16) | ((a as u32) << 24);
}

pub fn alpha_at(buf: &[u32], w: usize, x: i32, y: i32) -> u8 {
    if x < 0 || y < 0 || x as usize >= w {
        return 0;
    }
    match buf.get((y as usize) * w + (x as usize)) {
        Some(px) => (px >> 24) as u8,
        None => 0,
    }
}

/// Composite one colour over what is already there (premultiplied "over").
pub fn blend_pixel(buf: &mut [u32], w: usize, x: i32, y: i32, rgba: (u8, u8, u8, u8)) {
    if x < 0 || y < 0 || x as usize >= w {
        return;
    }
    let Some(px) = buf.get_mut((y as usize) * w + (x as usize)) else { return };
    let (r, g, b, a) = (rgba.0 as u32, rgba.1 as u32, rgba.2 as u32, rgba.3 as u32);
    let inv = 255 - a;
    let mix = |src: u32, shift: u32| src * a / 255 + ((*px >> shift) & 0xFF) * inv / 255;
    *px = mix(b, 0) | (mix(g, 8) << 8) | (mix(r, 16) << 16) | ((a + ((*px >> 24) & 0xFF) * inv / 255) << 24);
}

pub fn fill_rect(buf: &mut [u32], w: usize, x: i32, y: i32, bw: i32, bh: i32, rgba: (u8, u8, u8, u8)) {
    for dy in 0..bh.max(0) {
        for dx in 0..bw.max(0) {
            blend_pixel(buf, w, x + dx, y + dy, rgba);
        }
    }
}

/// Lay text ink in `color` onto `buf` at (x, y). `glyph` is BGRA text drawn
/// white on black; how bright a pixel is says how much ink it holds.
#[allow(clippy::too_many_arguments)]
pub fn blend_glyph(buf: &mut [u32], w: usize, x: i32, y: i32, glyph: &[u32], gw: usize, gh: usize, color: (u8, u8, u8)) {
    for row in 0..gh {
        for col in 0..gw {
            let Some(px) = glyph.get(row * gw + col) else { return };
            let ink = (px & 0xFF).max((px >> 8) & 0xFF).max((px >> 16) & 0xFF) as u8;
            if ink > 0 {
                blend_pixel(buf, w, x + col as i32, y + row as i32, (color.0, color.1, color.2, ink));
            }
        }
    }
}

/// `text` cut to `max` characters, with an ellipsis when cut.
pub fn fit(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Circle outline of radius `r`, thickness `t`, centered at (cx, cy).
pub fn ring(buf: &mut [u32], w: usize, cx: i32, cy: i32, r: i32, t: i32, color: (u8, u8, u8)) {
    let half = t / 2;
    for dy in -(r + half)..=(r + half) {
        for dx in -(r + half)..=(r + half) {
            let dist = ((dx * dx + dy * dy) as f64).sqrt();
            if (dist - r as f64).abs() <= half as f64 + 0.5 {
                put_pixel(buf, w, cx + dx, cy + dy, (color.0, color.1, color.2, 255));
            }
        }
    }
}

/// Rectangle outline, thickness `t`.
pub fn rect_outline(
    buf: &mut [u32],
    w: usize,
    h: usize,
    x: i32,
    y: i32,
    bw: i32,
    bh: i32,
    t: i32,
    color: (u8, u8, u8),
) {
    for i in 0..t {
        // top / bottom / left / right edges
        for dx in 0..bw {
            put_pixel(buf, w, x + dx, y + i, (color.0, color.1, color.2, 255));
            put_pixel(buf, w, x + dx, y + bh - 1 - i, (color.0, color.1, color.2, 255));
        }
        for dy in 0..bh {
            put_pixel(buf, w, x + i, y + dy, (color.0, color.1, color.2, 255));
            put_pixel(buf, w, x + bw - 1 - i, y + dy, (color.0, color.1, color.2, 255));
        }
    }
    let _ = h;
}

/// Thick line (arrow shafts draw with this); head is two short strokes.
pub fn line(buf: &mut [u32], w: usize, x0: i32, y0: i32, x1: i32, y1: i32, t: i32, color: (u8, u8, u8)) {
    let (mut x, mut y) = (x0, y0);
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        for oy in 0..t.max(1) {
            for ox in 0..t.max(1) {
                put_pixel(buf, w, x + ox, y + oy, (color.0, color.1, color.2, 255));
            }
        }
        if x == x1 && y == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
    }
}

pub fn arrow(buf: &mut [u32], w: usize, x0: i32, y0: i32, x1: i32, y1: i32, color: (u8, u8, u8)) {
    line(buf, w, x0, y0, x1, y1, RING_THICKNESS, color);
    // Head: two strokes back from the tip at +/-30 degrees.
    let (ang_x, ang_y) = (x0 - x1, y0 - y1);
    let len = ((ang_x * ang_x + ang_y * ang_y) as f64).sqrt().max(1.0);
    let ux = ang_x as f64 / len;
    let uy = ang_y as f64 / len;
    for (cxx, cyy) in [(0.5, 0.86), (-0.5, 0.86)] {
        let hx = (ux * cxx - uy * cyy) * 18.0;
        let hy = (ux * cyy + uy * cxx) * 18.0;
        line(buf, w, x1, y1, (x1 as f64 + hx) as i32, (y1 as f64 + hy) as i32, RING_THICKNESS, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_zeroes_and_put_pixel_premultiplies() {
        let mut buf = vec![0xFFFFFFFF; 4];
        clear(&mut buf);
        assert!(buf.iter().all(|p| *p == 0));
        // Half-alpha red: premultiplied BGRA = blue 0, red 128, alpha 128.
        put_pixel(&mut buf, 2, 1, 0, (255, 0, 0, 128));
        let px = buf[1];
        assert_eq!(px >> 24, 128);
        assert_eq!(px & 0xFF, 0, "blue stays 0 for red");
        assert_eq!((px >> 16) & 0xFF, 128, "red premultiplied");
        assert_eq!(alpha_at(&buf, 2, 1, 0), 128);
        assert_eq!(alpha_at(&buf, 2, 99, 0), 0, "out of bounds reads 0");
    }

    #[test]
    fn a_point_past_the_right_edge_does_not_wrap_to_the_next_row() {
        let (w, h) = (4, 3);
        let mut buf = vec![0; w * h];
        put_pixel(&mut buf, w, 4, 0, (255, 255, 255, 255));
        blend_pixel(&mut buf, w, 5, 1, (255, 255, 255, 255));
        assert!(buf.iter().all(|p| *p == 0), "nothing drawn: {buf:?}");
        assert_eq!(alpha_at(&buf, w, 4, 0), 0);
    }

    #[test]
    fn glyph_brightness_becomes_ink_over_the_plate() {
        let w = 4;
        let mut buf = vec![0; w];
        fill_rect(&mut buf, w, 0, 0, 4, 1, PLATE);
        assert_eq!(buf[0] >> 24, PLATE.3 as u32, "plate alpha");
        // White, half-grey, black: full ink, half ink, none.
        let glyph = [0x00FF_FFFF, 0x0080_8080, 0];
        blend_glyph(&mut buf, w, 0, 0, &glyph, 3, 1, (255, 196, 88));
        assert_eq!(buf[0], 0xFF_FF_C4_58, "full ink is the colour, opaque");
        assert!(buf[1] >> 24 > PLATE.3 as u32 && buf[1] >> 24 < 255, "half ink in between");
        assert_eq!(buf[2], buf[3], "no ink leaves the plate");
    }

    #[test]
    fn fit_cuts_long_text_with_an_ellipsis() {
        assert_eq!(fit("short", 10), "short");
        assert_eq!(fit("abcdefghij", 5), "abcd…");
        assert_eq!(fit("éééééé", 3).chars().count(), 3, "counts characters, not bytes");
    }

    #[test]
    fn ring_is_an_outline_not_a_disc() {
        let w = 100;
        let mut buf = vec![0; w * w];
        ring(&mut buf, w, 50, 50, RING_RADIUS, RING_THICKNESS, ACCENT);
        assert_eq!(alpha_at(&buf, w, 50, 50), 0, "center stays clear");
        assert!(alpha_at(&buf, w, 50 + RING_RADIUS, 50) > 0, "ring hits at radius");
        assert_eq!(alpha_at(&buf, w, 50, 50 - RING_RADIUS), alpha_at(&buf, w, 50 + RING_RADIUS, 50));
    }

    #[test]
    fn rect_outline_draws_edges_only() {
        let (w, h) = (40, 30);
        let mut buf = vec![0; w * h];
        rect_outline(&mut buf, w, h, 5, 5, 20, 10, BORDER_THICKNESS, ACCENT);
        assert!(alpha_at(&buf, w, 5, 5) > 0, "corner");
        assert!(alpha_at(&buf, w, 24, 5) > 0, "top edge");
        assert_eq!(alpha_at(&buf, w, 15, 10), 0, "interior clear");
        assert!(alpha_at(&buf, w, 5, 14) > 0, "bottom edge at y+bh-1");
    }

    #[test]
    fn line_and_arrow_land_on_endpoints() {
        let w = 64;
        let mut buf = vec![0; w * w];
        line(&mut buf, w, 0, 0, 30, 30, 2, ACCENT);
        assert!(alpha_at(&buf, w, 30, 30) > 0);
        assert!(alpha_at(&buf, w, 0, 0) > 0);
        let mut buf2 = vec![0; w * w];
        arrow(&mut buf2, w, 5, 5, 40, 40, ACCENT);
        assert!(alpha_at(&buf2, w, 40, 40) > 0, "arrow tip");
    }
}

// ---------------------------------------------------------------------------
// Window plumbing (windows only)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod window {
    use super::{ACCENT, Buffer, DRIVING_CAPTION, PENDING_COLOR};
    use crate::actions::{Mark, MarkKind, PendingAction};
    use lh_perceive::monitors::Monitor;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{GetLastError, HWND, POINT, RECT, SIZE};
    use windows_sys::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
        CreateDIBSection, CreateFontW, DIB_RGB_COLORS, DT_NOPREFIX, DT_SINGLELINE, DeleteDC,
        DeleteObject, DrawTextW, GdiFlush, GetTextExtentPoint32W, HDC, SelectObject, SetBkMode,
        SetTextColor, TRANSPARENT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, RegisterClassExW,
        SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
        ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WNDCLASSEXW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    fn class_name_ptr() -> *const u16 {
        windows_sys::core::w!("LiteHandsOverlay")
    }

    fn h_instance() -> windows_sys::Win32::Foundation::HINSTANCE {
        unsafe { windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) }
    }

    fn class_atom() -> u16 {
        static ATOM: OnceLock<u16> = OnceLock::new();
        *ATOM.get_or_init(|| {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: h_instance(),
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            unsafe { RegisterClassExW(&wc) }
        })
    }

    /// Everything goes to the default handler. (Returning 0 for every message,
    /// as before, fails WM_NCCREATE, so CreateWindowExW returned null.)
    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// What the overlay shows.
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Scene {
        pub driving: bool,
        pub pending: Option<PendingAction>,
        pub pointer: Option<(i32, i32)>,
        pub marks: Vec<Mark>,
    }

    impl Scene {
        pub fn is_empty(&self) -> bool {
            !self.driving && self.pending.is_none() && self.pointer.is_none() && self.marks.is_empty()
        }
    }

    /// The overlay: a layered, click-through, topmost window over the whole
    /// virtual desktop whose pixels we own. Not `Send`: it lives on the
    /// thread that made it, which also pumps its messages.
    pub struct Overlay {
        pub hwnd: HWND,
        pub w: usize,
        pub h: usize,
        pub min_x: i32,
        pub min_y: i32,
        pub monitors: Vec<Monitor>,
        pub buf: Buffer,
        mem_dc: HDC,
        old_bmp: *mut std::ffi::c_void,
        bmp: *mut std::ffi::c_void,
        bits: *mut u32,
        visible: bool,
    }

    impl Overlay {
        pub fn create() -> Result<Self, String> {
            let layout = lh_perceive::capture::enumerate_run()?;
            let monitors = layout.monitors().to_vec();
            let min_x = monitors.iter().map(|m| m.left).min().unwrap_or(0);
            let min_y = monitors.iter().map(|m| m.top).min().unwrap_or(0);
            let max_x = monitors.iter().map(|m| m.left + m.width as i32).max().unwrap_or(0);
            let max_y = monitors.iter().map(|m| m.top + m.height as i32).max().unwrap_or(0);
            let (w, h) = ((max_x - min_x) as usize, (max_y - min_y) as usize);
            if class_atom() == 0 {
                return Err(format!("RegisterClassExW failed for overlay: err {}", unsafe {
                    GetLastError()
                }));
            }
            let ex_style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
            let hwnd = unsafe {
                CreateWindowExW(
                    ex_style,
                    class_name_ptr(),
                    windows_sys::core::w!("LiteHands overlay"),
                    WS_POPUP,
                    min_x,
                    min_y,
                    w as i32,
                    h as i32,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    h_instance(),
                    std::ptr::null(),
                )
            };
            if hwnd.is_null() {
                return Err(format!("CreateWindowExW failed for overlay: err {}", unsafe {
                    GetLastError()
                }));
            }
            // The source DC UpdateLayeredWindow reads from: a memory DC with
            // our DIB selected into it for the overlay's whole life.
            let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w as i32;
            bmi.bmiHeader.biHeight = -(h as i32); // top-down
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let mem_dc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
            let bmp = unsafe {
                CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0)
            };
            if mem_dc.is_null() || bmp.is_null() || bits.is_null() {
                unsafe {
                    if !bmp.is_null() {
                        DeleteObject(bmp);
                    }
                    if !mem_dc.is_null() {
                        DeleteDC(mem_dc);
                    }
                    DestroyWindow(hwnd);
                }
                return Err("CreateDIBSection failed for overlay".to_string());
            }
            let old_bmp = unsafe { SelectObject(mem_dc, bmp) };
            Ok(Self {
                hwnd,
                w,
                h,
                min_x,
                min_y,
                monitors,
                buf: vec![0; w * h],
                mem_dc,
                old_bmp,
                bmp,
                bits: bits as *mut u32,
                visible: false,
            })
        }

        /// Screen coords -> buffer coords.
        pub fn local(&self, x: i32, y: i32) -> (i32, i32) {
            (x - self.min_x, y - self.min_y)
        }

        /// Draw `scene` into the buffer, then show it (or hide the window
        /// when there is nothing to show).
        pub fn render(&mut self, scene: &Scene) -> Result<(), String> {
            self.paint(scene);
            if scene.is_empty() {
                self.hide();
                return Ok(());
            }
            self.present()
        }

        /// The buffer half of [`Overlay::render`], with no window calls.
        pub fn paint(&mut self, scene: &Scene) {
            super::clear(&mut self.buf);
            let primary = self.monitors.iter().find(|m| m.primary).or(self.monitors.first()).copied();
            let Some(primary) = primary else { return };
            let centre_x = self.local(primary.left + (primary.width / 2) as i32, 0).0;
            let mut caption_y = self.local(0, primary.top).1 + 14;
            if scene.driving {
                // T3.2: 3 px accent border around EVERY monitor.
                for m in self.monitors.clone() {
                    let (lx, ly) = self.local(m.left, m.top);
                    super::rect_outline(
                        &mut self.buf,
                        self.w,
                        self.h,
                        lx,
                        ly,
                        m.width as i32,
                        m.height as i32,
                        super::BORDER_THICKNESS,
                        ACCENT,
                    );
                }
                self.caption(centre_x, caption_y, DRIVING_CAPTION, ACCENT);
                caption_y += 48;
            }
            if let Some((x, y)) = scene.pointer {
                let (lx, ly) = self.local(x, y);
                super::ring(&mut self.buf, self.w, lx, ly, super::RING_RADIUS, super::RING_THICKNESS, ACCENT);
            }
            for mark in &scene.marks {
                let (ax, ay) = self.local(mark.at.0, mark.at.1);
                let (bx, by) = mark.to.map(|(x, y)| self.local(x, y)).unwrap_or((ax, ay));
                let label_y = match mark.kind {
                    MarkKind::Ring => {
                        super::ring(&mut self.buf, self.w, ax, ay, super::RING_RADIUS, super::RING_THICKNESS, ACCENT);
                        ay + super::RING_RADIUS + 8
                    }
                    MarkKind::Box => {
                        let (x0, y0) = (ax.min(bx), ay.min(by));
                        let (bw, bh) = ((ax - bx).abs().max(1), (ay - by).abs().max(1));
                        super::rect_outline(&mut self.buf, self.w, self.h, x0, y0, bw, bh, super::BORDER_THICKNESS, ACCENT);
                        y0 + bh + 8
                    }
                    MarkKind::Arrow => {
                        super::arrow(&mut self.buf, self.w, ax, ay, bx, by, ACCENT);
                        ay + 12
                    }
                };
                if let Some(label) = &mark.label {
                    self.caption(ax, label_y, &super::fit(label, 60), ACCENT);
                }
            }
            if let Some(action) = &scene.pending {
                if let Some((x, y)) = action.at {
                    let (lx, ly) = self.local(x, y);
                    super::ring(&mut self.buf, self.w, lx, ly, super::RING_RADIUS, super::RING_THICKNESS, PENDING_COLOR);
                }
                let text = format!("Waiting for your yes: {}", super::fit(&action.summary, 90));
                self.caption(centre_x, caption_y, &text, PENDING_COLOR);
            }
        }

        fn present(&mut self) -> Result<(), String> {
            unsafe {
                std::ptr::copy_nonoverlapping(self.buf.as_ptr(), self.bits, self.buf.len());
                let dst = POINT { x: self.min_x, y: self.min_y };
                let size = SIZE { cx: self.w as i32, cy: self.h as i32 };
                let src = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let ok = UpdateLayeredWindow(
                    self.hwnd,
                    std::ptr::null_mut(),
                    &dst,
                    &size,
                    self.mem_dc,
                    &src,
                    0,
                    &blend,
                    ULW_ALPHA,
                );
                if ok == 0 {
                    return Err(format!("UpdateLayeredWindow failed: err {}", GetLastError()));
                }
                if !self.visible {
                    ShowWindow(self.hwnd, SW_SHOWNOACTIVATE); // never takes focus
                    self.visible = true;
                }
                // Above windows that became topmost after us.
                SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
            Ok(())
        }

        pub fn hide(&mut self) {
            if self.visible {
                unsafe { ShowWindow(self.hwnd, SW_HIDE) };
                self.visible = false;
            }
        }

        /// `text` centred on `cx`, top at `y` (buffer coords), in `color` on
        /// a dark plate. GDI draws white grayscale-antialiased text into a
        /// scratch DIB; its brightness becomes the alpha.
        fn caption(&mut self, cx: i32, y: i32, text: &str, color: (u8, u8, u8)) {
            let wide: Vec<u16> = text.encode_utf16().collect();
            unsafe {
                let dc = CreateCompatibleDC(std::ptr::null_mut());
                if dc.is_null() {
                    return;
                }
                // 600 weight, ANTIALIASED_QUALITY (4): gray edges, no colour fringes.
                let font = CreateFontW(-22, 0, 0, 0, 600, 0, 0, 0, 0, 0, 0, 4, 0, windows_sys::core::w!("Segoe UI"));
                let old_font = SelectObject(dc, font);
                let mut size = SIZE { cx: 0, cy: 0 };
                GetTextExtentPoint32W(dc, wide.as_ptr(), wide.len() as i32, &mut size);
                let mut bmi: BITMAPINFO = std::mem::zeroed();
                bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                bmi.bmiHeader.biWidth = size.cx;
                bmi.bmiHeader.biHeight = -size.cy;
                bmi.bmiHeader.biPlanes = 1;
                bmi.bmiHeader.biBitCount = 32;
                let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
                let dib = if size.cx > 0 && size.cy > 0 {
                    CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0)
                } else {
                    std::ptr::null_mut()
                };
                if !dib.is_null() && !bits.is_null() {
                    // A new DIB section is all zeros: black, which is "no ink".
                    let old_bmp = SelectObject(dc, dib);
                    SetBkMode(dc, TRANSPARENT as i32);
                    SetTextColor(dc, 0x00FF_FFFF);
                    let mut rect = RECT { left: 0, top: 0, right: size.cx, bottom: size.cy };
                    DrawTextW(dc, wide.as_ptr(), wide.len() as i32, &mut rect, DT_NOPREFIX | DT_SINGLELINE);
                    GdiFlush();
                    let (gw, gh) = (size.cx as usize, size.cy as usize);
                    let glyph = std::slice::from_raw_parts(bits as *const u32, gw * gh);
                    let x0 = cx - size.cx / 2;
                    super::fill_rect(&mut self.buf, self.w, x0 - 12, y - 6, size.cx + 24, size.cy + 12, super::PLATE);
                    super::blend_glyph(&mut self.buf, self.w, x0, y, glyph, gw, gh, color);
                    SelectObject(dc, old_bmp);
                    DeleteObject(dib);
                }
                SelectObject(dc, old_font);
                DeleteObject(font);
                DeleteDC(dc);
            }
        }
    }

    impl Drop for Overlay {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.mem_dc, self.old_bmp);
                DeleteObject(self.bmp);
                DeleteDC(self.mem_dc);
                DestroyWindow(self.hwnd);
            }
        }
    }
}

#[cfg(windows)]
pub use window::{Overlay, Scene};

// ---------------------------------------------------------------------------
// The overlay as the app's Surface: one thread owns the window
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod surface {
    use super::{Overlay, Scene};
    use crate::actions::{Mark, PendingAction, Surface};
    use lh_log::{Log, Stage};
    use serde_json::json;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    enum Cmd {
        Driving(bool),
        Pending(Option<PendingAction>),
        Pointer(Option<(i32, i32)>),
        Mark(Mark),
    }

    /// Marks kept at once; the oldest goes first.
    const MAX_MARKS: usize = 32;

    /// [`Surface`] backed by the overlay window. The window lives on its own
    /// thread, which pumps its messages and redraws on every change; this
    /// handle only sends to it. Dropping the handle closes the window.
    pub struct OverlaySurface {
        tx: mpsc::Sender<Cmd>,
    }

    impl OverlaySurface {
        /// RUNTIME ONLY: opens the overlay window. Never called from tests.
        pub fn start(log: Arc<Log>) -> Result<Arc<Self>, String> {
            let (tx, rx) = mpsc::channel::<Cmd>();
            let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
            std::thread::Builder::new()
                .name("lh-overlay".into())
                .spawn(move || match Overlay::create() {
                    Ok(overlay) => {
                        let _ = ready_tx.send(Ok(()));
                        run(overlay, rx, log);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                })
                .map_err(|e| format!("overlay thread: {e}"))?;
            ready_rx
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| "the overlay window did not come up in 5 s".to_string())??;
            Ok(Arc::new(Self { tx }))
        }
    }

    impl Surface for OverlaySurface {
        fn driving(&self, on: bool) {
            let _ = self.tx.send(Cmd::Driving(on));
        }
        fn pending(&self, action: Option<&PendingAction>) {
            let _ = self.tx.send(Cmd::Pending(action.cloned()));
        }
        fn pointer(&self, at: Option<(i32, i32)>) {
            let _ = self.tx.send(Cmd::Pointer(at));
        }
        fn mark(&self, mark: &Mark) {
            let _ = self.tx.send(Cmd::Mark(mark.clone()));
        }
    }

    fn run(mut overlay: Overlay, rx: mpsc::Receiver<Cmd>, log: Arc<Log>) {
        let mut scene = Scene::default();
        loop {
            let first = match rx.recv_timeout(Duration::from_millis(30)) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            if let Some(cmd) = first {
                // Apply everything queued, then draw once.
                for cmd in std::iter::once(cmd).chain(rx.try_iter()) {
                    match cmd {
                        Cmd::Driving(on) => {
                            scene.driving = on;
                            if !on {
                                // The task is over: its pointer and marks go too.
                                scene.pointer = None;
                                scene.marks.clear();
                            }
                        }
                        Cmd::Pending(action) => scene.pending = action,
                        Cmd::Pointer(at) => scene.pointer = at,
                        Cmd::Mark(mark) => {
                            if scene.marks.len() == MAX_MARKS {
                                scene.marks.remove(0);
                            }
                            scene.marks.push(mark);
                        }
                    }
                }
                if let Err(e) = overlay.render(&scene) {
                    let _ = log.emit(Stage::Task, "overlay_error", json!({ "error": e }));
                }
            }
            pump_messages();
        }
    }

    fn pump_messages() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
        };
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(windows)]
pub use surface::OverlaySurface;

/// Opens a real window over the desktop, so it runs only with
/// `LITEACT_OVERLAY_TEST=1` (Sentinel: no windows from tests). When it runs,
/// every failure fails it.
#[cfg(test)]
#[cfg(windows)]
mod window_tests {
    use super::*;
    use crate::actions::PendingAction;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT,
    };

    #[test]
    fn gated_overlay_window_shows_the_indicator_and_the_waiting_action() {
        if std::env::var("LITEACT_OVERLAY_TEST").as_deref() != Ok("1") {
            eprintln!("gated: set LITEACT_OVERLAY_TEST=1 to open the overlay window");
            return;
        }
        let _ = lh_perceive::capture::set_dpi_awareness();
        let mut overlay = Overlay::create().expect("overlay window");
        let ex = unsafe { GetWindowLongPtrW(overlay.hwnd, GWL_EXSTYLE) } as u32;
        for (flag, name) in [
            (WS_EX_LAYERED, "layered"),
            (WS_EX_TRANSPARENT, "click-through"),
            (WS_EX_NOACTIVATE, "never activates"),
            (WS_EX_TOPMOST, "topmost"),
        ] {
            assert_ne!(ex & flag, 0, "{name}");
        }
        let primary = *overlay.monitors.iter().find(|m| m.primary).unwrap();
        let at = (primary.left + 200, primary.top + 300);
        let scene = Scene {
            driving: true,
            pending: Some(PendingAction { id: 1, kind: "click".into(), summary: "Left click".into(), at: Some(at) }),
            ..Default::default()
        };
        overlay.render(&scene).expect("UpdateLayeredWindow takes our pixels");

        for m in overlay.monitors.clone() {
            let (lx, ly) = overlay.local(m.left, m.top);
            assert!(alpha_at(&overlay.buf, overlay.w, lx, ly) > 0, "border corner of monitor {}", m.id);
            assert!(alpha_at(&overlay.buf, overlay.w, lx + 100, ly + 1) > 0, "top edge of monitor {}", m.id);
        }
        let (rx, ry) = overlay.local(at.0 + RING_RADIUS, at.1);
        assert!(alpha_at(&overlay.buf, overlay.w, rx, ry) > 0, "ring at the waiting click");
        // Caption ink: some pixel brighter than the plate in the band under
        // the primary's top border, around its centre.
        let (cx, top) = overlay.local(primary.left + (primary.width / 2) as i32, primary.top);
        let bright = (cx - 200..cx + 200).any(|x| {
            (top + 14..top + 40).any(|y| {
                let px = overlay.buf[(y as usize) * overlay.w + x as usize];
                (px >> 8 & 0xFF) > 120
            })
        });
        assert!(bright, "driving caption ink present");

        overlay.render(&Scene::default()).unwrap();
        assert!(overlay.buf.iter().all(|p| *p == 0), "an empty scene clears everything");
    }
}
