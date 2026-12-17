//! T0.1: the shared streaming vocabulary (T1466 WS0, sub-ws0-backends.md).
//!
//! Event names mirror the Python backends' chunk shapes in
//! `src/litetui/model_transport.py` (`_chunk`: content / reasoning_content /
//! tool_calls, plus the terminal usage chunk) so both front ends render the
//! same stream.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

/// Identifies one in-flight turn for cancellation (`Backend::cancel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnId(pub u64);

static TURN_COUNTER: AtomicU64 = AtomicU64::new(0);

impl TurnId {
    /// A process-local monotonic id. Apps that need to cancel a turn should
    /// pass their own id in `ChatRequest::turn_id`.
    pub fn next() -> Self {
        Self(TURN_COUNTER.fetch_add(1, Ordering::Relaxed) + 1)
    }
}

/// What a backend can do (T0.1). `video` is Basalt's server-reported video
/// capability (T0.4); the crate never starts or loads an engine to find out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caps {
    pub vision: bool,
    pub video: bool,
    pub tools: bool,
    pub max_context: u32,
}

/// Terminal reasons, mirroring the stop reasons the Python backends recognise
/// (Anthropic's `message_delta` set, OpenAI's `finish_reason`, the Claude CLI
/// result subtypes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    Refusal,
    ContentFilter,
    ContextWindowExceeded,
    Other(String),
}

impl StopReason {
    /// OpenAI `finish_reason` / Anthropic `stop_reason` wire spelling.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "stop" | "end_turn" => Self::EndTurn,
            "tool_calls" | "tool_use" => Self::ToolUse,
            "length" | "max_tokens" => Self::MaxTokens,
            "stop_sequence" => Self::StopSequence,
            "refusal" => Self::Refusal,
            "content_filter" => Self::ContentFilter,
            "model_context_window_exceeded" => Self::ContextWindowExceeded,
            other => Self::Other(other.to_string()),
        }
    }
}

/// Token accounting from the terminal chunk (Python `_usage`: prompt includes
/// Anthropic's cache-read and cache-creation tokens).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

/// One streamed piece of a tool call. `call_id`/`name` arrive once (first
/// delta); `arguments_delta` accumulates across deltas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallDelta {
    pub index: usize,
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub arguments_delta: String,
}

/// The one event type every backend emits (T0.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    TextDelta { text: String },
    ReasoningDelta { text: String },
    ToolCall(ToolCallDelta),
    TurnEnd { stop_reason: StopReason, usage: Option<Usage> },
    /// A stream that failed, was truncated, or was cancelled. Emitting Error
    /// instead of a silent TurnEnd is the WS0 negative-path contract: a
    /// truncated stream must never look like a finished turn.
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_ids_are_unique_and_monotonic() {
        let a = TurnId::next();
        let b = TurnId::next();
        assert_ne!(a, b);
        assert!(b.0 > a.0);
    }

    #[test]
    fn wire_stop_reasons_map_to_known_variants() {
        assert_eq!(StopReason::from_wire("stop"), StopReason::EndTurn);
        assert_eq!(StopReason::from_wire("tool_calls"), StopReason::ToolUse);
        assert_eq!(StopReason::from_wire("length"), StopReason::MaxTokens);
        assert_eq!(
            StopReason::from_wire("model_context_window_exceeded"),
            StopReason::ContextWindowExceeded
        );
        assert_eq!(StopReason::from_wire("weird"), StopReason::Other("weird".into()));
    }
}