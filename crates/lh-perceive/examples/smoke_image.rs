//! `smoke_image` — the ONE live image smoke Sentinel allows (2026-12-15):
//! sends a single screenshot to a local Basalt (default
//! `http://127.0.0.1:8091`, model already loaded) and prints the reply.
//!
//! Run at most once per go-ahead. Image path only: video is OFF on this box
//! until the FFmpeg DLLs sit beside the server (D14).
//!
//! cargo run -p lh-perceive --example smoke_image -- --base http://127.0.0.1:8091

use std::{
    io::{Read, Write},
    net::TcpStream,
};

use base64::Engine;
use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |name: &str| -> Option<String> {
        args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
    };
    let base = arg("--base").unwrap_or_else(|| "http://127.0.0.1:8091".to_string());
    let monitor_arg: Option<u32> = arg("--monitor").and_then(|v| v.parse().ok());

    if !lh_perceive::capture::set_dpi_awareness() {
        eprintln!("warning: DPI awareness context not set; capture may be virtualized on scaled monitors");
    }
    let layout = lh_perceive::capture::enumerate()?;
    let monitor = match monitor_arg {
        Some(id) => layout.get(id).ok_or_else(|| format!("monitor {id} not present"))?,
        None => layout.iter().find(|m| m.primary).ok_or("no primary monitor")?,
    };

    let rgba = lh_perceive::capture::capture_monitor(monitor)?;
    let mut tracker = lh_perceive::idle::IdleTracker::new();
    let frame = tracker.observe(monitor, &rgba, 0)?.expect("first observe emits");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.png);

    let body = json!({
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": "Describe this screenshot in one sentence." },
                { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{b64}") } },
            ],
        }],
        "stream": false,
        "max_tokens": 80,
    })
    .to_string();

    // Minimal HTTP/1.1 POST over loopback (no TLS needed for 127.0.0.1).
    let (host, port) = base
        .trim_start_matches("http://")
        .split_once(':')
        .ok_or_else(|| format!("base must be http://host:port, got {base}"))?;
    let mut stream = TcpStream::connect((host, port.parse::<u16>()?))?;
    let request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(request.as_bytes())?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    let text = String::from_utf8_lossy(&response).into_owned();
    let (head, payload) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    println!("--- status line: {}", head.lines().next().unwrap_or("<none>"));
    println!("--- reply:");
    println!("{payload}");
    Ok(())
}