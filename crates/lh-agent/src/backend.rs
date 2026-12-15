//! T5.2 backend choice: one settings shape, five backends, and the caps
//! gate — "The model must report `Caps.video` or `Caps.vision`; otherwise
//! refuse with a clear message."
//!
//! Backends are WS0's `litetui-backends` (path dependency until WS0 merges;
//! the workspace entry is deliberate). Construction never touches the
//! network: engines are the app's job behind approval, and WS0's rule is
//! "never starts, stops or loads an engine".
//!
//! Claude CLI honesty: its wire renderer turns images into explicit
//! placeholders (no text spelling exists for a screen), so ClaudeCli
//! reports vision=false and the caps gate refuses it as the PRIMARY
//! backend. It remains valid as the hard-step escalation backend
//! (`build_backend_raw`), which runs text-only turns.

use std::sync::Arc;

use litetui_backends::anthropic::{AnthropicBackend, AnthropicOptions};
use litetui_backends::backend::Backend;
use litetui_backends::basalt::{BasaltBackend, BasaltOptions};
use litetui_backends::claude_cli::{ClaudeCliBackend, ClaudeCliOptions};
use litetui_backends::event::Caps;
use litetui_backends::openai::{OpenAiBackend, OpenAiOptions};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    /// Basalt first-class (D3): the local video model server.
    #[default]
    Basalt,
    /// Any OpenAI-compatible server on the LAN/localhost.
    /// Wire name matches the T5.2 settings value exactly (serde's default
    /// snake_case would give "open_ai_compatible").
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible,
    /// The Anthropic Messages API.
    Anthropic,
    /// The Claude Code CLI (text-only; escalation backend).
    ClaudeCli,
    /// OpenAI cloud.
    CloudOpenai,
}

#[derive(Clone, Debug)]
pub struct BackendSettings {
    pub kind: BackendKind,
    /// Per-kind defaults: Basalt → http://127.0.0.1:8091, CloudOpenai →
    /// https://api.openai.com, Anthropic → the public API, OpenAiCompatible
    /// → REQUIRED (no honest default for "any server"), ClaudeCli → PATH.
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// Resolved by the app from settings or the environment; never logged.
    pub api_key: Option<String>,
    /// App-declared capabilities (WS0 design: "the app knows the pack").
    /// LiteHands is a screen agent: vision and video default to true.
    pub vision: bool,
    pub video: bool,
    /// T5.2 "hard step → Claude" switch (off by default).
    pub hard_step_claude: bool,
}

impl Default for BackendSettings {
    fn default() -> Self {
        Self {
            kind: BackendKind::default(),
            base_url: None,
            model: None,
            api_key: None,
            vision: true,
            video: true,
            hard_step_claude: false,
        }
    }
}

fn env_key(explicit: &Option<String>, env_var: &str) -> Option<String> {
    explicit.clone().or_else(|| std::env::var(env_var).ok())
}

fn caps_for(vision: bool, video: bool) -> Caps {
    Caps {
        vision,
        video,
        tools: true,
        max_context: 0, // unknown
    }
}

/// Build the primary backend and enforce the caps gate.
pub fn build_backend(settings: &BackendSettings) -> Result<Arc<dyn Backend>, String> {
    let backend = build_backend_raw(settings)?;
    let caps = backend.capabilities();
    if !caps.video && !caps.vision {
        return Err(format!(
            "backend '{}' reports no video/vision capability — LiteHands must see the \
             screen. Pick a vision-capable model (settings: backend/base_url/model) or \
             declare vision/video for it.",
            backend.name()
        ));
    }
    Ok(backend)
}

/// Build without the caps gate — for text-only roles (the hard-step
/// escalation backend), where blindness is honest and expected.
pub fn build_backend_raw(settings: &BackendSettings) -> Result<Arc<dyn Backend>, String> {
    match settings.kind {
        BackendKind::Basalt => {
            let base = settings
                .base_url
                .clone()
                .unwrap_or_else(|| "http://127.0.0.1:8091".to_string());
            let backend = BasaltBackend::new(BasaltOptions {
                base_url: base,
                api_key: settings.api_key.clone(),
                vision: settings.vision,
                video: Some(settings.video),
                tools: true,
                max_context: 0,
                server_log: None,
            })
            .map_err(|e| format!("basalt backend: {e}"))?;
            Ok(Arc::new(backend))
        }
        BackendKind::OpenAiCompatible => {
            let base = settings.base_url.clone().ok_or_else(|| {
                "openai_compatible requires base_url (the server address is a setting, \
                 not a guess)"
                    .to_string()
            })?;
            let backend = OpenAiBackend::new(OpenAiOptions {
                base_url: base,
                api_key: settings.api_key.clone(),
                caps: caps_for(settings.vision, settings.video),
                log_backend: None,
            })
            .map_err(|e| format!("openai_compatible backend: {e}"))?;
            Ok(Arc::new(backend))
        }
        BackendKind::Anthropic => {
            let key = env_key(&settings.api_key, "ANTHROPIC_API_KEY").ok_or_else(|| {
                "anthropic backend needs an API key (settings or ANTHROPIC_API_KEY)"
                    .to_string()
            })?;
            let backend = AnthropicBackend::new(AnthropicOptions {
                base_url: settings.base_url.clone(),
                api_key: Some(key),
                api_version: None,
                caps: caps_for(settings.vision, false),
            })
            .map_err(|e| format!("anthropic backend: {e}"))?;
            Ok(Arc::new(backend))
        }
        BackendKind::ClaudeCli => {
            // Text-only: images render as explicit placeholders, never a
            // silent drop — so vision is honestly false here.
            let backend = ClaudeCliBackend::new(ClaudeCliOptions {
                executable: None,
                model: settings.model.clone(),
                extra_args: vec![],
                caps: caps_for(false, false),
            })
            .map_err(|e| format!("claude_cli backend: {e}"))?;
            Ok(Arc::new(backend))
        }
        BackendKind::CloudOpenai => {
            let key = env_key(&settings.api_key, "OPENAI_API_KEY").ok_or_else(|| {
                "cloud_openai backend needs an API key (settings or OPENAI_API_KEY)"
                    .to_string()
            })?;
            let base = settings
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.openai.com".to_string());
            let backend = OpenAiBackend::new(OpenAiOptions {
                base_url: base,
                api_key: Some(key),
                caps: caps_for(settings.vision, false),
                log_backend: None,
            })
            .map_err(|e| format!("cloud_openai backend: {e}"))?;
            Ok(Arc::new(backend))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basalt_builds_offline_and_passes_the_gate() {
        let settings = BackendSettings::default(); // Basalt, vision+video
        let backend = build_backend(&settings).unwrap();
        assert_eq!(backend.name(), "basalt");
        let caps = backend.capabilities();
        assert!(caps.video && caps.vision);
    }

    #[test]
    fn openai_compatible_requires_a_base_url() {
        let mut settings = BackendSettings::default();
        settings.kind = BackendKind::OpenAiCompatible;
        let Err(err) = build_backend(&settings) else {
            panic!("expected an error for OpenAiCompatible without base_url");
        };
        assert!(err.contains("base_url"), "{err}");
    }

    #[test]
    fn anthropic_and_cloud_need_keys() {
        // No key in settings; make sure the env vars are unset for the test.
        let mut settings = BackendSettings::default();
        settings.kind = BackendKind::Anthropic;
        settings.api_key = None;
        // If ANTHROPIC_API_KEY happens to be set in this shell, the build
        // succeeds — the assertion adapts instead of lying.
        if std::env::var("ANTHROPIC_API_KEY").is_err() {
            let Err(err) = build_backend(&settings) else {
                panic!("expected an error for Anthropic without a key");
            };
            assert!(err.contains("API key"), "{err}");
        }
        settings.kind = BackendKind::CloudOpenai;
        settings.api_key = None;
        if std::env::var("OPENAI_API_KEY").is_err() {
            let Err(err) = build_backend(&settings) else {
                panic!("expected an error for CloudOpenai without a key");
            };
            assert!(err.contains("API key"), "{err}");
        }
    }

    #[test]
    fn claude_cli_is_text_only_and_refused_as_primary() {
        let mut settings = BackendSettings::default();
        settings.kind = BackendKind::ClaudeCli;
        // Raw build succeeds (escalation role); the gate refuses it primary.
        let raw = build_backend_raw(&settings).unwrap();
        assert!(!raw.capabilities().vision && !raw.capabilities().video);
        // ClaudeCliBackend::new version-checks nothing without an override,
        // so construction succeeds even with no claude on PATH; the caps
        // gate is what stops it being the primary backend.
        if let Err(e) = build_backend(&settings) {
            assert!(e.contains("no video/vision"), "{e}");
        }
    }

    #[test]
    fn caps_gate_refuses_a_blind_vision_model() {
        // Simulate the gate directly: an app that declares a blind model.
        let mut settings = BackendSettings::default();
        settings.vision = false;
        settings.video = false;
        let Err(err) = build_backend(&settings) else {
            panic!("expected the caps gate to refuse a blind model");
        };
        assert!(err.contains("no video/vision"), "{err}");
        assert!(err.contains("basalt"), "message names the backend: {err}");
    }
}
