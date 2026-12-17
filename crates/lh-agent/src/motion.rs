//! The active stream as the agent loop sees it (D5, Ryan: video while a
//! task runs, screenshots only while idle; Sentinel bf7f3250: "Each model
//! turn gets the video_url segment of the monitors involved since the last
//! turn, plus the latest frame for exact pointing").
//!
//! The app implements [`Motion`] with `lh_perceive::stream::Recorder` (DXGI
//! duplication per monitor) and the bundled ffmpeg; tests pass fakes.

use std::time::Instant;

use lh_act::lh_perceive::monitors::Monitor;
use lh_act::lh_perceive::stream::Clip;
use litetui_backends::request::{ContentPart, VideoUrl};

use crate::agent::Shot;

/// What a streaming task's turns carry of each monitor that changed. Ryan,
/// 2026-12-17: "allow the user to pick which one he wants in the end, a
/// toggle for either or". Both come from the same stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vision {
    /// Per turn and monitor: the clip when the screen really moved since
    /// the model's last look (`lh_perceive::change::real_motion`), else the
    /// latest picture alone (Ryan 2026-12-17 via Sentinel becb7072, "ya add
    /// auto": the A/B found video faster on change and pictures on a still read).
    Auto,
    /// The clip since the model's last look, then the latest picture.
    Video,
    /// The latest picture only.
    Screenshots,
}

impl Vision {
    pub fn parse(s: &str) -> Result<Vision, String> {
        match s {
            "auto" => Ok(Vision::Auto),
            "video" => Ok(Vision::Video),
            "screenshots" => Ok(Vision::Screenshots),
            other => Err(format!("vision must be auto|video|screenshots, got {other}")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Vision::Auto => "auto",
            Vision::Video => "video",
            Vision::Screenshots => "screenshots",
        }
    }
}

/// The vision setting as the loop reads it at each task's start: shared
/// with the app's settings, so a toggle needs no new loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisionSettings {
    pub mode: Vision,
    /// The most frames the server samples from one clip (Basalt 4..=768).
    pub max_frames: u32,
}

pub trait Motion: Send + Sync {
    /// Start streaming every monitor for this task. `Err(why)` when there is
    /// no stream at all: the task then works from screenshots.
    fn begin(&self, task_id: &str) -> Result<(), String>;
    /// Whether clips can be made (an encoder is there). Asked once a task.
    fn clips_ready(&self) -> Result<(), String>;
    /// Every monitor's latest picture, from the stream.
    fn shots(&self) -> Result<Vec<Shot>, String>;
    /// `monitor`'s clip from `since` to now, written to disk.
    fn clip(&self, task_id: &str, monitor: &Monitor, since: Instant) -> Result<Clip, String>;
    /// Stop the stream and delete the task's clips.
    fn end(&self, task_id: &str);
}

/// The text before a clip, then the clip as a `video_url` part holding the
/// MP4 as a `data:` URL. Not a path: Basalt 0.8.0 as run here treats every
/// client as remote and refuses paths ("a file path needs --image-dir on
/// the server. A data: URL always works", its 400 on 2026-12-17), and the
/// engine's flags are not LiteHands' to change.
pub fn clip_parts(clip: &Clip, max_frames: u32) -> Result<[ContentPart; 2], String> {
    use base64::Engine as _;
    let bytes = std::fs::read(&clip.path).map_err(|e| format!("clip {}: {e}", clip.path.display()))?;
    let url = format!("data:video/mp4;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes));
    let still = clip.distinct <= 1;
    Ok([
        ContentPart::Text {
            text: format!(
                "Video of monitor {} over the last {:.1} s, since your last look ({} frames at {} fps{}). \
                 Its latest picture follows: point in the picture, not in the video.",
                clip.monitor,
                clip.seconds,
                clip.frames,
                clip.fps,
                if still { ", nothing moved" } else { "" },
            ),
        },
        ContentPart::VideoUrl {
            video_url: VideoUrl {
                url,
                fps: Some(clip.fps.min(60) as u8),
                max_frames: Some(clip.frames.min(max_frames as usize).clamp(4, 768) as u16),
            },
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clip_becomes_a_note_and_a_data_url_video_part_within_basalt_limits() {
        let dir = std::env::temp_dir().join("lh-agent-motion-clip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m2-1.mp4");
        std::fs::write(&path, b"LHFIXMP4").unwrap();
        let clip = Clip { monitor: 2, path, fps: 3, frames: 1000, distinct: 7, seconds: 4.0, bytes: 8, encode_ms: 5 };
        let [note, video] = clip_parts(&clip, 768).unwrap();
        let ContentPart::Text { text } = note else { panic!("text first") };
        assert!(text.contains("monitor 2") && text.contains("point in the picture"), "{text}");
        let ContentPart::VideoUrl { video_url } = video else { panic!("video second") };
        assert_eq!(video_url.url, "data:video/mp4;base64,TEhGSVhNUDQ=");
        assert_eq!((video_url.fps, video_url.max_frames), (Some(3), Some(768)));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(clip_parts(&clip, 768).is_err(), "a missing clip file is an error, not an empty video");
    }

    #[test]
    fn max_frames_caps_what_the_server_samples() {
        let dir = std::env::temp_dir().join("lh-agent-motion-cap");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m0.mp4");
        std::fs::write(&path, b"x").unwrap();
        let clip = Clip { monitor: 0, path, fps: 3, frames: 30, distinct: 30, seconds: 10.0, bytes: 1, encode_ms: 1 };
        let frames = |cap| match clip_parts(&clip, cap).unwrap() {
            [_, ContentPart::VideoUrl { video_url }] => video_url.max_frames,
            _ => None,
        };
        assert_eq!((frames(8), frames(16), frames(30), frames(2)), (Some(8), Some(16), Some(30), Some(4)));
        assert_eq!(Vision::parse("screenshots"), Ok(Vision::Screenshots));
        assert_eq!(Vision::parse("auto").map(Vision::as_str), Ok("auto"));
        assert!(Vision::parse("pictures").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
