//! Fixture-driven tests (T1466 WS0): recorded wire captures drive the SAME
//! mapper code the live streams run. No server, no CLI process, no network —
//! each `tests/fixtures/` file is fed through the public mapper exactly the
//! way `run()` feeds it.

use litetui_backends::anthropic::AnthropicMapper;
use litetui_backends::claude_cli::ClaudeCliMapper;
use litetui_backends::event::{Event, StopReason, ToolCallDelta};
use litetui_backends::openai::OpenAiMapper;
use std::collections::HashSet;

/// SSE wire text → the `data:` payloads eventsource-stream would deliver.
/// `event:` lines and blank separators are structural, not payload.
fn sse_payloads(fixture: &str) -> Vec<String> {
    fixture
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|payload| !payload.is_empty())
        .map(str::to_string)
        .collect()
}

fn texts(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Event::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn tool_calls(events: &[Event]) -> Vec<&ToolCallDelta> {
    events.iter().filter_map(|event| match event {
        Event::ToolCall(call) => Some(call),
        _ => None,
    })
    .collect()
}

#[test]
fn openai_fixture_streams_a_full_tool_turn() {
    let mut mapper = OpenAiMapper::default();
    let mut events = vec![];
    for payload in sse_payloads(include_str!("fixtures/openai_chat.sse")) {
        events.extend(mapper.push(&payload).expect("readable stream"));
    }
    assert_eq!(texts(&events), "Hello world");
    assert!(events
        .iter()
        .any(|event| matches!(event, Event::ReasoningDelta { text } if text == "checking the weather")));
    let calls = tool_calls(&events);
    assert_eq!(calls.len(), 3, "identity + two argument fragments");
    assert_eq!(calls[0].call_id.as_deref(), Some("call_fixture_1"));
    assert_eq!(calls[0].name.as_deref(), Some("get_weather"));
    let arguments: String = calls.iter().map(|call| call.arguments_delta.as_str()).collect();
    assert_eq!(arguments, r#"{"city":"Osaka"}"#);
    // The terminal is the LAST event and carries the usage from the chunk
    // AFTER finish_reason — the trailing-usage contract.
    assert!(mapper.finished());
    match events.last().expect("non-empty stream") {
        Event::TurnEnd { stop_reason, usage } => {
            assert_eq!(*stop_reason, StopReason::ToolUse);
            let usage = usage.expect("trailing usage chunk must reach TurnEnd");
            assert_eq!(
                (usage.prompt_tokens, usage.completion_tokens, usage.total_tokens),
                (42, 17, 59)
            );
        }
        other => panic!("stream must end with TurnEnd, got {other:?}"),
    }
}

#[test]
fn openai_truncated_fixture_never_looks_like_a_finished_turn() {
    let mut mapper = OpenAiMapper::default();
    let mut events = vec![];
    for payload in sse_payloads(include_str!("fixtures/openai_truncated.sse")) {
        events.extend(mapper.push(&payload).expect("readable stream"));
    }
    // Deltas arrived, but no finish_reason: the caller must report Error.
    assert!(texts(&events).starts_with("Hello wor"));
    assert!(!mapper.finished());
    assert!(mapper.flush().is_empty(), "no stop reason means nothing to end with");
    assert!(!events.iter().any(|event| matches!(event, Event::TurnEnd { .. })));
}

#[test]
fn anthropic_fixture_streams_text_and_ends_with_usage() {
    let mut mapper = AnthropicMapper::new(HashSet::new());
    let mut events = vec![];
    for payload in sse_payloads(include_str!("fixtures/anthropic_chat.sse")) {
        events.extend(mapper.push(&payload).expect("readable stream"));
    }
    assert_eq!(texts(&events), "Hello world");
    assert!(mapper.finished());
    match events.last().expect("non-empty stream") {
        Event::TurnEnd { stop_reason, usage } => {
            assert_eq!(*stop_reason, StopReason::EndTurn);
            // message_start (input 10, output 1) merged with message_delta
            // (output 7): last write wins per key.
            let usage = usage.expect("usage from message_start + message_delta");
            assert_eq!(
                (usage.prompt_tokens, usage.completion_tokens, usage.total_tokens),
                (10, 7, 17)
            );
        }
        other => panic!("stream must end with TurnEnd, got {other:?}"),
    }
}

#[test]
fn anthropic_fixture_rebuilds_tool_arguments_at_block_stop() {
    let names: HashSet<String> = ["get_weather".to_string()].into_iter().collect();
    let mut mapper = AnthropicMapper::new(names);
    let mut events = vec![];
    for payload in sse_payloads(include_str!("fixtures/anthropic_tools.sse")) {
        events.extend(mapper.push(&payload).expect("readable stream"));
    }
    assert!(mapper.finished());
    let calls = tool_calls(&events);
    assert_eq!(calls.len(), 1);
    let call = calls[0];
    assert_eq!(call.call_id.as_deref(), Some("toolu_fixture_1"));
    assert_eq!(call.name.as_deref(), Some("get_weather"));
    // partial_json fragments re-parse and re-dump at content_block_stop.
    assert_eq!(call.arguments_delta, r#"{"city":"Osaka"}"#);
    match events.last().expect("non-empty stream") {
        Event::TurnEnd { stop_reason, usage } => {
            assert_eq!(*stop_reason, StopReason::ToolUse);
            assert_eq!(usage.map(|u| u.total_tokens), Some(57));
        }
        other => panic!("stream must end with TurnEnd, got {other:?}"),
    }
}

#[test]
fn anthropic_truncated_fixture_is_not_a_finished_turn() {
    let mut mapper = AnthropicMapper::new(HashSet::new());
    let mut events = vec![];
    for payload in sse_payloads(include_str!("fixtures/anthropic_truncated.sse")) {
        events.extend(mapper.push(&payload).expect("readable stream"));
    }
    assert_eq!(texts(&events), "Half a thought");
    assert!(!mapper.finished());
    assert!(!events.iter().any(|event| matches!(event, Event::TurnEnd { .. })));
}

fn claude_frames(fixture: &str) -> Vec<serde_json::Value> {
    fixture
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("valid JSON frame"))
        .collect()
}

#[test]
fn claude_fixture_frames_map_to_deltas_and_a_verdict() {
    let mut mapper = ClaudeCliMapper::default();
    let mut events = vec![];
    for frame in claude_frames(include_str!("fixtures/claude_frames.jsonl")) {
        events.extend(mapper.push(&frame).expect("readable frame"));
    }
    assert_eq!(texts(&events), "Hello from the CLI.");
    let calls = tool_calls(&events);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_id.as_deref(), Some("toolu_fixture_2"));
    assert_eq!(calls[0].name.as_deref(), Some("get_weather"));
    assert_eq!(calls[0].arguments_delta, r#"{"city":"Osaka"}"#);
    assert!(mapper.finished());
    match events.last().expect("non-empty stream") {
        Event::TurnEnd { stop_reason, usage } => {
            assert_eq!(*stop_reason, StopReason::EndTurn);
            assert_eq!(usage.map(|u| u.total_tokens), Some(13));
        }
        other => panic!("stream must end with TurnEnd, got {other:?}"),
    }
}

#[test]
fn claude_error_frame_is_the_verdict_even_when_subtype_says_success() {
    let mut mapper = ClaudeCliMapper::default();
    let mut events = vec![];
    let mut failure = None;
    for frame in claude_frames(include_str!("fixtures/claude_error.jsonl")) {
        match mapper.push(&frame) {
            Ok(produced) => events.extend(produced),
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    let error = failure.expect("is_error result frame must surface as Err");
    assert!(matches!(error, litetui_backends::error::BackendError::Stream(_)));
    assert!(error.to_string().contains("boom"));
    // A verdict was reached even though it is an error: the stream loop
    // surfaces the Err and never consults finished() again.
    assert!(mapper.finished());
    assert!(events.iter().any(|event| matches!(event, Event::TextDelta { text } if text == "Working on it.")));
    assert!(!events.iter().any(|event| matches!(event, Event::TurnEnd { .. })));
}