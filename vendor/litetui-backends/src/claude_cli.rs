//! T0.6: the Claude Code CLI backend.
//!
//! Spawn of `claude -p --output-format stream-json --verbose` (detached, no
//! console window: `CREATE_NO_WINDOW`), prompt fed on stdin, one JSON frame
//! per stdout line, mapped to [`Event`] — port of the surface
//! `claude_backend.py` reaches through `claude_agent_sdk`.
//!
//! Scope honesty (WS0): this port maps frames; it does NOT reproduce SDK
//! session semantics — resume ids, MCP config, permission modes, the
//! `claude_code` system-prompt preset, or LiteTUI's tool bridge
//! (`claude_bridge`) are WS1+ wiring. `ChatRequest::tools` are therefore
//! not executed natively; the backend reports the capabilities the app
//! configures and renders the conversation as one text prompt.
//!
//! The version guard is ported from `claude_backend._options`: an explicitly
//! configured executable must answer `--version` with the tested CLI string,
//! or construction refuses.

use crate::backend::{Backend, BackendStream, CancelRegistry};
use crate::error::BackendError;
use crate::event::{Caps, Event, StopReason, ToolCallDelta, TurnId, Usage};
use crate::logline::TurnLog;
use crate::request::{ChatRequest, ContentPart, Role};
use async_stream::stream;
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

/// The tested CLI, ported from `claude_backend.CLI_VERSION`.
pub const CLI_VERSION: &str = "2.1.281 (Claude Code)";

/// Configuration for [`ClaudeCliBackend`].
#[derive(Debug, Clone, Default)]
pub struct ClaudeCliOptions {
    /// Executable override. `None` uses `claude` from PATH; an override is
    /// version-checked at construction, as Python does.
    pub executable: Option<String>,
    /// Passed as `--model` when set.
    pub model: Option<String>,
    /// Extra CLI arguments, appended verbatim after the pinned flags.
    pub extra_args: Vec<String>,
    /// Capability report; 0 `max_context` means unknown.
    pub caps: Caps,
}

/// Render a conversation as the single text prompt `-p` mode accepts.
/// Roles are tagged so multi-turn history survives; images/videos have no
/// text spelling and render as explicit placeholders (never silently
/// dropped, because a model that cannot see them must not be told it can).
pub fn render_prompt(req: &ChatRequest) -> String {
    let mut out = String::new();
    for m in &req.messages {
        match m.role {
            Role::System | Role::Developer => out += "[system]\n",
            Role::User => out += "[user]\n",
            Role::Assistant => out += "[assistant]\n",
            Role::Tool => out += &format!("[tool_result {}]\n", m.tool_call_id.as_deref().unwrap_or("")),
        }
        for part in &m.content {
            match part {
                ContentPart::Text { text } => out += text,
                ContentPart::ImageUrl { .. } => out += "[image: not renderable as text]",
                ContentPart::VideoUrl { .. } => out += "[video: not renderable as text]",
            }
            out += "\n";
        }
        for c in &m.tool_calls {
            out += &format!("[tool_call {} {} {}]\n", c.id, c.name, c.arguments);
        }
        out += "\n";
    }
    out.trim_end().to_string()
}

/// Pure stream-json frame→Event mapper. `system` and `user` (tool-result
/// echoes) frames produce nothing; `assistant` frames emit their complete
/// blocks; `result` is the terminal. Unknown frame types are ignored — the
/// CLI versions its stream the same way the API does.
#[derive(Debug, Default)]
pub struct ClaudeCliMapper {
    message_usage: Option<Usage>,
    completed: bool,
}

impl ClaudeCliMapper {
    /// Feed one stdout line. Returns the events it produced.
    pub fn push(&mut self, frame: &Value) -> Result<Vec<Event>, BackendError> {
        let kind = frame.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "assistant" => {
                let Some(message) = frame.get("message").and_then(Value::as_object) else {
                    return Ok(vec![]);
                };
                if let Some(usage) = message.get("usage").and_then(parse_usage) {
                    self.message_usage = Some(usage);
                }
                let mut events = vec![];
                let Some(blocks) = message.get("content").and_then(Value::as_array) else {
                    return Ok(events);
                };
                for (index, block) in blocks.iter().enumerate() {
                    match block.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(text) = block.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                events.push(Event::TextDelta { text: text.to_string() });
                            }
                        }
                        "thinking" => {
                            if let Some(text) = block.get("thinking").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                events.push(Event::ReasoningDelta { text: text.to_string() });
                            }
                        }
                        "tool_use" => {
                            let arguments = block
                                .get("input")
                                .filter(|v| !v.is_null())
                                .and_then(|v| serde_json::to_string(v).ok())
                                .unwrap_or_default();
                            events.push(Event::ToolCall(ToolCallDelta {
                                index,
                                call_id: block.get("id").and_then(Value::as_str).map(str::to_string),
                                name: block.get("name").and_then(Value::as_str).map(str::to_string),
                                arguments_delta: arguments,
                            }));
                        }
                        _ => {}
                    }
                }
                Ok(events)
            }
            "result" => {
                self.completed = true;
                // 🔴 subtype IS NOT THE VERDICT (claude_events): the CLI
                // emits subtype "success" alongside is_error=True. is_error
                // decides; subtype only labels the stop reason.
                let usage = frame
                    .get("usage")
                    .and_then(parse_usage)
                    .or(self.message_usage);
                if frame.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                    let text = frame.get("result").and_then(Value::as_str).unwrap_or("");
                    let bounded: String = text.chars().take(400).collect();
                    let subtype = frame.get("subtype").and_then(Value::as_str).unwrap_or("error");
                    return Err(crate::error::BackendError::Stream(format!(
                        "Claude CLI reported an error ({subtype}): {bounded}"
                    )));
                }
                let subtype = frame.get("subtype").and_then(Value::as_str).unwrap_or("success");
                let stop_reason = match subtype {
                    "success" => StopReason::EndTurn,
                    "error_max_turns" => StopReason::MaxTokens,
                    other => StopReason::Other(other.to_string()),
                };
                Ok(vec![Event::TurnEnd { stop_reason, usage }])
            }
            _ => Ok(vec![]), // system / user echo / unknown: ignored
        }
    }

    /// EOF check: true only after a `result` frame. False means the caller
    /// must emit `Event::Error`, never a silent TurnEnd.
    pub fn finished(&self) -> bool {
        self.completed
    }
}

/// Usage from a frame's usage object: the API spelling (snake_case), with
/// prompt including cache tokens, ported from `_usage` in claude_events.
fn parse_usage(value: &Value) -> Option<Usage> {
    let obj = value.as_object()?;
    let pick = |k: &str| obj.get(k).and_then(Value::as_u64).unwrap_or(0);
    let prompt = pick("input_tokens") + pick("cache_read_input_tokens") + pick("cache_creation_input_tokens");
    let completion = pick("output_tokens");
    if prompt == 0 && completion == 0 {
        return None;
    }
    Some(Usage { prompt_tokens: prompt, completion_tokens: completion, total_tokens: prompt + completion })
}

/// The Claude Code CLI backend (T0.6).
pub struct ClaudeCliBackend {
    executable: String,
    version_checked: bool,
    model: Option<String>,
    extra_args: Vec<String>,
    caps: Caps,
    cancels: Arc<CancelRegistry>,
}

impl ClaudeCliBackend {
    pub fn new(options: ClaudeCliOptions) -> Result<Self, BackendError> {
        let executable = options.executable.clone().unwrap_or_else(|| "claude".to_string());
        let version_checked = options.executable.is_some();
        if version_checked {
            // Ported guard: an override must be the tested CLI or refuse.
            let output = std::process::Command::new(&executable)
                .arg("--version")
                .output()
                .map_err(|_| BackendError::Config("Cannot run configured Claude executable".into()))?;
            let found = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !output.status.success() || found != CLI_VERSION {
                return Err(BackendError::Config(format!(
                    "Claude executable must match tested CLI {CLI_VERSION}; found {found}"
                )));
            }
        }
        Ok(Self {
            executable,
            version_checked,
            model: options.model.filter(|m| !m.trim().is_empty()),
            extra_args: options.extra_args,
            caps: options.caps,
            cancels: Arc::new(CancelRegistry::new()),
        })
    }

    /// Whether construction ran the `--version` guard (explicit override).
    pub fn version_checked(&self) -> bool {
        self.version_checked
    }

    fn argv(&self, model: &str) -> Vec<String> {
        let mut argv = vec![
            "-p".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
        ];
        if let Some(model) = self.model.clone().or_else(|| {
            (!model.trim().is_empty()).then(|| model.to_string())
        }) {
            argv.push("--model".to_string());
            argv.push(model);
        }
        argv.extend(self.extra_args.iter().cloned());
        argv
    }

    fn run(&self, req: ChatRequest) -> BackendStream {
        let turn = req.turn_id.unwrap_or_else(TurnId::next);
        let cancel = self.cancels.register(turn);
        let prompt = render_prompt(&req);
        let argv = self.argv(&req.model);
        let executable = self.executable.clone();
        let mut log = TurnLog::start("claude-cli", &req.model);
        let mut mapper = ClaudeCliMapper::default();
        let cancels = Arc::clone(&self.cancels);
        Box::pin(stream! {
            let mut command = tokio::process::Command::new(&executable);
            command
                .args(&argv)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            #[cfg(windows)]
            {
                // Detached: no console window, as claude_session.py does.
                command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(e) => {
                    let message = format!("Could not start the Claude CLI ({executable}). {e}");
                    log.finish(&StopReason::Other("error".into()), Some(&message));
                    cancels.release(turn);
                    yield Event::Error { message };
                    return;
                }
            };
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let outcome = async {
                        stdin.write_all(prompt.as_bytes()).await?;
                        stdin.shutdown().await
                    };
                    if let Err(e) = outcome.await {
                        let message = format!("Could not feed the prompt to the Claude CLI. {e}");
                        log.finish(&StopReason::Other("error".into()), Some(&message));
                        cancels.release(turn);
                        yield Event::Error { message };
                        return;
                    }
                }
            }
            // stderr is collected for the failure diagnostic; the pipe must
            // be drained or a chatty child blocks on a full buffer.
            let stderr_task = {
                let stderr = child.stderr.take();
                tokio::spawn(async move {
                    let mut buf = String::new();
                    if let Some(mut stderr) = stderr {
                        let _ = stderr.read_to_string(&mut buf).await;
                    }
                    buf
                })
            };
            let stdout = match child.stdout.take() {
                Some(stdout) => stdout,
                None => {
                    let message = "The Claude CLI gave no stdout.".to_string();
                    log.finish(&StopReason::Other("error".into()), Some(&message));
                    cancels.release(turn);
                    yield Event::Error { message };
                    return;
                }
            };
            let mut reader = tokio::io::BufReader::new(stdout);
            let mut line: Vec<u8> = Vec::new();
            loop {
                if cancel.cancelled() {
                    let _ = child.start_kill();
                    let message = "Turn was cancelled.".to_string();
                    log.finish(&StopReason::Other("cancelled".into()), Some(&message));
                    cancels.release(turn);
                    yield Event::Error { message };
                    return;
                }
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Err(e) => {
                        let message = format!("Claude CLI stdout failed: {e}");
                        log.finish(&StopReason::Other("error".into()), Some(&message));
                        cancels.release(turn);
                        yield Event::Error { message };
                        return;
                    }
                    Ok(0) => break,
                    Ok(_) => {}
                }
                let Ok(text) = std::str::from_utf8(&line) else {
                    // One unreadable line does not kill the turn: the CLI
                    // interleaves diagnostics; the result frame is the verdict.
                    tracing::debug!(target: "litetui_backends::claude_cli", "skipping non-UTF8 CLI line");
                    continue;
                };
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                let frame: Value = match serde_json::from_str(text) {
                    Ok(frame) => frame,
                    Err(_) => {
                        tracing::debug!(target: "litetui_backends::claude_cli", "skipping unreadable CLI line");
                        continue;
                    }
                };
                let produced = match mapper.push(&frame) {
                            Ok(produced) => produced,
                            Err(e) => {
                                let _ = child.start_kill();
                                log.finish(&StopReason::Other("error".into()), Some(&e.to_string()));
                                cancels.release(turn);
                                yield Event::Error { message: e.to_string() };
                                return;
                            }
                        };
                        let mut terminal = false;
                        for produced in produced {
                            match &produced {
                                Event::TurnEnd { stop_reason, usage } => {
                                    terminal = true;
                                    if let Some(usage) = usage {
                                        log.set_usage(*usage);
                                    }
                                    log.finish(stop_reason, None);
                                }
                                Event::TextDelta { .. } | Event::ReasoningDelta { .. } | Event::ToolCall(_) => {
                                    log.note_first_token();
                                }
                                Event::Error { message } => {
                                    log.finish(&StopReason::Other("error".into()), Some(message));
                                }
                            }
                            yield produced;
                        }
                        if terminal {
                            break;
                        }
            }
            let stderr_text = stderr_task.await.unwrap_or_default();
            let _ = child.wait().await;
            if !mapper.finished() && !cancel.cancelled() {
                let bounded: String = stderr_text.trim().chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect();
                let mut message = "Claude CLI stream ended before a result frame. The turn was not replayed.".to_string();
                if !bounded.trim().is_empty() {
                    message.push_str(&format!(" CLI said: {bounded}"));
                }
                log.finish(&StopReason::Other("error".into()), Some(&message));
                cancels.release(turn);
                yield Event::Error { message };
                return;
            }
            cancels.release(turn);
        })
    }
}

impl Backend for ClaudeCliBackend {
    fn name(&self) -> &'static str {
        "claude-cli"
    }

    fn capabilities(&self) -> Caps {
        self.caps
    }

    fn stream_chat(&self, req: ChatRequest) -> BackendStream {
        self.run(req)
    }

    fn cancel(&self, turn: TurnId) {
        self.cancels.cancel(turn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::Message;
    use serde_json::json;

    #[test]
    fn prompt_tags_roles_and_never_drops_media_silently() {
        let req = ChatRequest {
            model: "test".into(),
            messages: vec![
                Message::system("be brief"),
                Message::user_parts(vec![ContentPart::Text { text: "look".into() }]),
                Message::assistant("done"),
                Message::tool_result("call_1", "output"),
            ],
            ..Default::default()
        };
        let prompt = render_prompt(&req);
        assert!(prompt.starts_with("[system]\nbe brief"));
        assert!(prompt.contains("[user]\nlook"));
        assert!(prompt.contains("[assistant]\ndone"));
        assert!(prompt.contains("[tool_result call_1]\noutput"));
        let with_image = ChatRequest {
            messages: vec![Message::user_parts(vec![ContentPart::ImageUrl {
                image_url: crate::request::ImageUrl { url: "data:image/png;base64,AA".into() },
            }])],
            ..Default::default()
        };
        assert!(render_prompt(&with_image).contains("[image: not renderable as text]"));
    }

    #[test]
    fn result_frame_is_the_verdict_not_the_subtype() {
        let mut mapper = ClaudeCliMapper::default();
        // subtype "success" + is_error must read as an error (claude_events).
        let err = mapper.push(&json!({"type": "result", "subtype": "success", "is_error": true, "result": "boom"}));
        assert!(matches!(err, Err(crate::error::BackendError::Stream(_))));
        // A verdict IS a verdict even when it is an error: the stream loop
        // surfaces the Err and never consults finished() again.
        assert!(mapper.finished());
        let mut ok = ClaudeCliMapper::default();
        let events = ok
            .push(&json!({"type": "result", "subtype": "success", "is_error": false,
                          "usage": {"input_tokens": 5, "output_tokens": 2}}))
            .unwrap();
        assert!(ok.finished());
        assert!(matches!(&events[..], [Event::TurnEnd { stop_reason: StopReason::EndTurn, usage: Some(u) }] if u.total_tokens == 7));
    }

    #[test]
    fn assistant_blocks_map_to_deltas_and_tool_calls() {
        let mut mapper = ClaudeCliMapper::default();
        let events = mapper
            .push(&json!({"type": "assistant", "message": {"content": [
                {"type": "text", "text": "hi"},
                {"type": "tool_use", "id": "t1", "name": "Read", "input": {"path": "x"}}
            ]}}))
            .unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], Event::TextDelta { text } if text == "hi"));
        assert!(matches!(&events[1], Event::ToolCall(c) if c.call_id.as_deref() == Some("t1") && c.arguments_delta.contains("x")));
        // system/user echo frames produce nothing.
        assert!(mapper.push(&json!({"type": "system", "subtype": "init"})).unwrap().is_empty());
        assert!(mapper.push(&json!({"type": "user", "message": {"content": []}})).unwrap().is_empty());
    }

    #[test]
    fn argv_pins_the_stream_json_flags() {
        let backend = ClaudeCliBackend::new(ClaudeCliOptions {
            caps: Caps { vision: false, video: false, tools: true, max_context: 0 },
            ..Default::default()
        })
        .unwrap();
        let argv = backend.argv("sonnet");
        assert_eq!(&argv[..4], &["-p", "--output-format", "stream-json", "--verbose"]);
        assert_eq!(&argv[4..], &["--model", "sonnet"]);
    }
}