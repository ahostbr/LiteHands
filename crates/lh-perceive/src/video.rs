//! Active mode (T2.3): rolling H.264 MP4 segments per involved monitor, and
//! the Basalt request parts that carry them.
//!
//! Contract (Basalt `docs/running.md` §Video, confirmed in the server source
//! `serve/frontend.py`): OpenAI chat part `{"type":"video_url","video_url":
//! {"url": ...}}`; sampling keys `fps` (0,60] and `max_frames` 4..=768 may
//! sit ON THE PART or inside `video_url` — the server accepts both holders.
//! Sources from a loopback peer: `data:` URL, http(s) URL, or a local file
//! path. When `Caps.video` is false, fall back to the last 3 PNG frames as
//! `image_url` parts.
//!
//! Encoding runs through an ffmpeg child process (rawvideo in, H.264 MP4
//! out — the pattern LiteRec proves on this family of machines). The ffmpeg
//! is the LGPL build bundled beside Basalt (D14), which has no libx264 (GPL):
//! it encodes with libopenh264, measured fastest of its H.264 encoders on
//! this box (30 frames 1280x536, process start included, 2026-12-17:
//! libopenh264 101 ms, h264_mf 147 ms, h264_nvenc 316 ms).

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use base64::Engine;
use serde_json::{Value, json};

/// Capture-side frame rate bounds (sub-plan: 2-4 fps).
pub const CAPTURE_FPS_MIN: u32 = 2;
pub const CAPTURE_FPS_MAX: u32 = 4;
/// Rolling window ceiling (sub-plan: <= 10 s).
pub const WINDOW_S_MAX: u32 = 10;
/// Basalt part limits (running.md §Video).
pub const PART_FPS_MAX: f64 = 60.0;
pub const PART_FRAMES_MIN: i64 = 4;
pub const PART_FRAMES_MAX: i64 = 768;
/// Per-turn ceiling (sub-plan: max_frames <= 40).
pub const TURN_MAX_FRAMES: i64 = 40;
/// PNG fallback frame count (sub-plan: last 3).
pub const FALLBACK_FRAMES: usize = 3;

/// One captured frame in RGBA, monitor-native size.
#[derive(Clone, Debug)]
pub struct RawFrame {
    pub w: u32,
    pub h: u32,
    /// Shared: a still monitor repeats one frame through a whole clip.
    pub rgba: std::sync::Arc<Vec<u8>>,
}

/// A rolling segment: capture rate and window length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentSpec {
    pub fps: u32,
    pub window_s: u32,
}

impl SegmentSpec {
    pub fn new(fps: u32, window_s: u32) -> Result<Self, String> {
        if !(CAPTURE_FPS_MIN..=CAPTURE_FPS_MAX).contains(&fps) {
            return Err(format!("capture fps must be {CAPTURE_FPS_MIN}..={CAPTURE_FPS_MAX}, got {fps}"));
        }
        if window_s == 0 || window_s > WINDOW_S_MAX {
            return Err(format!("window must be 1..={WINDOW_S_MAX}s, got {window_s}"));
        }
        Ok(Self { fps, window_s })
    }

    /// Default: 3 fps over a 10 s window.
    pub fn default_spec() -> Self {
        Self { fps: 3, window_s: 10 }
    }

    pub fn frames_in_window(&self) -> i64 {
        (self.fps as i64) * (self.window_s as i64)
    }
}

/// Encodes a rolling window of frames into an H.264 MP4 at `out`.
pub trait SegmentEncoder {
    fn encode(&self, frames: &[RawFrame], spec: &SegmentSpec, out: &Path) -> Result<(), String>;
}

/// Test double: writes deterministic bytes so part-building and fallback
/// logic are exercised without an encoder on the box.
pub struct FixtureEncoder;

impl SegmentEncoder for FixtureEncoder {
    fn encode(&self, frames: &[RawFrame], spec: &SegmentSpec, out: &Path) -> Result<(), String> {
        if frames.is_empty() {
            return Err("no frames to encode".to_string());
        }
        let mut bytes = b"LHFIXMP4".to_vec();
        bytes.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(spec.fps as u32).to_le_bytes());
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(out, bytes).map_err(|e| e.to_string())
    }
}

/// The H.264 encoder the bundled LGPL ffmpeg has (see the module notes).
pub const H264_ENCODER: &str = "libopenh264";
/// Clip bitrate: screen text stays legible at 1280 wide.
pub const H264_BITRATE: &str = "2M";

/// Real encoder: ffmpeg child process, rawvideo RGBA in on stdin, H.264
/// MP4 out. The binary comes from [`crate::ffmpeg::find_encoder`].
pub struct FfmpegEncoder {
    pub binary: PathBuf,
}

impl SegmentEncoder for FfmpegEncoder {
    fn encode(&self, frames: &[RawFrame], spec: &SegmentSpec, out: &Path) -> Result<(), String> {
        let Some(first) = frames.first() else {
            return Err("no frames to encode".to_string());
        };
        let size = format!("{}x{}", first.w, first.h);
        if !frames.iter().all(|f| f.w == first.w && f.h == first.h) {
            return Err("mixed frame sizes in one segment".to_string());
        }
        let mut cmd = Command::new(&self.binary);
        cmd.args([
                "-y",
                "-hide_banner",
                "-loglevel", "error",
                "-f", "rawvideo",
                "-pix_fmt", "rgba",
                "-s", &size,
                "-r", &spec.fps.to_string(),
                "-i", "pipe:0",
                // yuv420p needs even sides (1080 * 1280/1920 is fine; odd
                // monitor sizes are padded by a pixel).
                "-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2",
                "-c:v", H264_ENCODER,
                "-b:v", H264_BITRATE,
                "-pix_fmt", "yuv420p",
                "-movflags", "+faststart",
            ])
            .arg(out)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            // No console window flashes up from a GUI app.
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn().map_err(|e| format!("spawn ffmpeg: {e}"))?;
        {
            let stdin = child.stdin.as_mut().ok_or("ffmpeg stdin missing")?;
            for frame in frames {
                stdin.write_all(&frame.rgba).map_err(|e| format!("write frame: {e}"))?;
            }
        }
        let output = child.wait_with_output().map_err(|e| format!("wait ffmpeg: {e}"))?;
        if !output.status.success() {
            let tail = String::from_utf8_lossy(&output.stderr);
            let tail = tail.lines().rev().take(3).collect::<Vec<_>>();
            return Err(format!("ffmpeg failed: {}", tail.into_iter().rev().collect::<Vec<_>>().join(" | ")));
        }
        Ok(())
    }
}

/// One `video_url` part. `fps`/`max_frames` sit at PART level (the server
/// accepts that holder; `serve/frontend.py` reads both).
pub fn video_part(url: &str, fps: f64, max_frames: i64) -> Result<Value, String> {
    if !(fps > 0.0 && fps <= PART_FPS_MAX) {
        return Err(format!("video fps must be in (0, {PART_FPS_MAX}], got {fps}"));
    }
    if !(PART_FRAMES_MIN..=PART_FRAMES_MAX).contains(&max_frames) {
        return Err(format!("video max_frames must be {PART_FRAMES_MIN}..={PART_FRAMES_MAX}, got {max_frames}"));
    }
    Ok(json!({
        "type": "video_url",
        "video_url": { "url": url },
        "fps": fps,
        "max_frames": max_frames,
    }))
}

/// The part for one model turn: the latest segment, sampled at the capture
/// rate, capped at [`TURN_MAX_FRAMES`]. From a loopback peer the URL may be a
/// local file path (running.md: "any file the server's user can read").
pub fn turn_video_part(segment: &Path, spec: &SegmentSpec) -> Result<Value, String> {
    let url = segment.to_string_lossy();
    let max_frames = spec.frames_in_window().min(TURN_MAX_FRAMES);
    video_part(&url, spec.fps as f64, max_frames)
}

/// The `Caps.video == false` fallback: the last [`FALLBACK_FRAMES`] PNGs as
/// `image_url` data: parts.
pub fn image_parts(pngs: &[Vec<u8>]) -> Result<Vec<Value>, String> {
    if pngs.is_empty() {
        return Err("fallback needs at least one PNG frame".to_string());
    }
    let take = &pngs[pngs.len().saturating_sub(FALLBACK_FRAMES)..];
    take.iter()
        .map(|png| {
            let b64 = base64::engine::general_purpose::STANDARD.encode(png);
            Ok(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:image/png;base64,{b64}") },
            }))
        })
        .collect()
}

/// Choose what one model turn carries: the video part when the backend caps
/// video AND a segment exists, else the PNG fallback.
pub fn select_parts(
    caps_video: bool,
    segment: Option<&Path>,
    spec: &SegmentSpec,
    pngs: &[Vec<u8>],
) -> Result<Vec<Value>, String> {
    match (caps_video, segment) {
        (true, Some(seg)) => Ok(vec![turn_video_part(seg, spec)?]),
        _ => image_parts(pngs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(n: usize) -> Vec<RawFrame> {
        (0..n)
            .map(|i| RawFrame { w: 8, h: 4, rgba: std::sync::Arc::new(vec![i as u8; 8 * 4 * 4]) })
            .collect()
    }

    #[test]
    fn spec_bounds() {
        assert!(SegmentSpec::new(1, 10).is_err());
        assert!(SegmentSpec::new(5, 10).is_err());
        assert!(SegmentSpec::new(3, 11).is_err());
        assert!(SegmentSpec::new(3, 0).is_err());
        let spec = SegmentSpec::new(3, 10).unwrap();
        assert_eq!(spec.frames_in_window(), 30);
        assert_eq!(SegmentSpec::default_spec().fps, 3);
    }

    #[test]
    fn part_limits_match_basalt() {
        assert!(video_part("x.mp4", 60.0, 768).is_ok());
        assert!(video_part("x.mp4", 60.1, 10).is_err());
        assert!(video_part("x.mp4", 0.0, 10).is_err());
        assert!(video_part("x.mp4", -1.0, 10).is_err());
        assert!(video_part("x.mp4", 3.0, 3).is_err());
        assert!(video_part("x.mp4", 3.0, 769).is_err());
        let v = video_part("seg.mp4", 3.0, 40).unwrap();
        assert_eq!(v["type"], "video_url");
        assert_eq!(v["video_url"]["url"], "seg.mp4");
        assert_eq!(v["fps"], 3.0);
        assert_eq!(v["max_frames"], 40);
    }

    #[test]
    fn turn_part_caps_at_40_frames() {
        let spec = SegmentSpec::new(4, 10).unwrap(); // 40 frames
        let v = turn_video_part(Path::new("a.mp4"), &spec).unwrap();
        assert_eq!(v["max_frames"], 40);
        let small = SegmentSpec::new(2, 5).unwrap(); // 10 frames
        let v2 = turn_video_part(Path::new("a.mp4"), &small).unwrap();
        assert_eq!(v2["max_frames"], 10);
    }

    #[test]
    fn fixture_encoder_writes_and_rejects_empty() {
        let dir = std::env::temp_dir().join("lh-perceive-video-fixture");
        let _ = fs::remove_dir_all(&dir);
        let out = dir.join("seg.mp4");
        FixtureEncoder.encode(&frames(4), &SegmentSpec::default_spec(), &out).unwrap();
        assert!(fs::read(&out).unwrap().starts_with(b"LHFIXMP4"));
        assert!(FixtureEncoder.encode(&[], &SegmentSpec::default_spec(), &out).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_takes_the_last_three_pngs() {
        let pngs: Vec<Vec<u8>> = (0..5).map(|i| vec![i; 4]).collect();
        let parts = image_parts(&pngs).unwrap();
        assert_eq!(parts.len(), 3);
        let url = parts[0]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/png;base64,"), "{url}");
        // Last three, in order: bytes 2,3,4 -> base64 of [2;4],[3;4],[4;4].
        let expected = base64::engine::general_purpose::STANDARD.encode([2u8; 4]);
        assert!(url.contains(&expected), "{url}");
        assert!(image_parts(&[]).is_err());
    }

    #[test]
    fn select_parts_prefers_video_only_with_caps_and_segment() {
        let spec = SegmentSpec::default_spec();
        let pngs = vec![vec![1u8; 4], vec![2u8; 4]];
        let v = select_parts(true, Some(Path::new("seg.mp4")), &spec, &pngs).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["type"], "video_url");
        // Caps off -> fallback even with a segment.
        let f = select_parts(false, Some(Path::new("seg.mp4")), &spec, &pngs).unwrap();
        assert_eq!(f.len(), 2);
        assert_eq!(f[0]["type"], "image_url");
        // Caps on but no segment yet -> fallback.
        let f2 = select_parts(true, None, &spec, &pngs).unwrap();
        assert_eq!(f2[0]["type"], "image_url");
    }
}