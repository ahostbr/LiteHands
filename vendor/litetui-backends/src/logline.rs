//! T0.7: the turn log line (Ryan's 11-07 rule — logging first).
//!
//! Every request and every turn_end goes out as one structured `tracing`
//! event carrying the exact fields WS1's schema reads:
//! `backend`, `model`, `t_start`, `t_first_token`, `t_end`, `tokens`.
//! The app side wires a JSON subscriber; this crate also builds the same
//! fields as one serialized JSON object so a consumer can read either form.
//!
//! Secrets never enter a log line: only backend, model, timings, token
//! counts and the stop reason are recorded.

use crate::event::{StopReason, Usage};
use serde_json::json;

/// Target for every turn-log event; WS1 filters on it.
pub const TURN_LOG_TARGET: &str = "litetui_backends::turn";

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Records one turn's timings and emits the request line at start and the
/// turn_end line at finish.
#[derive(Debug)]
pub struct TurnLog {
    backend: &'static str,
    model: String,
    t_start: u64,
    t_first_token: Option<u64>,
    usage: Option<Usage>,
    first_token_seen: bool,
    done: bool,
}

impl TurnLog {
    /// Begin a turn: stamps `t_start` and emits the request line.
    pub fn start(backend: &'static str, model: &str) -> Self {
        let t_start = now_ms();
        tracing::info!(
            target: TURN_LOG_TARGET,
            kind = "request",
            backend,
            model,
            t_start,
        );
        Self {
            backend,
            model: model.to_string(),
            t_start,
            t_first_token: None,
            usage: None,
            first_token_seen: false,
            done: false,
        }
    }

    /// Note the first text/reasoning/tool-call delta (idempotent).
    pub fn note_first_token(&mut self) {
        if !self.first_token_seen {
            self.first_token_seen = true;
            self.t_first_token = Some(now_ms());
        }
    }

    /// Keep the terminal chunk's token accounting.
    pub fn set_usage(&mut self, usage: Usage) {
        self.usage = Some(usage);
    }

    /// Emit the turn_end line. `t_first_token` stays null when the turn
    /// produced no delta (an Error-only turn logs it as such). A stream may
    /// reach its failure path after a delta loop already finished the log;
    /// the exactly-once guard keeps that from emitting a second line.
    pub fn finish(&mut self, stop_reason: &StopReason, detail: Option<&str>) {
        if self.done {
            return;
        }
        self.done = true;
        let t_end = now_ms();
        let line = self.json_line(t_end, stop_reason, detail);
        tracing::info!(
            target: TURN_LOG_TARGET,
            kind = "turn_end",
            backend = line["backend"].as_str().unwrap_or(""),
            model = line["model"].as_str().unwrap_or(""),
            t_start = line["t_start"].as_u64().unwrap_or(0),
            t_first_token = self.t_first_token,
            t_end,
            tokens_prompt = line["tokens"]["prompt"].as_u64().unwrap_or(0),
            tokens_completion = line["tokens"]["completion"].as_u64().unwrap_or(0),
            tokens_total = line["tokens"]["total"].as_u64().unwrap_or(0),
            stop_reason = line["stop_reason"].as_str().unwrap_or(""),
            detail = detail.unwrap_or(""),
            line = %line,
        );
    }

    /// The turn_end fields as one JSON object (the "JSON line" form).
    pub fn json_line(&self, t_end: u64, stop_reason: &StopReason, detail: Option<&str>) -> serde_json::Value {
        let usage = self.usage.unwrap_or_default();
        json!({
            "kind": "turn_end",
            "backend": self.backend,
            "model": self.model,
            "t_start": self.t_start,
            "t_first_token": self.t_first_token,
            "t_end": t_end,
            "tokens": {
                "prompt": usage.prompt_tokens,
                "completion": usage.completion_tokens,
                "total": usage.total_tokens,
            },
            "stop_reason": stop_reason_name(stop_reason),
            "detail": detail.unwrap_or(""),
        })
    }
}

/// Wire spelling of a stop reason for the log line.
pub fn stop_reason_name(reason: &StopReason) -> String {
    match reason {
        StopReason::EndTurn => "end_turn".into(),
        StopReason::ToolUse => "tool_use".into(),
        StopReason::MaxTokens => "max_tokens".into(),
        StopReason::StopSequence => "stop_sequence".into(),
        StopReason::Refusal => "refusal".into(),
        StopReason::ContentFilter => "content_filter".into(),
        StopReason::ContextWindowExceeded => "context_window_exceeded".into(),
        StopReason::Other(s) => s.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_line_carries_the_ws1_fields() {
        let mut log = TurnLog::start("openai", "test-model");
        log.note_first_token();
        log.note_first_token(); // idempotent
        log.set_usage(Usage { prompt_tokens: 10, completion_tokens: 4, total_tokens: 14 });
        let line = log.json_line(999_999, &StopReason::EndTurn, None);
        assert_eq!(line["kind"], "turn_end");
        assert_eq!(line["backend"], "openai");
        assert_eq!(line["model"], "test-model");
        assert!(line["t_start"].as_u64().is_some());
        assert!(line["t_first_token"].as_u64().is_some());
        assert_eq!(line["t_end"], 999_999);
        assert_eq!(line["tokens"]["total"], 14);
        assert_eq!(line["stop_reason"], "end_turn");
    }

    #[test]
    fn error_turn_logs_null_first_token() {
        let log = TurnLog::start("basalt", "m");
        let line = log.json_line(123, &StopReason::Other("cancelled".into()), Some("cancelled"));
        assert!(line["t_first_token"].is_null());
        assert_eq!(line["detail"], "cancelled");
    }
}