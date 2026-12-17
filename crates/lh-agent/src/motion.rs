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
pub fn clip_parts(clip: &Clip) -> Result<[ContentPart; 2], String> {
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
                max_frames: Some(clip.frames.clamp(4, 768) as u16),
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
        let [note, video] = clip_parts(&clip).unwrap();
        let ContentPart::Text { text } = note else { panic!("text first") };
        assert!(text.contains("monitor 2") && text.contains("point in the picture"), "{text}");
        let ContentPart::VideoUrl { video_url } = video else { panic!("video second") };
        assert_eq!(video_url.url, "data:video/mp4;base64,TEhGSVhNUDQ=");
        assert_eq!((video_url.fps, video_url.max_frames), (Some(3), Some(768)));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(clip_parts(&clip).is_err(), "a missing clip file is an error, not an empty video");
    }
}
