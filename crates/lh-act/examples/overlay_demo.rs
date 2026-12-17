//! Shows the real overlay for about a second and saves a capture of it
//! (Sentinel a2049c8c: "Show Ryan the gold overlay with the badges ... a
//! capture of the real overlay"). Opens a click-through, never-activating
//! window and sends no input.
//!
//!     set LITEHANDS_ONLY_AREA=l,t,r,b   (keep it to one monitor)
//!     cargo run -p lh-act --example overlay_demo -- <out.png> [theme-dir] [#rrggbb] [opacity 0-1]
//!
//! The capture is taken with CAPTUREBLT so the layered overlay is in it.

#[cfg(windows)]
fn main() {
    use lh_act::actions::{Badge, PendingAction};
    use lh_act::overlay::{Art, Flash, Overlay, OverlayTheme, Scene};
    use std::time::{Duration, Instant};

    let args: Vec<String> = std::env::args().collect();
    let out = args.get(1).expect("usage: overlay_demo <out.png> [theme-dir] [#rrggbb] [opacity]");
    let _ = lh_perceive::capture::set_dpi_awareness();
    let mut overlay = Overlay::create().expect("overlay window");
    if let Some(dir) = args.get(2).filter(|d| !d.is_empty()) {
        let dir = std::path::PathBuf::from(dir);
        let custom = move |k: &str| std::fs::read(dir.join(format!("{k}.png"))).ok();
        let (art, errors) = Art::load_with(&custom).expect("art");
        assert!(errors.is_empty(), "{errors:?}");
        let border = args.get(3).and_then(|c| lh_act::overlay::parse_hex(c)).unwrap_or(lh_act::overlay::ACCENT);
        let opacity = args.get(4).and_then(|o| o.parse::<f32>().ok()).map_or(255, |o| (o * 255.0) as u8);
        overlay.set_theme(OverlayTheme { border, opacity, art });
    }
    let m = *overlay.monitors.iter().find(|m| m.primary).unwrap_or(&overlay.monitors[0]);
    let at = |fx: f32, fy: f32| (m.left + (m.width as f32 * fx) as i32, m.top + (m.height as f32 * fy) as i32);
    let now = Instant::now();
    let until = now + Duration::from_secs(5);
    let pointer = at(0.30, 0.40);
    let scene = Scene {
        driving: true,
        pointer: Some(pointer),
        flashes: vec![
            Flash { badge: Badge::Click, at: pointer, until },
            Flash { badge: Badge::Scroll, at: at(0.55, 0.35), until },
            Flash { badge: Badge::Drag, at: at(0.70, 0.60), until },
            Flash { badge: Badge::Select, at: at(0.20, 0.70), until },
        ],
        typing: Some((now, until)),
        pending: Some(PendingAction {
            id: 1,
            kind: "click".into(),
            summary: "Left click at \"Send report\" (needs your yes: the button says send)".into(),
            at: Some(at(0.45, 0.75)),
        }),
        ..Default::default()
    };
    overlay.render(&scene).expect("render");
    std::thread::sleep(Duration::from_millis(700));
    let png = grab(&m);
    overlay.render(&Scene::default()).expect("hide");
    drop(overlay);
    std::fs::write(out, png).expect("write capture");
    println!("{out}");
}

/// One monitor, layered windows included (CAPTUREBLT), as PNG.
#[cfg(windows)]
fn grab(m: &lh_perceive::monitors::Monitor) -> Vec<u8> {
    use windows_sys::Win32::Graphics::Gdi::*;
    let (w, h) = (m.width as i32, m.height as i32);
    let mut bits = vec![0u8; (w * h * 4) as usize];
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp);
        BitBlt(mem, 0, 0, w, h, screen, m.left, m.top, SRCCOPY | CAPTUREBLT);
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        GetDIBits(mem, bmp, 0, h as u32, bits.as_mut_ptr().cast(), &mut bmi, DIB_RGB_COLORS);
        SelectObject(mem, old);
        DeleteObject(bmp);
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
    }
    for px in bits.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    let mut out = Vec::new();
    image::RgbaImage::from_raw(w as u32, h as u32, bits)
        .expect("frame")
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("png");
    out
}

#[cfg(not(windows))]
fn main() {}
