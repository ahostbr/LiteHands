//! lh-agent — the app's brain stem (T1466 WS5, sub-ws5-shell.md).
//!
//! - [`agent`]: the T5.1 loop — transcript + perception parts → WS0
//!   `Backend::stream_chat` with the WS3 tool set → tool execution (Confirm
//!   mode waits) → results fed back → until the model ends the task or
//!   halt. One task at a time (D10); `task_start`/`task_end` logged.
//! - [`toolset`]: the model-facing tool specs + dispatch glue to lh-act.
//! - [`backend`]: T5.2 backend choice (basalt / openai_compatible /
//!   anthropic / claude_cli / cloud_openai) with the vision/video caps gate.
//! - [`control`]: T5.4 local control API (127.0.0.1:7480, token, /task,
//!   /halt, /state, SSE /events).
//! - [`memory`]: T5.6 LiteTUI-compatible agent-home memory (schema 1).

pub mod agent;
pub mod backend;
pub mod controls;
pub mod lane;
pub mod control;
pub mod memory;
pub mod motion;
pub mod toolset;
pub mod verify;