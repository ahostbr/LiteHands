//! T0.5: the Anthropic Messages API backend.
//!
//! Port of `anthropic_backend.py` + `anthropic_messages.py` + the
//! `claude_request(provider="anthropic")` path of `model_transport.py`:
//! - POST `{base}/messages` with `stream: true`, `x-api-key` +
//!   `anthropic-version` headers.
//! - The outgoing history is repaired exactly the Python way: duplicate or
//!   orphan tool results refuse the whole turn, tool_use blocks get their
//!   missing results filled with an explicit UNKNOWN marker, and
//!   tool_result blocks lead their user message.
//! - Only complete, well-formed tool calls leave the boundary. An
//!   interrupted stream is a failure, never a partially executable turn.
//!   Unknown SSE events are ignored (Anthropic's versioning policy).
//!
//! `reasoning_effort` is NOT mapped on this wire in v1: Python's
//! `claude_request` does not map it for provider="anthropic" either.

use crate::backend::{Backend, BackendStream, CancelRegistry};
use crate::error::BackendError;
use crate::event::{Caps, Event, StopReason, ToolCallDelta, TurnId, Usage};
use crate::logline::TurnLog;
use crate::openai::normalize_base;
use crate::request::{ChatRequest, ContentPart, Role};
use async_stream::stream;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The API version the Python backend pins (`anthropic_backend.API_VERSION`).
pub const DEFAULT_API_VERSION: &str = "2026-10-21";

const DEFAULT_BASE: &str = "https://api.anthropic.com";

/// The repair refusal message, ported from `anthropic_messages.request`.
fn malformed() -> BackendError {
    BackendError::Config(
        "Anthropic cannot replay malformed message/tool history. Start a new conversation or repair the saved history; no tools were replayed."
            .into(),
    )
}

/// The stream-failure message, ported from `anthropic_messages.MessageStream`.
fn unreadable() -> BackendError {
    BackendError::Stream(
        "Anthropic returned an unreadable or incomplete stream. No tools from this response were executed.".into(),
    )
}

/// One content part as an Anthropic block. `data:` image URLs become base64
/// sources; video has no Messages-API spelling here and refuses the turn
/// rather than vanishing (Basalt/OpenAI backends own video).
fn content_blocks(parts: &[ContentPart]) -> Result<Vec<Value>, BackendError> {
    let mut blocks = Vec::new();
    for part in parts {
        match part {
            ContentPart::Text { text } => blocks.push(json!({"type": "text", "text": text})),
            ContentPart::ImageUrl { image_url } => {
                let url = &image_url.url;
                if let Some(rest) = url.strip_prefix("data:") {
                    if let Some((header, data)) = rest.split_once(',') {
                        let media_type = header.split(';').next().unwrap_or("image/png");
                        blocks.push(json!({"type": "image", "source": {
                            "type": "base64", "media_type": media_type, "data": data}}));
                        continue;
                    }
                }
                blocks.push(json!({"type": "image", "source": {"type": "url", "url": url}}));
            }
            ContentPart::VideoUrl { .. } => {
                return Err(BackendError::Config(
                    "The Anthropic backend cannot replay video parts; use a Basalt or OpenAI-compatible backend for video.".into(),
                ));
            }
        }
    }
    Ok(blocks)
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        _ => "user",
    }
}

/// Build the Messages request body: port of `claude_request(provider="anthropic")`
/// plus the `anthropic_messages.request` repair, in Python's order.
pub fn anthropic_body(req: &ChatRequest) -> Result<Value, BackendError> {
    let mut messages: Vec<Value> = Vec::new();
    let mut system: Vec<Value> = Vec::new();
    for m in &req.messages {
        if matches!(m.role, Role::System | Role::Developer) {
            system.extend(content_blocks(&m.content)?);
            continue;
        }
        let mut blocks: Vec<Value> = Vec::new();
        if m.role == Role::Tool {
            blocks.push(json!({
                "type": "tool_result",
                "tool_use_id": m.tool_call_id.clone().ok_or_else(malformed)?,
                "content": parts_text(&m.content),
            }));
        } else {
            blocks.extend(content_blocks(&m.content)?);
            for c in &m.tool_calls {
                let raw = if c.arguments.trim().is_empty() { "{}".to_string() } else { c.arguments.clone() };
                let input: Value = serde_json::from_str(&raw).map_err(|_| malformed())?;
                if !input.is_object() {
                    return Err(malformed());
                }
                blocks.push(json!({"type": "tool_use", "id": c.id, "name": c.name, "input": input}));
            }
        }
        if blocks.is_empty() {
            continue;
        }
        let role = role_name(m.role);
        if let Some(last) = messages.last_mut() {
            if last.get("role").and_then(Value::as_str) == Some(role) {
                if let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut) {
                    arr.extend(blocks);
                    continue;
                }
            }
        }
        messages.push(json!({"role": role, "content": blocks}));
    }

    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "system": system,
        "max_tokens": req.max_tokens.unwrap_or(4096),
        "stream": true,
    });
    if !req.tools.is_empty() {
        body["tools"] = json!(req.tools.iter().map(|t| json!({
            "name": t.name,
            "description": t.description,
            "input_schema": t.parameters,
        })).collect::<Vec<_>>());
    }
    if !req.stop.is_empty() {
        body["stop_sequences"] = json!(req.stop);
    }

    // Repair interrupted turns only on the outgoing copy. Missing output is
    // explicitly UNKNOWN, never an assertion that the tool did not execute.
    repair_messages(body.get_mut("messages").and_then(Value::as_array_mut).ok_or_else(malformed)?)?;
    Ok(body)
}

fn parts_text(parts: &[ContentPart]) -> String {
    parts
        .iter()
        .map(|p| match p {
            ContentPart::Text { text } => text.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        })
        .collect::<Vec<_>>()
        .join("")
}

const UNKNOWN_RESULT: &str = "[litetui transport] no tool output was recorded for this call; outcome UNKNOWN. Verify any side effects before retrying.";

/// The repair pass, ported from `anthropic_messages.request`: duplicate or
/// orphan tool results refuse the turn; assistant tool_use blocks get their
/// results (or the UNKNOWN marker) in a following user message.
fn repair_messages(messages: &mut Vec<Value>) -> Result<(), BackendError> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut index = 0usize;
    while index < messages.len() {
        let role = messages[index].get("role").and_then(Value::as_str).unwrap_or("").to_string();
        if role == "user" {
            let blocks = messages[index]
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut result_ids: Vec<String> = Vec::new();
            for b in &blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    let id = b.get("tool_use_id").and_then(Value::as_str).ok_or_else(malformed)?;
                    if result_ids.iter().any(|seen| seen == id) {
                        return Err(malformed()); // duplicate results
                    }
                    result_ids.push(id.to_string());
                }
            }
            if !result_ids.is_empty() {
                let previous = if index > 0 {
                    messages[index - 1].get("content").and_then(Value::as_array).cloned().unwrap_or_default()
                } else {
                    Vec::new()
                };
                let expected: HashSet<String> = previous
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                    .filter_map(|b| b.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect();
                if !result_ids.iter().all(|id| expected.contains(id)) {
                    return Err(malformed()); // orphan results
                }
                // The API requires tool_result before any ordinary user text.
                let mut ordered: Vec<Value> = blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                    .cloned()
                    .collect();
                ordered.extend(
                    blocks
                        .into_iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) != Some("tool_result")),
                );
                messages[index]["content"] = Value::Array(ordered);
            }
            index += 1;
            continue;
        }
        let call_ids: Vec<String> = messages[index]
            .get("content")
            .and_then(Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                    .filter_map(|b| {
                        if b.get("input").map_or(true, |v| !v.is_object()) {
                            return None;
                        }
                        b.get("id").and_then(Value::as_str).map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        if call_ids.is_empty() {
            index += 1;
            continue;
        }
        // `seen` accumulates across the whole conversation, as Python's does.
        for id in &call_ids {
            if id.is_empty() || seen.contains(id) {
                return Err(malformed()); // invalid tool call
            }
            seen.insert(id.clone());
        }
        if index + 1 >= messages.len()
            || messages[index + 1].get("role").and_then(Value::as_str) != Some("user")
        {
            messages.insert(index + 1, json!({"role": "user", "content": []}));
        }
        let present: HashSet<String> = messages[index + 1]
            .get("content")
            .and_then(Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                    .filter_map(|b| b.get("tool_use_id").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let missing: Vec<Value> = call_ids
            .iter()
            .filter(|id| !present.contains(*id))
            .map(|id| json!({"type": "tool_result", "tool_use_id": id, "is_error": true, "content": UNKNOWN_RESULT}))
            .collect();
        if !missing.is_empty() {
            let arr = messages[index + 1].get("content").and_then(Value::as_array).cloned().unwrap_or_default();
            let mut combined = missing;
            combined.extend(arr);
            messages[index + 1]["content"] = Value::Array(combined);
        }
        index += 1;
    }
    Ok(())
}

/// Merge one usage object's numeric fields into the accumulator.
fn merge_usage(usage: &mut Map<String, Value>, source: Option<&Value>) {
    let Some(Value::Object(src)) = source else { return };
    for (k, v) in src {
        if v.is_number() {
            usage.insert(k.clone(), v.clone());
        }
    }
}

fn index_of(event: &Value) -> Result<usize, BackendError> {
    let v = event.get("index").and_then(Value::as_i64).ok_or_else(unreadable)?;
    if v < 0 {
        return Err(unreadable());
    }
    Ok(v as usize)
}

/// Pure SSE→Event state machine for the Messages wire, ported from
/// `MessageStream._iter_response`. The recorded fixtures in `tests/` drive
/// this exact code; truncation is caught by [`AnthropicMapper::finished`].
#[derive(Debug)]
pub struct AnthropicMapper {
    blocks: HashMap<usize, Value>,
    order: Vec<usize>,
    open: HashSet<usize>,
    arguments: HashMap<usize, String>,
    tool_ids: HashSet<String>,
    names: HashSet<String>,
    usage: Map<String, Value>,
    started: bool,
    completed: bool,
    reason: Option<String>,
}

impl AnthropicMapper {
    /// `tool_names` are the request's tool names; a `tool_use` block for any
    /// other name is an invalid-identity failure (Python's `names` set).
    pub fn new(tool_names: HashSet<String>) -> Self {
        Self {
            blocks: HashMap::new(),
            order: Vec::new(),
            open: HashSet::new(),
            arguments: HashMap::new(),
            tool_ids: HashSet::new(),
            names: tool_names,
            usage: Map::new(),
            started: false,
            completed: false,
            reason: None,
        }
    }

    /// Feed one SSE `data:` payload. Returns the events this event produced.
    pub fn push(&mut self, data: &str) -> Result<Vec<Event>, BackendError> {
        let data = data.trim();
        if data == "[DONE]" {
            return Ok(vec![]);
        }
        let event: Value = serde_json::from_str(data).map_err(|_| unreadable())?;
        if !event.is_object() {
            return Err(unreadable());
        }
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let mut events = vec![];
        match kind {
            "error" => {
                // The provider's own error text; it does not echo credentials.
                let message = event
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic returned an error event.")
                    .to_string();
                return Err(BackendError::Stream(message));
            }
            "message_start" => {
                if self.started {
                    return Err(unreadable()); // duplicate start
                }
                self.started = true;
                let message = event.get("message").and_then(Value::as_object).ok_or_else(unreadable)?;
                merge_usage(&mut self.usage, message.get("usage"));
            }
            "content_block_start" => {
                let index = index_of(&event)?;
                let block = event.get("content_block").and_then(Value::as_object).ok_or_else(unreadable)?.clone();
                if !self.started || self.blocks.contains_key(&index) {
                    return Err(unreadable()); // invalid block start
                }
                let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                match btype {
                    "tool_use" => {
                        let call_id = block.get("id").and_then(Value::as_str).ok_or_else(unreadable)?;
                        let name = block.get("name").and_then(Value::as_str).ok_or_else(unreadable)?;
                        if call_id.is_empty() || self.tool_ids.contains(call_id) || !self.names.contains(name) {
                            return Err(unreadable()); // invalid tool identity
                        }
                        self.tool_ids.insert(call_id.to_string());
                        let initial = block.get("input").and_then(Value::as_object).ok_or_else(unreadable)?;
                        let dumped = if initial.is_empty() {
                            String::new()
                        } else {
                            serde_json::to_string(&Value::Object(initial.clone())).map_err(|_| unreadable())?
                        };
                        self.arguments.insert(index, dumped);
                    }
                    "text" => {
                        let text = block.get("text").and_then(Value::as_str).ok_or_else(unreadable)?;
                        if !text.is_empty() {
                            events.push(Event::TextDelta { text: text.to_string() });
                        }
                    }
                    "thinking" => {
                        block.get("signature").and_then(Value::as_str).ok_or_else(unreadable)?;
                        let thinking = block.get("thinking").and_then(Value::as_str).ok_or_else(unreadable)?;
                        if !thinking.is_empty() {
                            events.push(Event::ReasoningDelta { text: thinking.to_string() });
                        }
                    }
                    _ => {}
                }
                self.order.push(index);
                self.blocks.insert(index, Value::Object(block));
                self.open.insert(index);
            }
            "content_block_delta" => {
                let index = index_of(&event)?;
                if !self.open.contains(&index) {
                    return Err(unreadable()); // delta without open block
                }
                let delta = event.get("delta").and_then(Value::as_object).ok_or_else(unreadable)?.clone();
                let btype = self
                    .blocks
                    .get(&index)
                    .and_then(|b| b.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let dtype = delta.get("type").and_then(Value::as_str).ok_or_else(unreadable)?;
                if btype == "tool_use" && dtype != "input_json_delta" {
                    return Err(unreadable()); // unsupported tool input delta
                }
                let expected = match dtype {
                    "text_delta" => "text",
                    "input_json_delta" => "tool_use",
                    "thinking_delta" | "signature_delta" => "thinking",
                    _ => "", // unknown delta types are ignored (versioning policy)
                };
                if !expected.is_empty() && btype != expected {
                    return Err(unreadable()); // delta type mismatch
                }
                match dtype {
                    "text_delta" => {
                        let text = delta.get("text").and_then(Value::as_str).ok_or_else(unreadable)?;
                        events.push(Event::TextDelta { text: text.to_string() });
                    }
                    "input_json_delta" => {
                        let part = delta.get("partial_json").and_then(Value::as_str).ok_or_else(unreadable)?;
                        let entry = self.arguments.entry(index).or_default();
                        entry.push_str(part);
                    }
                    "thinking_delta" => {
                        let text = delta.get("thinking").and_then(Value::as_str).ok_or_else(unreadable)?;
                        if let Some(b) = self.blocks.get_mut(&index) {
                            let existing = b.get("thinking").and_then(Value::as_str).unwrap_or("").to_string();
                            b["thinking"] = json!(format!("{existing}{text}"));
                        }
                        events.push(Event::ReasoningDelta { text: text.to_string() });
                    }
                    "signature_delta" => {
                        let sig = delta.get("signature").and_then(Value::as_str).ok_or_else(unreadable)?;
                        if let Some(b) = self.blocks.get_mut(&index) {
                            let existing = b.get("signature").and_then(Value::as_str).unwrap_or("").to_string();
                            b["signature"] = json!(format!("{existing}{sig}"));
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = index_of(&event)?;
                if !self.open.remove(&index) {
                    return Err(unreadable()); // stop without open block
                }
                let is_tool = self
                    .blocks
                    .get(&index)
                    .and_then(|b| b.get("type"))
                    .and_then(Value::as_str)
                    == Some("tool_use");
                if is_tool {
                    // Only complete, well-formed tool arguments leave the
                    // boundary: re-parse and re-dump, as Python does.
                    let raw = self.arguments.get(&index).cloned().unwrap_or_default();
                    let parsed: Value = if raw.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&raw).map_err(|_| unreadable())?
                    };
                    if !parsed.is_object() {
                        return Err(unreadable());
                    }
                    let dumped = serde_json::to_string(&parsed).map_err(|_| unreadable())?;
                    self.arguments.insert(index, dumped);
                }
            }
            "message_delta" => {
                let delta = event.get("delta").and_then(Value::as_object).ok_or_else(unreadable)?;
                merge_usage(&mut self.usage, event.get("usage"));
                if let Some(reason) = delta.get("stop_reason").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    self.reason = Some(reason.to_string());
                }
            }
            "message_stop" => {
                if !self.started || !self.open.is_empty() {
                    return Err(unreadable()); // incomplete message
                }
                let reason = self.reason.clone().ok_or_else(unreadable)?;
                if !matches!(
                    reason.as_str(),
                    "end_turn" | "tool_use" | "stop_sequence" | "refusal" | "max_tokens" | "model_context_window_exceeded"
                ) {
                    return Err(unreadable());
                }
                if reason == "max_tokens" || reason == "model_context_window_exceeded" {
                    return Err(BackendError::Stream(
                        "Anthropic reached its response or context limit. Adjust the output budget or compact the conversation. No tools from this response were executed.".into(),
                    ));
                }
                if !self.tool_ids.is_empty() != (reason == "tool_use") {
                    return Err(unreadable()); // inconsistent tool stop
                }
                // Python yields the usage chunk before the calls; this crate's
                // contract ends the stream with TurnEnd, so calls come first.
                for index in self.order.clone() {
                    let is_tool = self
                        .blocks
                        .get(&index)
                        .and_then(|b| b.get("type"))
                        .and_then(Value::as_str)
                        == Some("tool_use");
                    if !is_tool {
                        continue;
                    }
                    let block = self.blocks.get(&index).cloned().unwrap_or_default();
                    events.push(Event::ToolCall(ToolCallDelta {
                        index,
                        call_id: block.get("id").and_then(Value::as_str).map(str::to_string),
                        name: block.get("name").and_then(Value::as_str).map(str::to_string),
                        arguments_delta: self.arguments.get(&index).cloned().unwrap_or_default(),
                    }));
                }
                self.completed = true;
                events.push(Event::TurnEnd { stop_reason: StopReason::from_wire(&reason), usage: self.usage_value() });
            }
            _ => {} // unknown events are ignored (Anthropic's versioning policy)
        }
        Ok(events)
    }

    /// EOF check: true only after a complete `message_stop`. False means the
    /// caller must emit `Event::Error`, never a silent TurnEnd.
    pub fn finished(&self) -> bool {
        self.completed
    }

    /// Token accounting ported from `_usage(raw, "anthropic")`: prompt
    /// includes cache-read and cache-creation tokens.
    pub fn usage_value(&self) -> Option<Usage> {
        if self.usage.is_empty() {
            return None;
        }
        let pick = |k: &str| self.usage.get(k).and_then(Value::as_u64).unwrap_or(0);
        let prompt = pick("input_tokens") + pick("cache_read_input_tokens") + pick("cache_creation_input_tokens");
        let completion = pick("output_tokens");
        Some(Usage { prompt_tokens: prompt, completion_tokens: completion, total_tokens: prompt + completion })
    }
}

/// Configuration for [`AnthropicBackend`].
#[derive(Debug, Clone, Default)]
pub struct AnthropicOptions {
    /// API base; `/v1` is appended when absent. Defaults to the public API.
    pub base_url: Option<String>,
    /// Resolved by the app from settings or the environment; never logged.
    pub api_key: Option<String>,
    /// `anthropic-version` header. Defaults to the Python pin.
    pub api_version: Option<String>,
    /// Capability report; 0 `max_context` means unknown.
    pub caps: Caps,
}

/// The Anthropic Messages backend (T0.5).
pub struct AnthropicBackend {
    base: String,
    api_key: Option<String>,
    api_version: String,
    client: reqwest::Client,
    caps: Caps,
    cancels: Arc<CancelRegistry>,
}

impl AnthropicBackend {
    pub fn new(options: AnthropicOptions) -> Result<Self, BackendError> {
        let base = normalize_base(options.base_url.as_deref().unwrap_or(DEFAULT_BASE))?;
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(20))
            // No total timeout: streaming legitimately outlives any budget.
            .build()
            .map_err(|e| BackendError::Config(format!("HTTP client setup failed: {e}")))?;
        Ok(Self {
            base,
            api_key: options.api_key.filter(|k| !k.trim().is_empty()),
            api_version: options.api_version.unwrap_or_else(|| DEFAULT_API_VERSION.to_string()),
            client,
            caps: options.caps,
            cancels: Arc::new(CancelRegistry::new()),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    pub fn messages_url(&self) -> String {
        format!("{}/messages", self.base)
    }

    fn run(&self, req: ChatRequest) -> BackendStream {
        let body = match anthropic_body(&req) {
            Ok(body) => body,
            Err(e) => {
                // A malformed history fails before any turn exists: one
                // Error event, no registry entry to leak.
                return Box::pin(stream! {
                    yield Event::Error { message: e.to_string() };
                });
            }
        };
        let turn = req.turn_id.unwrap_or_else(TurnId::next);
        let cancel = self.cancels.register(turn);
        let client = self.client.clone();
        let url = self.messages_url();
        let auth = self.api_key.clone();
        let api_version = self.api_version.clone();
        let mut log = TurnLog::start("anthropic", &req.model);
        let names: HashSet<String> = req.tools.iter().map(|t| t.name.clone()).collect();
        let mut mapper = AnthropicMapper::new(names);
        let cancels = Arc::clone(&self.cancels);
        Box::pin(stream! {
            if auth.is_none() {
                let message = "The Anthropic backend has no API key. Provide one in settings.".to_string();
                log.finish(&StopReason::Other("error".into()), Some(&message));
                cancels.release(turn);
                yield Event::Error { message };
                return;
            }
            let mut request = client
                .post(&url)
                .header("anthropic-version", &api_version)
                .json(&body);
            if let Some(key) = &auth {
                request = request.header("x-api-key", key);
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(e) => {
                    let message = format!("Could not connect to the Anthropic API. {e}");
                    log.finish(&StopReason::Other("error".into()), Some(&message));
                    cancels.release(turn);
                    yield Event::Error { message };
                    return;
                }
            };
            if !response.status().is_success() {
                // The body is never rendered: it can echo credentials.
                let message = crate::http::status_message(response.status().as_u16(), "Anthropic");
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
                        let message = format!("Anthropic stream failed: {e}. The response was not replayed.");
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
            if !mapper.finished() && !cancel.cancelled() {
                let message = "Anthropic stream ended before completion. No tools from this response were executed.".to_string();
                log.finish(&StopReason::Other("error".into()), Some(&message));
                cancels.release(turn);
                yield Event::Error { message };
                return;
            }
            cancels.release(turn);
        })
    }
}

impl Backend for AnthropicBackend {
    fn name(&self) -> &'static str {
        "anthropic"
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