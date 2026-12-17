//! Idle mode (T2.2): one PNG per monitor on CHANGE, at most every 2 s,
//! downscaled to long side 1280; only the latest snapshot is kept and sent
//! with the user's turn.
//!
//! The decision logic is pure (synthetic images + injected clock); pixels and
//! the PNG encode come from the [`image`] crate.

use std::{collections::HashMap, io::Cursor};

use crate::monitors::Monitor;

/// Minimum gap between emitted frames for one monitor.
pub const MIN_INTERVAL_MS: i64 = 2_000;
/// Long side of the downscaled snapshot.
pub const LONG_SIDE: u32 = 1_280;

/// One emitted snapshot: dimensions in IMAGE pixels plus the PNG bytes.
#[derive(Clone, Debug)]
pub struct IdleFrame {
    pub monitor: u32,
    pub w: u32,
    pub h: u32,
    pub png: Vec<u8>,
}

impl IdleFrame {
    pub fn bytes(&self) -> usize {
        self.png.len()
    }
}

/// Tracks per-monitor state across observations.
#[derive(Default)]
pub struct IdleTracker {
    last_hash: HashMap<u32, u64>,
    last_emit_ms: HashMap<u32, i64>,
    latest: HashMap<u32, IdleFrame>,
}

impl IdleTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe one raw RGBA capture of `monitor`. Returns `Some(frame)` only
    /// when the content changed since the last EMITTED frame and at least
    /// [`MIN_INTERVAL_MS`] passed since that emit; `now_ms` is injected so
    /// tests control the clock.
    pub fn observe(&mut self, monitor: &Monitor, rgba: &[u8], now_ms: i64) -> Result<Option<IdleFrame>, String> {
        if rgba.len() != (monitor.width * monitor.height * 4) as usize {
            return Err(format!(
                "capture size {} != monitor {}x{} x4",
                rgba.len(),
                monitor.width,
                monitor.height
            ));
        }
        let hash = fnv1a(rgba);
        if self.last_hash.get(&monitor.id) == Some(&hash) {
            return Ok(None); // unchanged content
        }
        if let Some(last) = self.last_emit_ms.get(&monitor.id) {
            if now_ms - last < MIN_INTERVAL_MS {
                return Ok(None); // changed, but too soon to re-shoot
            }
        }
        let frame = downscale_png(monitor, rgba)?;
        self.last_hash.insert(monitor.id, hash);
        self.last_emit_ms.insert(monitor.id, now_ms);
        self.latest.insert(monitor.id, frame.clone());
        Ok(Some(frame))
    }

    /// The latest snapshot kept for a monitor (sent with the user's turn).
    pub fn latest(&self, monitor: u32) -> Option<&IdleFrame> {
        self.latest.get(&monitor)
    }
}

/// JPEG quality for what the model is sent: small text stays readable.
pub const JPEG_QUALITY: u8 = 85;

/// Downscale to long side [`LONG_SIDE`] and encode JPEG: `(w, h, bytes)`.
/// The agent's screenshots use this; JPEG is a fraction of PNG's size and
/// faster to encode (Sentinel 3f500b60, 2026-12-16).
pub fn downscale_jpeg(monitor: &Monitor, rgba: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let small = downscale(monitor, rgba)?;
    let (w, h) = small.dimensions();
    let rgb = image::DynamicImage::ImageRgba8(small).to_rgb8();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
        .encode_image(&rgb)
        .map_err(|e| format!("jpeg encode: {e}"))?;
    Ok((w, h, out))
}

/// Downscale to long side [`LONG_SIDE`] (never upscale) and encode PNG.
pub fn downscale_png(monitor: &Monitor, rgba: &[u8]) -> Result<IdleFrame, String> {
    let small = downscale(monitor, rgba)?;
    let (w, h) = small.dimensions();
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(small)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| format!("png encode: {e}"))?;
    Ok(IdleFrame { monitor: monitor.id, w, h, png })
}

/// The size the model sees a `w`x`h` monitor at: long side [`LONG_SIDE`],
/// never upscaled. Screenshots and the active stream share it, so a point
/// means the same pixel in both.
pub fn model_size(w: u32, h: u32) -> (u32, u32) {
    let long = w.max(h);
    if long > LONG_SIDE {
        let ratio = LONG_SIDE as f64 / long as f64;
        (((w as f64 * ratio).round() as u32).max(1), ((h as f64 * ratio).round() as u32).max(1))
    } else {
        (w, h)
    }
}

fn downscale(monitor: &Monitor, rgba: &[u8]) -> Result<image::RgbaImage, String> {
    use image::imageops::{FilterType, resize};
    let img = image::RgbaImage::from_raw(monitor.width, monitor.height, rgba.to_vec())
        .ok_or_else(|| format!("image dims overflow monitor {}x{}", monitor.width, monitor.height))?;
    let (w, h) = model_size(img.width(), img.height());
    if (w, h) == (img.width(), img.height()) {
        return Ok(img);
    }
    Ok(resize(&img, w, h, FilterType::Triangle))
}

/// FNV-1a 64: change detection does not need cryptographic strength, and a
/// dependency-free hash keeps the pure core dependency-free.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitors::Monitor;

    fn mon() -> Monitor {
        // Small monitor: logic tests allocate tiny synthetic buffers.
        Monitor { id: 1, left: 0, top: 0, width: 64, height: 32, primary: true, scale: 1.0 }
    }

    fn mon_wide() -> Monitor {
        // Long side above 1280 so the downscale path fires.
        Monitor { id: 2, left: 0, top: 0, width: 1600, height: 900, primary: false, scale: 1.0 }
    }

    fn synthetic(w: u32, h: u32, fill: u8) -> Vec<u8> {
        vec![fill; (w * h * 4) as usize]
    }

    #[test]
    fn unchanged_content_never_emits() {
        let mut t = IdleTracker::new();
        let m = mon();
        let rgba = synthetic(64, 32, 7);
        let first = t.observe(&m, &rgba, 0).unwrap().expect("first observe emits");
        assert!(t.observe(&m, &rgba, 1_000).unwrap().is_none(), "same bytes, same hash");
        assert!(t.observe(&m, &rgba, 10_000).unwrap().is_none(), "hash still matches");
        assert_eq!(first.monitor, 1);
    }

    #[test]
    fn changed_content_is_rate_limited_to_two_seconds() {
        let mut t = IdleTracker::new();
        let m = mon();
        t.observe(&m, &synthetic(64, 32, 1), 0).unwrap();
        // Content changed immediately: too soon.
        assert!(t.observe(&m, &synthetic(64, 32, 2), 500).unwrap().is_none());
        // Still too soon at 1999 ms.
        assert!(t.observe(&m, &synthetic(64, 32, 2), 1_999).unwrap().is_none());
        // At exactly 2000 ms after the emit: emits.
        let frame = t.observe(&m, &synthetic(64, 32, 2), 2_000).unwrap().expect("emits at the boundary");
        assert_eq!(frame.bytes(), frame.png.len());
    }

    #[test]
    fn downscale_to_long_side_1280_and_png_magic() {
        let mut t = IdleTracker::new();
        let m = mon_wide(); // 1600x900 -> long side 1280
        let frame = t.observe(&m, &synthetic(1600, 900, 3), 0).unwrap().unwrap();
        assert_eq!(frame.w, 1280);
        assert_eq!(frame.h, 720);
        assert_eq!(&frame.png[0..8], b"\x89PNG\r\n\x1a\n");
        // Small monitors are never upscaled.
        let small = Monitor { id: 3, left: 0, top: 0, width: 640, height: 360, primary: false, scale: 1.0 };
        let f2 = t.observe(&small, &synthetic(640, 360, 4), 0).unwrap().unwrap();
        assert_eq!((f2.w, f2.h), (640, 360));
    }

    #[test]
    fn jpeg_is_downscaled_and_is_a_jpeg() {
        let m = mon_wide(); // 1600x900 -> 1280x720
        let (w, h, jpeg) = downscale_jpeg(&m, &synthetic(1600, 900, 3)).unwrap();
        assert_eq!((w, h), (1280, 720));
        assert_eq!(&jpeg[0..2], &[0xFF, 0xD8], "JPEG SOI marker");
        let png = downscale_png(&m, &synthetic(1600, 900, 3)).unwrap();
        assert_eq!((png.w, png.h), (w, h), "both paths downscale alike");
        assert!(downscale_jpeg(&m, &[0u8; 16]).is_err(), "a short buffer is refused");
    }

    #[test]
    fn latest_snapshot_is_kept_per_monitor() {
        let mut t = IdleTracker::new();
        let m = mon();
        t.observe(&m, &synthetic(64, 32, 9), 0).unwrap();
        assert!(t.latest(1).is_some());
        assert!(t.latest(99).is_none());
    }

    #[test]
    fn wrong_capture_size_is_an_error() {
        let mut t = IdleTracker::new();
        let m = mon();
        assert!(t.observe(&m, &synthetic(10, 10, 0), 0).is_err());
    }
}