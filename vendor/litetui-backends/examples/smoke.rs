//! Live smoke (T1466 WS0 verification): stream one turn from an ALREADY
//! loaded OpenAI-compatible server and print the deltas plus the turn-log
//! line. The example never starts, stops or loads an engine — it only
//! sends one chat request to a server that is already up.
//!
//!     cargo run -p litetui-backends --example smoke -- \
//!         --base http://127.0.0.1:8091 --prompt "say ok"

use futures_util::StreamExt;
use litetui_backends::backend::Backend;
use litetui_backends::event::Event;
use litetui_backends::openai::{OpenAiBackend, OpenAiOptions};
use litetui_backends::request::{ChatRequest, Message};

#[tokio::main]
async fn main() {
    // JSON turn logs (backend, model, t_start, t_first_token, t_end,
    // tokens) go to stdout through the same tracing target WS1 reads.
    tracing_subscriber::fmt()
        .json()
        .with_target(true)
        .with_current_span(false)
        .init();

    let mut base = String::new();
    let mut prompt = String::new();
    let mut model = "default".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--base" => base = args.next().unwrap_or_default(),
            "--prompt" => prompt = args.next().unwrap_or_default(),
            "--model" => model = args.next().unwrap_or_default(),
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }
    if base.is_empty() || prompt.is_empty() {
        eprintln!("usage: smoke -- --base <url> --prompt <text> [--model <name>]");
        std::process::exit(2);
    }

    let backend = match OpenAiBackend::new(OpenAiOptions {
        base_url: base.clone(),
        ..Default::default()
    }) {
        Ok(backend) => backend,
        Err(e) => {
            eprintln!("backend setup failed: {e}");
            std::process::exit(1);
        }
    };
    println!("# POST {}", backend.chat_url());

    let req = ChatRequest {
        model: model.clone(),
        messages: vec![Message::user(prompt)],
        ..Default::default()
    };
    let mut stream = backend.stream_chat(req);
    let mut saw_delta = false;
    let mut terminal_ok = false;
    while let Some(event) = stream.next().await {
        match event {
            Event::TextDelta { text } => {
                saw_delta = true;
                print!("{text}");
            }
            Event::ReasoningDelta { text } => println!("[reasoning] {text}"),
            Event::ToolCall(call) => println!("[tool_call] {} {}", call.name.unwrap_or_default(), call.arguments_delta),
            Event::TurnEnd { stop_reason, usage } => {
                println!();
                println!("# TurnEnd stop={stop_reason:?} usage={usage:?}");
                terminal_ok = true;
            }
            Event::Error { message } => {
                println!();
                eprintln!("# Error: {message}");
            }
        }
    }
    if !terminal_ok {
        eprintln!("# smoke FAILED: stream ended without TurnEnd or Error");
        std::process::exit(1);
    }
    if !saw_delta {
        eprintln!("# smoke note: no text deltas arrived (server may answer differently)");
    }
}