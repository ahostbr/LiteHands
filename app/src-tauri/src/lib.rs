//! LiteHands app shell (T1466 WS5, T5.3/T5.5).
//!
//! `runtime` is the Tauri-free command layer (modes, frames, task
//! submission, voice wiring) — testable headless per Sentinel's rule.
//! `main.rs` is the thin Tauri shell: window, tray, `--hosted`/`--headless`
//! startup, and the control API wiring.

pub mod litetui;
pub mod probe;
pub mod runtime;
pub mod secrets;
pub mod setup;
pub mod theme;
pub mod window;