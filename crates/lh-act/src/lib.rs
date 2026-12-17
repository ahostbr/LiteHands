//! # lh-act — actions + safety (T1466 WS3)
//!
//! D6: point/draw, click/type, run commands/tools, ONE Auto/Confirm toggle.
//! D7: Shift+Esc panic plus the spoken "stop" (WS4 calls [`safety::Safety::halt`])
//! and an on-screen "driving" indicator while input is allowed.
//!
//! Safety model (Sentinel, 2026-12-15, hard):
//! - no test or example sends real mouse/keyboard input to the user's desktop;
//!   the default test suite uses [`input::RecordingBackend`] (pure recording)
//!   and never touches [`input::SendInputBackend`];
//! - real input goes only into a window the test creates itself, behind
//!   [`input::ForegroundGuard`], which REFUSES when the foreground window is
//!   not the expected one;
//! - no SetForegroundWindow loops, no focus stealing (the overlay window is
//!   WS_EX_NOACTIVATE by construction).
//!
//! Capture caveat (Sentinel ruling): GDI capture can come back black for some
//! fullscreen DirectX / protected windows; v1 ships GDI and revisits WGC if a
//! suite task hits it (recorded in the repo README).

// Re-exported so consumers log to the SAME schema crate.
pub use lh_log;
// Monitor enumeration drives the overlay and the driving indicator.
pub use lh_perceive;

pub mod actions;
pub mod guard;
pub mod hotkey;
pub mod human;
pub mod input;
pub mod kbhook;
#[cfg(windows)]
pub mod overlay;
pub mod ptt_hook;
pub mod risk;
pub mod safety;
#[cfg(windows)]
pub mod tools;