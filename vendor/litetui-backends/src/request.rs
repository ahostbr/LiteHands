//! T0.1: the request side of the `Backend` trait.
//!
//! Message/content shapes follow the OpenAI-compatible wire format that
//! `custom_backend.py` and Basalt's server accept, including the video part
//! from Basalt `docs/running.md` §Video: `{"type": "video_url",
//! "video_url": {"url": "...", "fps": <=60, "max_frames": 4..=768}}`.

use crate::event::TurnId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    /// Set by the app so it can cancel this exact turn; when absent the
    /// backend allocates one it does not hand back.
    pub turn_id: Option<TurnId>,
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// Backend effort vocabulary (Basalt: none/low/medium/high/xhigh/max).
    pub reasoning_effort: Option<String>,
    pub stop: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentPart>,
    /// Assistant-originated calls replayed into history.
    pub tool_calls: Vec<ToolCall>,
    /// Set on `Role::Tool` messages: the call this result answers.
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self { role: Role::System, content: vec![ContentPart::Text { text: text.into() }], tool_calls: vec![], tool_call_id: None }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::User, content: vec![ContentPart::Text { text: text.into() }], tool_calls: vec![], tool_call_id: None }
    }

    pub fn user_parts(parts: Vec<ContentPart>) -> Self {
        Self { role: Role::User, content: parts, tool_calls: vec![], tool_call_id: None }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self { role: Role::Assistant, content: vec![ContentPart::Text { text: text.into() }], tool_calls: vec![], tool_call_id: None }
    }

    pub fn assistant_tool_calls(calls: Vec<ToolCall>) -> Self {
        Self { role: Role::Assistant, content: vec![], tool_calls: calls, tool_call_id: None }
    }

    pub fn tool_result(tool_call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: vec![ContentPart::Text { text: text.into() }],
            tool_calls: vec![],
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
    VideoUrl { video_url: VideoUrl },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageUrl {
    /// `data:image/png;base64,...` or an http(s) URL.
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoUrl {
    pub url: String,
    /// Frame rate to sample at; the server caps it at 60.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<u8>,
    /// Frame budget; the server accepts 4..=768.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_frames: Option<u16>,
}

/// An OpenAI-style function tool. `parameters` is a JSON schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub parameters: Value,
}

/// One assistant tool call as stored in history. `arguments` is the raw JSON
/// text the model produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}