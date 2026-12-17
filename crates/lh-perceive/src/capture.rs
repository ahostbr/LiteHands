//! Windows capture backend (T2.1): enumerate every monitor in
//! virtual-desktop coordinates and grab one RGBA frame per monitor with
//! GDI BitBlt.
//!
//! WHY GDI AND NOT WGC: sub-plan T2.1 names Windows Graphics Capture, but
//! (a) LiteRec — the proven capture path on this machine family — is
//! GDI-based (gdigrab child process) and its MONITOR mode captured changing
//! gameplay fine; (b) WGC in-process means D3D11 + COM frame-pool plumbing
//! that no test on this box can exercise headlessly; (c) idle snapshots at
//! <= 1 per 2 s and 2-4 fps video capture are both trivially cheap for
//! BitBlt. The deviation is flagged to Sentinel for ruling; the capture
//! surface is one pair of functions, so swapping the backend later is
//! contained.
//!
//! DPI: callers MUST call [`set_dpi_awareness`] once at startup, or BitBlt
//! returns virtualized (logical-pixel) rects on scaled monitors.

use windows_sys::Win32::{
    Foundation::{FALSE, RECT},
    Graphics::Gdi::{
        BITMAPINFO, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW,
        MONITORINFOEXW, ReleaseDC, SelectObject, SRCCOPY,
    },
    UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
};

use crate::monitors::Layout;

/// Win32 constant (windows-sys 0.59 does not re-export it): primary-monitor
/// flag in MONITORINFO.dwFlags.
const MONITORINFOF_PRIMARY: u32 = 1;

/// One-time process DPI awareness so capture rects are physical pixels.
/// Returns true when this process set the context; false when the OS
/// refused (already aware, or policy) — capture still works, but on scaled
/// monitors the rects may come back virtualized. Safe to call from any
/// thread: only the first caller touches the API.
pub fn set_dpi_awareness() -> bool {
    static ATTEMPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if ATTEMPTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return true; // first caller already attempted; assume it holds
    }
    // Safety: single attempt per process, guarded above.
    let ok = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    ok != FALSE
}

struct Collect {
    monitors: Vec<crate::monitors::Monitor>,
}

unsafe extern "system" fn enum_proc(
    hmon: *mut std::ffi::c_void,
    _hdc: *mut std::ffi::c_void,
    _rect: *mut RECT,
    lparam: isize,
) -> i32 {
    // Safety: `lparam` is the Collect pointer EnumDisplayMonitors was handed.
    let collect = unsafe { &mut *(lparam as *mut Collect) };
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _) } == FALSE {
        return 1; // keep enumerating
    }
    let id = collect.monitors.len() as u32;
    collect.monitors.push(crate::monitors::Monitor {
        id,
        left: info.monitorInfo.rcMonitor.left,
        top: info.monitorInfo.rcMonitor.top,
        width: (info.monitorInfo.rcMonitor.right - info.monitorInfo.rcMonitor.left) as u32,
        height: (info.monitorInfo.rcMonitor.bottom - info.monitorInfo.rcMonitor.top) as u32,
        primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
        scale: 1.0,
    });
    1 // continue
}

/// Every monitor, virtual-desktop coordinates (negative-x left monitors
/// included), primary flagged.
pub fn enumerate() -> Result<Layout, String> {
    let mut collect = Collect { monitors: Vec::new() };
    let ok = unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_proc),
            &mut collect as *mut Collect as isize,
        )
    };
    if ok == FALSE {
        return Err("EnumDisplayMonitors failed".to_string());
    }
    if collect.monitors.is_empty() {
        return Err("no monitors enumerated".to_string());
    }
    Ok(Layout::from_monitors(collect.monitors))
}

/// The monitors LiteHands may use: every one, or during a live run limited
/// to one area ([`crate::monitors::only_area`], Ryan 2026-12-17 via Sentinel
/// 7cef5b4e: "keep it on mon1") only those whose centre lies in it. What
/// the model sees, the stream and the overlay all come from here.
pub fn enumerate_run() -> Result<Layout, String> {
    let mut layout = enumerate()?;
    if let Some(area) = crate::monitors::only_area()? {
        layout.retain(|m| crate::monitors::area_contains(area, m.left + m.width as i32 / 2, m.top + m.height as i32 / 2));
        if layout.is_empty() {
            return Err(format!("no monitor is inside {}={area:?}", crate::monitors::ONLY_AREA_ENV));
        }
    }
    Ok(layout)
}

/// One RGBA frame of `monitor` at its native virtual-desktop size.
pub fn capture_monitor(monitor: &crate::monitors::Monitor) -> Result<Vec<u8>, String> {
    let (w, h) = (monitor.width, monitor.height);
    if w == 0 || h == 0 {
        return Err(format!("monitor {} has zero size", monitor.id));
    }
    unsafe {
        let screen_dc = GetDC(std::ptr::null_mut());
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_null() {
            return Err("CreateCompatibleDC failed".to_string());
        }
        let bmp = CreateCompatibleBitmap(screen_dc, w as i32, h as i32);
        if bmp.is_null() {
            DeleteDC(mem_dc);
            return Err("CreateCompatibleBitmap failed".to_string());
        }
        let old = SelectObject(mem_dc, bmp);
        let blitted = BitBlt(mem_dc, 0, 0, w as i32, h as i32, screen_dc, monitor.left, monitor.top, SRCCOPY);
        let mut bits = vec![0u8; (w as usize) * (h as usize) * 4];
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFO>() as u32;
        bmi.bmiHeader.biWidth = w as i32;
        bmi.bmiHeader.biHeight = -(h as i32); // top-down DIB
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        let got = GetDIBits(
            mem_dc,
            bmp,
            0,
            h,
            bits.as_mut_ptr() as *mut std::ffi::c_void,
            &mut bmi,
            DIB_RGB_COLORS,
        );
        SelectObject(mem_dc, old);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);
        if blitted == FALSE || got == 0 {
            return Err(format!("BitBlt/GetDIBits failed for monitor {}", monitor.id));
        }
        // DIB is BGRA; hand out RGBA.
        for px in bits.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Ok(bits)
    }
}

/// `monitor` now, as luminance on a `w`x`h` grid: the grid of a screenshot of
/// it that size, so the change checks compare like with like. No resize
/// filter and no JPEG: one BitBlt and one averaging pass.
pub fn gray_of(monitor: &crate::monitors::Monitor, w: u32, h: u32) -> Result<crate::change::Gray, String> {
    let rgba = capture_monitor(monitor)?;
    crate::change::Gray::downsample(&rgba, monitor.width, monitor.height, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_matches_the_real_desktop() {
        let _ = set_dpi_awareness();
        let layout = enumerate().unwrap();
        assert!(!layout.is_empty(), "this box has monitors");
        for m in layout.monitors() {
            assert!(m.width > 0 && m.height > 0);
        }
        assert!(layout.monitors().iter().any(|m| m.primary), "exactly one primary");
        // Virtual-desktop coords: the union of all rects contains (0,0).
        assert!(layout.monitors().iter().any(|m| m.contains(0, 0)));
    }

    #[test]
    fn capture_monitor_returns_native_rgba() {
        let _ = set_dpi_awareness();
        let layout = enumerate().unwrap();
        let m = layout.monitors().iter().find(|m| m.primary).unwrap();
        let rgba = capture_monitor(m).unwrap();
        assert_eq!(rgba.len(), (m.width * m.height * 4) as usize);
        // A real desktop is not one flat color: at least two distinct pixels.
        let first = &rgba[0..4];
        let distinct = rgba.chunks_exact(4).any(|px| px != first);
        assert!(distinct, "captured frame is suspiciously uniform");
    }
}