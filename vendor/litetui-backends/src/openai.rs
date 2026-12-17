//! T0.3: the generic OpenAI-compatible backend.
//!
//! POST `{base}/v1/chat/completions` with `stream: true`; SSE lines carry
//! `choices[0].delta.content` / `reasoning_content` / `tool_calls`, exactly
//! the shapes `custom_backend.py`'s server family speaks. Basalt serves the
//! same wire (`basalt_backend.py` IS the Strata backend), so T0.4 reuses this
//! module. The mapping is a pure state machine ([`OpenAiMapper`]) so the
//! recorded-SSE fixtures in `tests/` drive the same code the live stream
//! runs; the truncation rule (EOF without a terminal chunk is an Error,
//! never a silent TurnEnd) lives in [`OpenAiMapper::finished`].

use crate::backend::{Backend, BackendStream, CancelRegistry};
use crate::error::BackendError;
use crate::event::{Event, StopReason, ToolCallDelta, TurnId, Usage};
use crate::logline::TurnLog;
use crate::request::{ChatRequest, ContentPart, Message, Role};
use async_stream::stream;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::Arc;

/// Normalize a server base URL the way `custom_backend.api_base` does:
/// http(s), a hostname, no credentials, no query/fragment, trailing `/v1`.
pub fn normalize_base(value: &str) -> Result<String, BackendError> {
    let trimmed = value.trim().trim_end_matches('/');
    let bad = || BackendError::Config("Server URL must be http(s) with a host, no credentials, query or fragment".into());
    let Some((scheme, rest)) = trimmed.split_once("://") else { return Err(bad()) };
    if !matches!(scheme, "http" | "https") {
        return Err(bad());
    }
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return Err(bad());
    }
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() {
        return Err(bad());
    }
    Ok(if trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    })
}

/// Build the `/v1/chat/completions` request body.
pub fn openai_body(req: &ChatRequest) -> Value {
    let messages: Vec<Value> = req.messages.iter().map(message_body).collect();
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
    });
    if let Some(max_tokens) = req.max_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if let Some(temperature) = req.temperature {
        body["temperature"] = json!(temperature);
    }
    if !req.stop.is_empty() {
        body["stop"] = json!(req.stop);
    }
    if let Some(effort) = &req.reasoning_effort {
        body["reasoning_effort"] = json!(effort);
    }
    if !req.tools.is_empty() {
        body["tools"] = json!(req.tools.iter().map(|t| json!({
            "type": "function",
            "function": {"name": t.name, "description": t.description, "parameters": t.parameters},
        })).collect::<Vec<_>>());
    }
    // Same as the Python turn path (turn_engine.py): ask for the usage
    // chunk so the T0.7 log line can carry tokens.
    body["stream_options"] = json!({"include_usage": true});
    body
}

fn message_body(m: &Message) -> Value {
    let role = match m.role {
        Role::System => "system",
        Role::Developer => "developer",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    if m.role == Role::Tool {
        return json!({
            "role": role,
            "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
            "content": text_of(&m.content),
        });
    }
    let mut out = json!({"role": role});
    if !m.tool_calls.is_empty() {
        // What the model said alongside its tool calls stays in the history;
        // null only when it said nothing (the OpenAI wire allows both).
        let said = text_of(&m.content);
        out["content"] = if said.is_empty() { Value::Null } else { json!(said) };
        out["tool_calls"] = json!(m.tool_calls.iter().map(|c| json!({
            "id": c.id,
            "type": "function",
            "function": {"name": c.name, "arguments": c.arguments},
        })).collect::<Vec<_>>());
    } else {
        out["content"] = json!(m.content.iter().map(content_part_body).collect::<Vec<_>>());
    }
    out
}

fn content_part_body(part: &ContentPart) -> Value {
    match part {
        ContentPart::Text { text } => json!({"type": "text", "text": text}),
        ContentPart::ImageUrl { image_url } => json!({"type": "image_url", "image_url": {"url": image_url.url}}),
        ContentPart::VideoUrl { video_url } => {
            let mut inner = json!({"url": video_url.url});
            if let Some(fps) = video_url.fps {
                inner["fps"] = json!(fps);
            }
            if let Some(max_frames) = video_url.max_frames {
                inner["max_frames"] = json!(max_frames);
            }
            json!({"type": "video_url", "video_url": inner})
        }
    }
}

fn text_of(parts: &[ContentPart]) -> String {
    parts
        .iter()
        .map(|p| match p {
            ContentPart::Text { text } => text.clone(),
            other => {
                // A tool result is text by contract; anything else degrades
                // to its JSON spelling rather than vanishing.
                serde_json::to_string(other).unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join("")
}

/// Pure SSE→Event state machine for the OpenAI-compatible wire.
#[derive(Debug, Default)]
pub struct OpenAiMapper {
    completed: bool,
    usage: Option<Usage>,
    pending_stop: Option<StopReason>,
}

impl OpenAiMapper {
    /// Feed one SSE `data:` payload. `[DONE]` ends the turn; every other
    /// payload must be a JSON chunk object. Returns the events this chunk
    /// produced (zero is normal: usage-only or empty deltas).
    pub fn push(&mut self, data: &str) -> Result<Vec<Event>, BackendError> {
        let data = data.trim();
        if data == "[DONE]" {
            return Ok(self.flush());
        }
        let chunk: Value = serde_json::from_str(data)
            .map_err(|_| BackendError::Stream("OpenAI server returned an unreadable stream.".into()))?;
        let obj = chunk.as_object().ok_or_else(|| {
            BackendError::Stream("OpenAI returned an unreadable stream.".into())
        })?;
        // The final usage-only chunk has an empty choices array.
        if let Some(usage) = obj.get("usage").filter(|u| !u.is_null()) {
            self.usage = parse_usage(usage);
        }
        let Some(choices) = obj.get("choices").and_then(Value::as_array) else {
            return Ok(vec![]);
        };
        let Some(choice) = choices.first() else {
            return Ok(vec![]);
        };
        let mut events = vec![];
        let delta = choice.get("delta").unwrap_or(&Value::Null);
        if let Some(text) = delta.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            events.push(Event::TextDelta { text: text.to_string() });
        }
        if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            events.push(Event::ReasoningDelta { text: reasoning.to_string() });
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let id = call.get("id").and_then(Value::as_str).map(str::to_string);
                let name = call
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let arguments = call
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                events.push(Event::ToolCall(ToolCallDelta {
                    index,
                    call_id: id,
                    name,
                    arguments_delta: arguments,
                }));
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            // The terminal is DEFERRED: with `stream_options.include_usage`
            // the usage-only chunk arrives after finish_reason (Python reads
            // chunk.usage ahead of its choices-less skip, app.py). The turn
            // ends at [DONE] or EOF, carrying whatever usage landed.
            self.completed = true;
            self.pending_stop = Some(StopReason::from_wire(reason));
        }
        Ok(events)
    }

    /// End the turn with the recorded stop reason and any usage seen so far.
    /// Empty when no finish_reason ever arrived (the caller then reports
    /// truncation, never a silent TurnEnd).
    pub fn flush(&mut self) -> Vec<Event> {
        match self.pending_stop.take() {
            Some(stop_reason) => vec![Event::TurnEnd { stop_reason, usage: self.usage }],
            None => vec![],
        }
    }

    /// EOF check: the stream is only whole if a `finish_reason` arrived.
    /// False here means the caller must emit `Event::Error`, never a silent
    /// TurnEnd (the WS0 negative-path contract).
    pub fn finished(&self) -> bool {
        self.completed
    }

    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }
}

fn parse_usage(usage: &Value) -> Option<Usage> {
    let pick = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    if usage.get("prompt_tokens").is_none() && usage.get("input_tokens").is_none() {
        return None;
    }
    // Anthropic-style spelling appears when a Basalt-family server mirrors
    // /v1 with Messages usage; prompt includes cache tokens there.
    let prompt = pick("prompt_tokens") + pick("cache_read_input_tokens") + pick("cache_creation_input_tokens");
    let completion = pick("completion_tokens");
    let total = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(prompt + completion);
    Some(Usage { prompt_tokens: prompt, completion_tokens: completion, total_tokens: total })
}

/// Configuration for [`OpenAiBackend`].
#[derive(Debug, Clone)]
pub struct OpenAiOptions {
    /// Server base; `/v1` is appended when absent ([`normalize_base`]).
    pub base_url: String,
    /// Optional bearer token. Read from the app's settings/env; never logged.
    pub api_key: Option<String>,
    /// Capability report; 0 `max_context` means unknown.
    pub caps: crate::event::Caps,
    /// Backend name for the T0.7 turn log. Defaults to "openai"; Basalt
    /// (same wire) sets "basalt" so WS1's schema sees the real backend.
    pub log_backend: Option<&'static str>,
}

impl Default for OpenAiOptions {
    fn default() -> Self {
        Self { base_url: String::new(), api_key: None, caps: crate::event::Caps { vision: false, video: false, tools: true, max_context: 0 }, log_backend: None }
    }
}

/// The generic OpenAI-compatible backend (T0.3).
pub struct OpenAiBackend {
    base: String,
    api_key: Option<String>,
    client: reqwest::Client,
    caps: crate::event::Caps,
    log_backend: &'static str,
    cancels: Arc<CancelRegistry>,
}

impl OpenAiBackend {
    pub fn new(options: OpenAiOptions) -> Result<Self, BackendError> {
        let base = normalize_base(&options.base_url)?;
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(20))
            // No total timeout: a streaming generation legitimately outlives
            // any fixed budget. Cancellation is the app's stop lever.
            .build()
            .map_err(|e| BackendError::Config(format!("HTTP client setup failed: {e}")))?;
        Ok(Self {
            base,
            api_key: options.api_key,
            client,
            caps: options.caps,
            log_backend: options.log_backend.unwrap_or("openai"),
            cancels: Arc::new(CancelRegistry::new()),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// The chat-completions endpoint of this backend.
    pub fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.base)
    }

    fn run(&self, req: ChatRequest) -> BackendStream {
        let turn = req.turn_id.unwrap_or_else(TurnId::next);
        let cancel = self.cancels.register(turn);
        let client = self.client.clone();
        let url = self.chat_url();
        let body = openai_body(&req);
        let auth = self.api_key.clone();
        let mut log = TurnLog::start(self.log_backend, &req.model);
        let mut mapper = OpenAiMapper::default();
        let cancels = Arc::clone(&self.cancels);
        Box::pin(stream! {
            let mut request = client.post(&url).json(&body);
            if let Some(key) = &auth {
                request = request.bearer_auth(key);
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(e) => {
                    let message = format!("Could not connect to the OpenAI-compatible server. {e}");
                    log.finish(&StopReason::Other("error".into()), Some(&message));
                    cancels.release(turn);
                    yield Event::Error { message };
                    return;
                }
            };
            if !response.status().is_success() {
                // The body is never rendered: it can echo credentials.
                let message = crate::http::status_message(response.status().as_u16(), "OpenAI-compatible server");
                log.finish(&StopReason::Other("error".into()), Some(&message));
                cancels.release(turn);
                yield Event::Error { message };
                return;
            }
            let mut events = response.bytes_stream().eventsource();
            loop {
                if cancel.cancelled() {
                    let message = "Turn was cancelled.".to_string();
                    log.finish(&StopReason::Other("cancelled".into()), Some(&message));
                    cancels.release(turn);
                    yield Event::Error { message };
                    return;
                }
                match events.next().await {
                    None => break,
                    Some(Err(e)) => {
                        let message = format!("OpenAI-compatible stream failed: {e}. The response was not replayed.");
                        log.finish(&StopReason::Other("error".into()), Some(&message));
                        cancels.release(turn);
                        yield Event::Error { message };
                        return;
                    }
                    Some(Ok(event)) => {
                        let produced = match mapper.push(&event.data) {
                            Ok(produced) => produced,
                            Err(e) => {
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
                }
            }
            // EOF: a finish_reason without a closing [DONE] still ends the
            // turn, with whatever usage the server sent.
            for produced in mapper.flush() {
                if let Event::TurnEnd { stop_reason, usage } = &produced {
                    if let Some(usage) = usage {
                        log.set_usage(*usage);
                    }
                    log.finish(stop_reason, None);
                }
                yield produced;
            }
            if !mapper.finished() && !cancel.cancelled() {
                let message = "OpenAI-compatible stream ended before completion. Retry the turn.".to_string();
                log.finish(&StopReason::Other("error".into()), Some(&message));
                cancels.release(turn);
                yield Event::Error { message };
                return;
            }
            cancels.release(turn);
        })
    }
}

impl Backend for OpenAiBackend {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn capabilities(&self) -> crate::event::Caps {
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
mod body_tests {
    use super::*;
    use crate::request::ToolCall;

    fn call() -> ToolCall {
        ToolCall { id: "c1".into(), name: "click".into(), arguments: "{}".into() }
    }

    /// The text an assistant turn carried next to its tool calls used to be
    /// replaced by null, so the model lost its own reasoning on the next turn.
    #[test]
    fn assistant_text_with_tool_calls_is_kept() {
        let mut m = Message::assistant_tool_calls(vec![call()]);
        m.content = vec![ContentPart::Text { text: "Clicking Save.".into() }];
        let body = message_body(&m);
        assert_eq!(body["content"], "Clicking Save.");
        assert_eq!(body["tool_calls"][0]["function"]["name"], "click");
        let silent = message_body(&Message::assistant_tool_calls(vec![call()]));
        assert!(silent["content"].is_null());
    }
}
