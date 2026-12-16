//! T4.4 wire-contract tests for the LiteSuite Voice API backend against a
//! local mock (no dependency on the real :7438, no sound played — the sink
//! is a mute fake).
//!
//! The contract, read from LiteSuite's api-server.ts on 2026-12-15:
//! - `GET /v1/health` → 200 `{"ok":true,"app":"LiteSuite"}` = available;
//! - `POST /v1/tts/generate` `{"text":...}` → 200 WAV bytes (or 503/400);
//! - `POST /v1/tts/external-speaking` `{"speaking":true|false}` = the
//!   echo-guard lease while an external process drives the speakers;
//! - there is NO stop route: barge-in stops local playback instead.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use lh_voice::tts::{AudioSink, TtsBackend, TtsDispatch, VoiceApiBackend};

/// Mute sink: records what would have been played, never touches a device.
struct FakeSink {
    played: Mutex<Vec<usize>>,
    stops: AtomicUsize,
    playing: AtomicBool,
}

impl FakeSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            played: Mutex::new(Vec::new()),
            stops: AtomicUsize::new(0),
            playing: AtomicBool::new(false),
        })
    }
}

impl AudioSink for FakeSink {
    fn play_blocking(&self, wav_bytes: &[u8]) -> Result<(), String> {
        self.played.lock().unwrap().push(wav_bytes.len());
        Ok(())
    }
    fn stop(&self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
    }
    fn playing(&self) -> bool {
        self.playing.load(Ordering::SeqCst)
    }
}

/// One request off the wire: (path, head, body). Robust to what hyper
/// actually sends: lowercase header names, Content-Length or chunked body.
fn read_request(stream: &mut std::net::TcpStream) -> (String, String, String) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let mut b = [0u8; 1];
        if stream.read(&mut b).unwrap() == 0 {
            break;
        }
        buf.push(b[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head_end = buf.len();
    let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in head.lines() {
        if let Some(v) = line.strip_prefix("content-length:") {
            content_length = v.trim().parse().ok();
        }
        if line.starts_with("transfer-encoding:") && line.contains("chunked") {
            chunked = true;
        }
    }
    if let Some(cl) = content_length {
        while buf.len() < head_end + cl {
            let mut b = [0u8; 1];
            if stream.read(&mut b).unwrap() == 0 {
                break;
            }
            buf.push(b[0]);
        }
    } else if chunked {
        loop {
            let mut line = Vec::new();
            loop {
                let mut b = [0u8; 1];
                if stream.read(&mut b).unwrap() == 0 {
                    break;
                }
                if b[0] == b'\n' {
                    break;
                }
                line.push(b[0]);
            }
            let size_text = String::from_utf8_lossy(&line).trim().to_string();
            let size = usize::from_str_radix(size_text.split(';').next().unwrap_or(""), 16)
                .unwrap_or(0);
            if size == 0 {
                break;
            }
            let mut data = vec![0u8; size];
            stream.read_exact(&mut data).unwrap();
            buf.extend_from_slice(&data);
            let mut crlf = [0u8; 2];
            let _ = stream.read_exact(&mut crlf);
        }
    }
    let head_text = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let path = head_text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("")
        .to_string();
    let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
    (path, head_text, body)
}

fn respond(stream: &mut std::net::TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(resp.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();
}

#[test]
fn generate_path_lease_and_play() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let wav_out = lh_voice::wav::write_wav_16k_mono(&[0i16; 480]);
    let wav_len = wav_out.len();
    let server = std::thread::spawn(move || {
        // 1. health
        let (mut s, _, _) = {
            let (stream, _) = listener.accept().unwrap();
            (stream, String::new(), String::new())
        };
        let (path, _, _) = read_request(&mut s);
        assert_eq!(path, "/v1/health");
        respond(&mut s, "200 OK", "application/json", br#"{"ok":true,"app":"LiteSuite"}"#);
        drop(s);

        // 2. generate: body carries the chunk text; head carries the origin.
        let (mut s, _) = listener.accept().unwrap();
        let (path, head, body) = read_request(&mut s);
        assert_eq!(path, "/v1/tts/generate");
        assert!(body.contains("\"text\":\"Hello.\""), "generate body: {body}");
        assert!(
            head.to_lowercase().contains("x-litesuite-origin: litehands"),
            "origin header marks the caller: {head}"
        );
        respond(&mut s, "200 OK", "audio/wav", &wav_out);
        drop(s);

        // 3+4. the external-speaking lease: true before, false after.
        let (mut s, _) = listener.accept().unwrap();
        let (path, _, body) = read_request(&mut s);
        assert_eq!(path, "/v1/tts/external-speaking");
        assert!(body.contains("\"speaking\":true"), "lease on: {body}");
        respond(&mut s, "200 OK", "application/json", br#"{"ok":true}"#);
        drop(s);

        let (mut s, _) = listener.accept().unwrap();
        let (path, _, body) = read_request(&mut s);
        assert_eq!(path, "/v1/tts/external-speaking");
        assert!(body.contains("\"speaking\":false"), "lease off: {body}");
        respond(&mut s, "200 OK", "application/json", br#"{"ok":true}"#);
    });

    let sink = FakeSink::new();
    let backend = VoiceApiBackend::with_sink(port, sink.clone()).unwrap();
    assert_eq!(backend.dispatch("Hello."), TtsDispatch::Spoken);
    assert_eq!(&*sink.played.lock().unwrap(), &[wav_len], "WAV played once, muted");
    server.join().unwrap();
}

#[test]
fn unhealthy_api_is_unavailable_not_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let (path, _, _) = read_request(&mut s);
        assert_eq!(path, "/v1/health");
        respond(&mut s, "200 OK", "application/json", br#"{"ok":false}"#);
    });
    let backend = VoiceApiBackend::with_sink(port, FakeSink::new()).unwrap();
    assert_eq!(backend.dispatch("Hello."), TtsDispatch::Unavailable);
    server.join().unwrap();
}

#[test]
fn generate_failure_is_refused_uncertain_never_replayed() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let _ = read_request(&mut s); // health
        respond(&mut s, "200 OK", "application/json", br#"{"ok":true,"app":"LiteSuite"}"#);
        drop(s);
        let (mut s, _) = listener.accept().unwrap();
        let _ = read_request(&mut s); // generate
        respond(
            &mut s,
            "503 Service Unavailable",
            "application/json",
            br#"{"error":"TTS server not running"}"#,
        );
    });
    let backend = VoiceApiBackend::with_sink(port, FakeSink::new()).unwrap();
    assert_eq!(backend.dispatch("Hello."), TtsDispatch::RefusedUncertain);
    server.join().unwrap();
}

#[test]
fn connect_refusal_is_unavailable() {
    // Bind, read the port, drop: nothing listens → definite connect refusal.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        drop(l);
        p
    };
    let backend = VoiceApiBackend::with_sink(port, FakeSink::new()).unwrap();
    assert_eq!(backend.dispatch("Hello."), TtsDispatch::Unavailable);
}

#[test]
fn stop_playback_reaches_the_sink_and_blocks_further_dispatch() {
    let sink = FakeSink::new();
    // Port 1 is never touched: the stop flag must short-circuit dispatch.
    let backend = VoiceApiBackend::with_sink(1, sink.clone()).unwrap();
    backend.stop_playback();
    assert_eq!(sink.stops.load(Ordering::SeqCst), 1, "stop reached the sink");
    assert_eq!(backend.dispatch("Hello."), TtsDispatch::RefusedUncertain);
}
/// A stop ends the reply in progress, not speech for good: after
/// new_utterance the backend tries again (here: nothing listens, so the
/// honest answer is Unavailable, not the stuck RefusedUncertain).
#[test]
fn new_utterance_clears_a_stop() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        drop(l);
        p
    };
    let backend = VoiceApiBackend::with_sink(port, FakeSink::new()).unwrap();
    backend.stop_playback();
    assert_eq!(backend.dispatch("Hello."), TtsDispatch::RefusedUncertain);
    backend.new_utterance();
    assert_eq!(backend.dispatch("Hello."), TtsDispatch::Unavailable);
}
