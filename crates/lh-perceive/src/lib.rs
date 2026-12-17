//! # lh-perceive — all-monitor perception (T1466 WS2)
//!
//! D5 (Ryan): screenshots while idle, video stream while working a task,
//! **all monitors** ("multi mon is a must"). This crate owns:
//! - [`monitors`] / [`layout`]: the monitor list in virtual-desktop
//!   coordinates (negative-x left monitors included) and the model-coordinate
//!   mapping both directions (T2.4);
//! - [`idle`]: one PNG per monitor on change, at most every 2 s, downscaled
//!   to long side 1280, latest snapshot kept (T2.2);
//! - [`video`]: rolling H.264 segment specs and the Basalt `video_url`
//!   request parts, with the PNG fallback when `Caps.video` is false (T2.3);
//! - [`ffmpeg`]: the first-run check that reports the Basalt server's video
//!   line (T2.5);
//! - [`capture`]: the Windows capture backend (T2.1) — platform-gated;
//! - [`stream`] / [`dupl`] / [`grid`]: the active stream (DXGI Desktop
//!   Duplication per monitor, the OS dirty rectangles as the change signal).
//!
//! Everything that decides WHAT to send is pure and fixture-tested; only the
//! pixels come from the OS.

// Re-exported so consumers of this crate log to the SAME schema crate
// (WS2-5 emit through lh-log; one version of the schema, one dependency).
pub use lh_log;

pub mod change;
pub mod ffmpeg;
pub mod grid;
pub mod idle;
pub mod layout;
pub mod monitors;
pub mod stream;
pub mod targets;
pub mod video;

#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod dupl;
#[cfg(windows)]
pub mod focus;
#[cfg(windows)]
pub mod uia;