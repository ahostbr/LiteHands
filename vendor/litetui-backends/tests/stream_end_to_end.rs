//! End-to-end truncation contract (T1466 WS0): a server that hangs up
//! mid-stream must surface `Event::Error` through the REAL stream path —
//! HTTP → eventsource → mapper → cancel registry → turn log — never a
//! silent `TurnEnd`. The same fixture bytes drive both directions here.

use futures_util::StreamExt;
use litetui_backends::backend::Backend;
use litetui_backends::event::{Event, StopReason};
use litetui_backends::openai::{OpenAiBackend, OpenAiOptions};
use litetui_backends::request::{ChatRequest, Message};

/// One-shot HTTP server: answers the first request with `body` as an SSE
/// response, then hangs up. Returns the base URL to point a backend at.
fn serve_sse(body: &'static str) -> String {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").expect("local bind");
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let Ok((mut sock, _)) = listener.accept() else { return };
        // Drain the request headers; the body is never inspected.
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match sock.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}"
        );
        let _ = sock.write_all(response.as_bytes());
        let _ = sock.flush();
        // Give the client time to read everything before the socket goes away.
        std::thread::sleep(std::time::Duration::from_millis(500));
    });
    format!("http://{addr}")
}

fn request() -> ChatRequest {
    ChatRequest {
        model: "fixture-model".into(),
        messages: vec![Message::user("hi")],
        ..Default::default()
    }
}

#[tokio::test]
async fn complete_fixture_stream_ends_with_turn_end_and_usage() {
    let base = serve_sse(include_str!("fixtures/openai_chat.sse"));
    let backend =
        OpenAiBackend::new(OpenAiOptions { base_url: base, ..Default::default() }).expect("backend");
    let events: Vec<Event> = backend.stream_chat(request()).collect().await;
    assert!(events.iter().any(|event| matches!(event, Event::TextDelta { .. })));
    match events.last().expect("non-empty stream") {
        Event::TurnEnd { stop_reason, usage } => {
            assert_eq!(*stop_reason, StopReason::ToolUse);
            assert_eq!(usage.map(|u| u.total_tokens), Some(59));
        }
        other => panic!("expected TurnEnd, got {other:?}"),
    }
}

#[tokio::test]
async fn truncated_stream_is_an_error_never_a_silent_turn_end() {
    let base = serve_sse(include_str!("fixtures/openai_truncated.sse"));
    let backend =
        OpenAiBackend::new(OpenAiOptions { base_url: base, ..Default::default() }).expect("backend");
    let events: Vec<Event> = backend.stream_chat(request()).collect().await;
    // Deltas arrived before the hang-up ...
    assert!(events.iter().any(|event| matches!(event, Event::TextDelta { .. })));
    // ... but the turn must NOT look finished.
    assert!(!events.iter().any(|event| matches!(event, Event::TurnEnd { .. })));
    match events.last().expect("non-empty stream") {
        Event::Error { message } => {
            assert!(message.contains("ended before completion"), "{message}");
        }
        other => panic!("expected a trailing Error, got {other:?}"),
    }
}