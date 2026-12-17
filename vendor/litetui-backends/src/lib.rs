//! # litetui-backends
//!
//! Model backends for the LiteTUI Rust port (T1466 WS0,
//! `docs/plans/T1466-litehands/sub-ws0-backends.md`). The crate ports the
//! chat surface of the Python backends in `src/litetui/` (read-only
//! reference): the generic OpenAI-compatible server first, then Basalt
//! first-class, the Anthropic Messages API, and the Claude Code CLI.
//!
//! Rules this crate lives by:
//! - Never starts, stops or loads a model engine; that is the app's job.
//! - Never logs an API key or renders an upstream error body verbatim.
//! - No machine paths: settings carry URLs and log locations.
//! - A truncated stream is `Event::Error`, never a silent `TurnEnd`.

pub mod anthropic;
pub mod backend;
pub mod basalt;
pub mod claude_cli;
pub mod error;
pub mod event;
pub mod http;
pub mod logline;
pub mod openai;
pub mod request;

pub use backend::{Backend, BackendStream, CancelRegistry, TurnCancellation};
pub use error::BackendError;
pub use event::{Caps, Event, StopReason, ToolCallDelta, TurnId, Usage};
pub use request::{ChatRequest, ContentPart, ImageUrl, Message, Role, ToolCall, ToolSpec, VideoUrl};