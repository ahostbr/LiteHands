//! T4.3 STT: the whisper.cpp HTTP server on 127.0.0.1:8080 (Sentinel:
//! "STT through what already runs on this box ... never a new model load").
//!
//! Protocol (probed 2026-12-15, official whisper.cpp server):
//! `POST /inference`, multipart/form-data — `file` (WAV), `temperature`,
//! `response_format=json`; the reply is `{"text": "..."}`.
//!
//! The silence gate and hallucination filter are ports of LiteTUI's
//! `stt_backend.py` (measured 2026-09-18: base whisper prints "You" on
//! silent clips; a quiet take once injected phantom text into the box).

/// Default whisper.cpp server (this box). Override with [`WhisperCpp::with_base`].
pub const DEFAULT_STT_BASE: &str = "http://127.0.0.1:8080";

/// RMS below which a 30 ms frame counts as silence (same instrument scale
/// as the fixture energy gate; room tone measured <= 6, speech >= 19).
pub const SILENCE_RMS: f64 = 20.0;

pub trait SttTransport: Send + Sync {
    /// Transcribe one utterance (a complete 16 kHz mono WAV). Blocking;
    /// the session calls it off the hot path. `Ok("")` = no real content.
    fn transcribe_wav(&self, wav_bytes: &[u8]) -> Result<String, String>;
}

pub struct WhisperCpp {
    base_url: String,
    client: reqwest::blocking::Client,
}

impl WhisperCpp {
    pub fn new() -> Self {
        Self::with_base(DEFAULT_STT_BASE)
    }

    pub fn with_base(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            client: reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("reqwest client builds"),
        }
    }
}

impl Default for WhisperCpp {
    fn default() -> Self {
        Self::new()
    }
}

impl SttTransport for WhisperCpp {
    fn transcribe_wav(&self, wav_bytes: &[u8]) -> Result<String, String> {
        let part = reqwest::blocking::multipart::Part::bytes(wav_bytes.to_vec())
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .map_err(|e| format!("multipart part: {e}"))?;
        let form = reqwest::blocking::multipart::Form::new()
            .part("file", part)
            .text("temperature", "0")
            .text("response_format", "json");

        let url = format!("{}/inference", self.base_url.trim_end_matches('/'));
        let resp = self
            .client
            .post(&url)
            .multipart(form)
            .send()
            .map_err(|e| format!("stt {url}: {e}"))?;
        let status = resp.status();
        let body = resp.text().map_err(|e| format!("stt body: {e}"))?;
        if !status.is_success() {
            return Err(format!("stt HTTP {status}: {}", body.trim()));
        }
        let json: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| format!("stt json: {e}"))?;
        Ok(json
            .get("text")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .trim()
            .to_string())
    }
}

/// Silence gate: every 30 ms frame below [`SILENCE_RMS`] RMS means "no
/// speech" — skip whisper entirely rather than risk a hallucinated "You".
pub fn is_silent(samples: &[i16]) -> bool {
    if samples.is_empty() {
        return true;
    }
    const FRAME: usize = 480;
    let mut any_loud = false;
    for chunk in samples.chunks(FRAME) {
        let sum: f64 = chunk.iter().map(|&s| (s as f64) * (s as f64)).sum();
        let rms = (sum / chunk.len() as f64).sqrt();
        if rms > SILENCE_RMS {
            any_loud = true;
            break;
        }
    }
    !any_loud
}

/// Whisper's stock output on silent/contentless audio — the exact closed set
/// LiteTUI measured (stt_backend.py `_HALLUCINATIONS`, 2026-09-18).
const HALLUCINATIONS: &[&str] = &[
    "you",
    "thank you",
    "thanks for watching",
    "thanks for watching!",
    "bye",
    "bye.",
    "so",
    ".",
    "",
];

/// Drop a hallucinated transcript; anything else passes through trimmed.
pub fn filter_hallucination(text: &str) -> String {
    let trimmed = text.trim();
    let lowered = trimmed.to_lowercase();
    let normalized = lowered.trim_matches(|c: char| " .!?, ".contains(c));
    if HALLUCINATIONS.contains(&lowered.as_str())
        || HALLUCINATIONS.contains(&normalized)
    {
        String::new()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hallucination_filter_drops_the_measured_set() {
        assert_eq!(filter_hallucination("You"), "");
        assert_eq!(filter_hallucination("thank you."), "");
        assert_eq!(filter_hallucination("  BYE "), "");
        assert_eq!(filter_hallucination("."), "");
        assert_eq!(filter_hallucination(""), "");
        assert_eq!(filter_hallucination("open explorer"), "open explorer");
        assert_eq!(filter_hallucination("  So what is it? "), "So what is it?");
    }

    #[test]
    fn silence_gate_splits_room_tone_from_speech() {
        // Room-tone scale (measured <= 6) reads silent; speech scale (>= 19) does not.
        let room_tone: Vec<i16> = (0..4800).map(|i| ((i % 12) as i16) - 6).collect();
        assert!(is_silent(&room_tone));
        let mut speech = room_tone.clone();
        for s in speech.iter_mut().take(480) {
            *s = (*s as i32 * 40) as i16; // push the first frame loud
        }
        assert!(!is_silent(&speech));
        assert!(is_silent(&[]), "empty is silent");
    }

    /// Read one complete HTTP request (head + body) off the wire. Handles
    /// what hyper actually sends: lowercase header names, Content-Length or
    /// chunked body. Returns (request_text, body_text).
    fn read_full_request(stream: &mut std::net::TcpStream) -> (String, String) {
        use std::io::Read;
        let mut buf: Vec<u8> = Vec::new();
        // Head, up to and including the blank line.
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
        let head_end = buf.len(); // includes the terminating \r\n\r\n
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
            // Chunk sizes arrive as hex lines; read them one at a time.
            loop {
                // Read the size line (up to \n).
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
                // Trailing CRLF after the chunk data.
                let mut crlf = [0u8; 2];
                let _ = stream.read_exact(&mut crlf);
            }
        }
        let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
        (String::from_utf8_lossy(&buf).to_string(), body)
    }

    /// Wire-contract test against a local mock: no dependency on the real
    /// :8080 server, no model load. The mock asserts the multipart shape the
    /// whisper.cpp server expects and answers with canned JSON.
    #[test]
    fn whisper_client_speaks_the_documented_wire_shape() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (request, body) = read_full_request(&mut stream);

            // The contract: multipart with our file + the two text fields.
            assert!(
                request.starts_with("POST /inference HTTP/1.1"),
                "route: {}",
                &request[..request.len().min(200)]
            );
            assert!(
                request.to_lowercase().contains("content-type: multipart/form-data;"),
                "multipart content type"
            );
            assert!(body.contains("name=\"file\""), "file field in body: {body}");
            assert!(body.contains("filename=\"audio.wav\""), "file name");
            assert!(body.contains("name=\"temperature\""), "temperature field");
            assert!(body.contains("name=\"response_format\""), "response_format field");

            let response_body = r#"{"text":"open explorer","transcription":[]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let client = WhisperCpp::with_base(format!("http://127.0.0.1:{port}"));
        let wav = crate::wav::write_wav_16k_mono(&[0i16; 480]);
        let text = client.transcribe_wav(&wav).unwrap();
        assert_eq!(text, "open explorer");
        server.join().unwrap();
    }

    #[test]
    fn whisper_client_surfaces_http_errors() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // Read the request fully first: closing over an unread request
            // resets the client mid-write and hides the real status.
            let _ = read_full_request(&mut stream);
            let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 11\r\nConnection: close\r\n\r\nboom boom b";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });
        let client = WhisperCpp::with_base(format!("http://127.0.0.1:{port}"));
        let err = client
            .transcribe_wav(&crate::wav::write_wav_16k_mono(&[0; 160]))
            .unwrap_err();
        assert!(err.contains("500"), "error carries status: {err}");
        server.join().unwrap();
    }
}