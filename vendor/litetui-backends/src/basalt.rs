//! T0.4: Basalt as a first-class backend.
//!
//! Basalt's server is the Strata `serve/` grown apart: OpenAI `/v1` wire,
//! `/health` saying whether a model is loaded, `/v1/models` with a status.
//! So the chat path IS the OpenAI-compatible backend; what is first-class
//! here is the identity probe (`/health` with `"service": "basalt"`, ported
//! from `basalt_backend._health_state` / `basalt_engine.probe`) and the video
//! capability, which the server announces in its start log as
//! `video  on, FFmpeg N (...)` or `video  off` with the reason
//! (Basalt `docs/running.md` §Video).
//!
//! This crate NEVER starts or loads an engine; that stays the app's job,
//! behind Sentinel/user approval.

use crate::backend::{Backend, BackendStream};
use crate::error::BackendError;
use crate::event::{Caps, TurnId};
use crate::openai::{OpenAiBackend, OpenAiOptions};
use crate::request::ChatRequest;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

/// What `/health` says about the model, ported from
/// `basalt_backend._health_state`: a server still loading its weights is
/// `Loading` — not ready for a turn, but NOT unloaded (calling it unloaded
/// told Ryan to load a model that was loading, 2026-12-14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthState {
    Loaded,
    Loading,
    Unloaded,
}

/// `Ok(None)` means "not Basalt" (no `"service": "basalt"` in `/health`),
/// including an unreachable port — a stranger on the port is never taken
/// for Basalt. `Err` is a malformed reply from something that did answer.
pub async fn probe_health(host: &str) -> Result<Option<HealthState>, BackendError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|e| BackendError::Io(format!("HTTP client setup failed: {e}")))?;
    let url = format!("{}/health", host.trim_end_matches('/'));
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| BackendError::Io(format!("Basalt /health probe failed: {e}")))?;
    let body: Value = response
        .json()
        .await
        .map_err(|e| BackendError::Stream(format!("Basalt /health reply was unreadable: {e}")))?;
    Ok(health_state(&body))
}

/// Pure half of [`probe_health`]: the state a `/health` body reports.
pub fn health_state(body: &Value) -> Option<HealthState> {
    if body.get("service").and_then(Value::as_str) != Some("basalt") {
        return None;
    }
    if body.get("loaded").and_then(Value::as_bool) != Some(false) {
        return Some(HealthState::Loaded);
    }
    Some(if body.get("loading").and_then(Value::as_bool) == Some(true) {
        HealthState::Loading
    } else {
        HealthState::Unloaded
    })
}

/// Parse the server start log for the video announcement. The line is
/// `video  on, FFmpeg N (...)` or `video  off` + reason (two spaces: the
/// server's tagged output). First match wins; `None` when the log says
/// nothing either way (an older build, or the log was not read).
pub fn parse_video_log(log_text: &str) -> Option<bool> {
    for line in log_text.lines() {
        let line = line.trim();
        if line.contains("video  on") {
            return Some(true);
        }
        if line.contains("video  off") {
            return Some(false);
        }
    }
    None
}

/// Read a server start log and extract the video capability.
pub fn video_capability_from_log(path: &Path) -> Result<Option<bool>, BackendError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| BackendError::Io(format!("could not read Basalt server log {}: {e}", path.display())))?;
    Ok(parse_video_log(&text))
}

/// Configuration for [`BasaltBackend`].
#[derive(Debug, Clone, Default)]
pub struct BasaltOptions {
    pub base_url: String,
    pub api_key: Option<String>,
    /// Image input depends on the served pack; the app knows the pack.
    pub vision: bool,
    /// Explicit video capability. When `None` and `server_log` is set, the
    /// log is parsed; otherwise video stays unknown (false).
    pub video: Option<bool>,
    pub tools: bool,
    /// 0 means unknown.
    pub max_context: u32,
    /// A Basalt server start log, if the app has one. Parsed at construction.
    pub server_log: Option<std::path::PathBuf>,
}

/// Basalt first-class: the OpenAI wire plus the identity probe and the
/// server-reported video capability.
pub struct BasaltBackend {
    inner: OpenAiBackend,
    video: bool,
}

impl BasaltBackend {
    pub fn new(options: BasaltOptions) -> Result<Self, BackendError> {
        let video = match options.video {
            Some(video) => video,
            None => match &options.server_log {
                Some(path) => video_capability_from_log(path)?.unwrap_or(false),
                None => false,
            },
        };
        let inner = OpenAiBackend::new(OpenAiOptions {
            base_url: options.base_url,
            api_key: options.api_key,
            caps: Caps { vision: options.vision, video, tools: options.tools, max_context: options.max_context },
            log_backend: Some("basalt"),
        })?;
        Ok(Self { inner, video })
    }

    /// Health at construction-independent call time: the app polls this to
    /// know when a turn is safe. Never loads anything.
    pub async fn health(&self) -> Result<Option<HealthState>, BackendError> {
        let host = self.inner.base_url().trim_end_matches("/v1");
        probe_health(host).await
    }

    pub fn server_reports_video(&self) -> bool {
        self.video
    }
}

impl Backend for BasaltBackend {
    fn name(&self) -> &'static str {
        "basalt"
    }

    fn capabilities(&self) -> Caps {
        self.inner.capabilities()
    }

    fn stream_chat(&self, req: ChatRequest) -> BackendStream {
        // Same wire as OpenAI; the inner backend logs under "basalt"
        // (BasaltOptions sets log_backend), so the WS1 schema stays honest.
        self.inner.stream_chat(req)
    }

    fn cancel(&self, turn: TurnId) {
        self.inner.cancel(turn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn health_state_separates_loaded_loading_and_unloaded() {
        // A server still loading its weights is Loading, never Unloaded
        // (the 2026-12-14 correction: calling it unloaded told Ryan to
        // load a model that was already loading).
        assert_eq!(
            health_state(&json!({"service": "basalt", "loaded": true})),
            Some(HealthState::Loaded)
        );
        assert_eq!(
            health_state(&json!({"service": "basalt", "loaded": false, "loading": true})),
            Some(HealthState::Loading)
        );
        assert_eq!(
            health_state(&json!({"service": "basalt", "loaded": false, "loading": false})),
            Some(HealthState::Unloaded)
        );
        // A missing `loaded` reads as loaded, matching Python's
        // `is not False` (basalt_backend._health_state).
        assert_eq!(health_state(&json!({"service": "basalt"})), Some(HealthState::Loaded));
        // A stranger on the port is never taken for Basalt.
        assert_eq!(health_state(&json!({"service": "something-else"})), None);
        assert_eq!(health_state(&json!({})), None);
    }

    #[test]
    fn video_capability_reads_the_server_log_announcement() {
        assert_eq!(parse_video_log("tag line\n  video  on, FFmpeg 6 (libx264)\nmore"), Some(true));
        assert_eq!(parse_video_log("video  off: FFmpeg missing"), Some(false));
        // The announcement is the server's two-space tagged output; a
        // single space is prose, not the marker.
        assert_eq!(parse_video_log("video on, FFmpeg 6"), None);
        assert_eq!(parse_video_log("nothing here"), None);
    }
}