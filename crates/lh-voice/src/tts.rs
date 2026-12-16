//! T4.4 TTS + T4.5's stop half.
//!
//! Architecture decision (Sentinel asked for ":7438"; the box's Voice API
//! has NO silent stop — `priority:"interrupt"` requires non-empty text and
//! would speak it, and there is no /stop route, probed 2026-12-15):
//!
//! - Synthesis goes through what already runs: `POST :7438/v1/tts/generate`
//!   returns WAV bytes from LiteSuite's configured engine (Kokoro).
//! - Playback is LOCAL (cpal), so barge-in can stop it in-process well
//!   inside the 150 ms budget (T4.5).
//! - While playing, the external-speaking lease (`POST
//!   /v1/tts/external-speaking {"speaking":true}`) tells LiteSuite someone
//!   outside is driving the speakers — its own docblock: "A caller with its
//!   own voice needs to declare state, not delegate playback." The lease has
//!   a watchdog backstop; we still send `false` when done.
//! - Standalone (no LiteSuite): Windows SAPI via the `windows` crate.
//!   Stop = `Speak("", SVSFlagsAsync|SVSFPurgeBeforeSpeak)` — the pyttsx3
//!   trick, read from its sapi5 driver on this box.
//!
//! Dispatch semantics port `litesuite_tts.py`: `Unavailable` = definitely
//! not delivered before submission (fallback is safe); `RefusedUncertain` =
//! the request may have landed (NEVER replay locally); `Spoken` = done.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::channel,
};

/// What happened to one dispatched chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtsDispatch {
    /// Synthesized and played (or playback finished).
    Spoken,
    /// The request may have been delivered; do not replay this chunk.
    RefusedUncertain,
    /// Definitely not delivered (service down before submission): a
    /// fallback backend may take over.
    Unavailable,
}

/// One speech output path. `stop_playback` MUST be callable from another
/// thread while `dispatch` is mid-utterance — that is the barge-in path.
/// A stop lasts until the next [`TtsBackend::new_utterance`]: it ends the
/// reply being spoken, not speech for good.
pub trait TtsBackend: Send + Sync {
    fn dispatch(&self, chunk: &str) -> TtsDispatch;
    fn stop_playback(&self);
    fn playing(&self) -> bool;
    /// A new reply starts: clear an earlier stop.
    fn new_utterance(&self) {}
}

// ---------------------------------------------------------------------------
// Text preparation (ports of voice_backend.py clean_for_speech + sentence split)
// ---------------------------------------------------------------------------

/// Strip what should never be read aloud — fenced code, inline backticks,
/// long paths — collapse whitespace, cap length. Port of LiteTUI's
/// `clean_for_speech` (voice_backend.py), regex-free.
pub fn clean_for_speech(text: &str, limit: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("```") {
            // Fenced code: drop through the closing fence (or to end).
            rest = match after.find("```") {
                Some(end) => &after[end + 3..],
                None => "",
            };
            out.push(' ');
            continue;
        }
        if let Some(after) = rest.strip_prefix('`') {
            // Inline code: drop through the closing backtick (Python's sub
            // inserts a space; keep word separation).
            rest = match after.find('`') {
                Some(end) => &after[end + 1..],
                None => "",
            };
            out.push(' ');
            continue;
        }
        let c = match rest.chars().next() {
            Some(c) => c,
            None => break,
        };
        // Drive path: X:\... up to whitespace.
        if c.is_ascii_alphabetic() {
            if let Some(after_colon) = rest.strip_prefix(&c.to_string()) {
                if let Some(after) = after_colon.strip_prefix(':') {
                    if let Some(after) = after.strip_prefix('\\') {
                        let take = after
                            .find(char::is_whitespace)
                            .unwrap_or(after.len());
                        rest = &after[take..];
                        out.push(' ');
                        continue;
                    }
                }
            }
        }
        // Unix-style path: /a/b up to whitespace, only when a second slash
        // appears before the whitespace.
        if c == '/' {
            let take = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let span = &rest[..take];
            if span[1..].contains('/') {
                rest = &rest[take..];
                out.push(' ');
                continue;
            }
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }

    // Collapse whitespace runs to single spaces, trim.
    let mut collapsed = String::with_capacity(out.len());
    let mut in_ws = false;
    for c in out.chars() {
        if c.is_whitespace() {
            if !in_ws {
                collapsed.push(' ');
                in_ws = true;
            }
        } else {
            collapsed.push(c);
            in_ws = false;
        }
    }
    let trimmed = collapsed.trim();
    // Cap on a char boundary.
    if trimmed.chars().count() > limit {
        trimmed.chars().take(limit).collect()
    } else {
        trimmed.to_string()
    }
}

/// Split speech text into sentences (T4.4: "Speech is chunked by sentence").
/// Terminators . ! ? (plus stacked/quoted closers) end a chunk; newlines end
/// chunks too. Punctuation stays attached to its sentence.
pub fn chunk_sentences(text: &str) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        cur.push(c);
        if c == '\n' {
            push_trimmed(&mut chunks, &mut cur);
            continue;
        }
        if matches!(c, '.' | '!' | '?') {
            // Swallow stacked terminators and closing quotes/brackets.
            while let Some(&n) = chars.peek() {
                if matches!(n, '.' | '!' | '?' | '"' | '\'' | ')' | ']') {
                    cur.push(n);
                    chars.next();
                } else {
                    break;
                }
            }
            match chars.peek() {
                None => push_trimmed(&mut chunks, &mut cur),
                Some(&w) if w.is_whitespace() => push_trimmed(&mut chunks, &mut cur),
                _ => {}
            }
        }
    }
    push_trimmed(&mut chunks, &mut cur);
    chunks
}

fn push_trimmed(chunks: &mut Vec<String>, cur: &mut String) {
    let t = cur.trim();
    if !t.is_empty() {
        chunks.push(t.to_string());
    }
    cur.clear();
}

// ---------------------------------------------------------------------------
// Resampling (linear; fine for speech, pure and testable)
// ---------------------------------------------------------------------------

/// Linear-interpolation resample. `to == from` (or empty input) is identity.
pub fn resample_linear(samples: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    if samples.is_empty() || to_rate == 0 || from_rate == to_rate {
        return samples.to_vec();
    }
    let ratio = from_rate as f64 / to_rate as f64;
    let out_len = ((samples.len() as f64) / ratio).round() as usize;
    (0..out_len)
        .map(|i| {
            let src = i as f64 * ratio;
            let i0 = src.floor() as usize;
            let frac = (src - i0 as f64) as f32;
            let a = samples[i0.min(samples.len() - 1)] as f32;
            let b = samples[(i0 + 1).min(samples.len() - 1)] as f32;
            (a + (b - a) * frac).round().clamp(-32768.0, 32767.0) as i16
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Playback sink trait + cpal implementation
// ---------------------------------------------------------------------------

/// Plays WAV bytes to the speakers. Injected into [`VoiceApiBackend`] so
/// tests never touch an audio device (Ryan: hidden test instances stay
/// muted).
pub trait AudioSink: Send + Sync {
    /// Block until the clip finishes or [`AudioSink::stop`] interrupts it.
    fn play_blocking(&self, wav_bytes: &[u8]) -> Result<(), String>;
    fn stop(&self);
    fn playing(&self) -> bool;
}

/// cpal output player: a queue drained by the device callback; `stop`
/// clears the queue and flags the driver, so interruption is prompt.
pub struct CpAlPlayer {
    device: cpal::Device,
    config: cpal::StreamConfig,
    queue: Arc<std::sync::Mutex<std::collections::VecDeque<i16>>>,
    playing: Arc<AtomicBool>,
    stop_requested: Arc<AtomicBool>,
}

impl CpAlPlayer {
    pub fn new() -> Result<Self, String> {
        use cpal::traits::{DeviceTrait, HostTrait};
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no default output device".to_string())?;
        let supported = device
            .default_output_config()
            .map_err(|e| format!("default_output_config: {e}"))?;
        Ok(Self {
            device,
            config: supported.config().clone(),
            queue: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            playing: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
        })
    }

    fn interleave(&self, mono: &[i16]) -> Vec<i16> {
        if self.config.channels <= 1 {
            return mono.to_vec();
        }
        let mut out = Vec::with_capacity(mono.len() * self.config.channels as usize);
        for &s in mono {
            for _ in 0..self.config.channels {
                out.push(s);
            }
        }
        out
    }
}

impl AudioSink for CpAlPlayer {
    fn play_blocking(&self, wav_bytes: &[u8]) -> Result<(), String> {
        use cpal::traits::{DeviceTrait, StreamTrait};
        let wav = crate::wav::read_wav(wav_bytes)?;
        let mono = wav.to_mono();
        let resampled = resample_linear(&mono, wav.sample_rate, self.config.sample_rate);
        let interleaved = self.interleave(&resampled);

        self.stop_requested.store(false, Ordering::SeqCst);
        self.playing.store(true, Ordering::SeqCst);
        {
            let mut q = self.queue.lock().unwrap();
            q.clear();
            q.extend(interleaved);
        }

        let queue = self.queue.clone();
        let stop_requested = self.stop_requested.clone();
        let stream = self
            .device
            .build_output_stream(
                self.config.clone(),
                move |data: &mut [f32], _| {
                    if stop_requested.load(Ordering::SeqCst) {
                        for d in data.iter_mut() {
                            *d = 0.0;
                        }
                        return;
                    }
                    let mut q = queue.lock().unwrap();
                    for d in data.iter_mut() {
                        *d = match q.pop_front() {
                            Some(s) => s as f32 / 32768.0,
                            None => 0.0,
                        };
                    }
                },
                |e| eprintln!("lh-voice playback error: {e}"),
                None,
            )
            .map_err(|e| format!("build_output_stream: {e}"))?;
        stream.play().map_err(|e| format!("playback play: {e}"))?;

        // Driver: wait for the queue to drain or a stop to arrive.
        loop {
            if self.stop_requested.load(Ordering::SeqCst) {
                break;
            }
            if self.queue.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = stream.pause();
        drop(stream);
        self.queue.lock().unwrap().clear();
        self.playing.store(false, Ordering::SeqCst);
        self.stop_requested.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        self.queue.lock().unwrap().clear();
    }

    fn playing(&self) -> bool {
        self.playing.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// LiteSuite Voice API backend (:7438)
// ---------------------------------------------------------------------------

pub const DEFAULT_VOICE_API_PORT: u16 = 7438;
const HEALTH_TTL: std::time::Duration = std::time::Duration::from_secs(2);
const ORIGIN_HEADER: &str = "litehands";

pub struct VoiceApiBackend {
    port: u16,
    client: reqwest::blocking::Client,
    health: std::sync::Mutex<Option<(std::time::Instant, bool)>>,
    sink: Arc<dyn AudioSink>,
    stop_requested: AtomicBool,
}

impl VoiceApiBackend {
    /// Real player (runtime).
    pub fn new() -> Result<Self, String> {
        Self::with_sink(DEFAULT_VOICE_API_PORT, Arc::new(CpAlPlayer::new()?))
            .map_err(Into::into)
    }

    /// Injected port + sink (tests: mock HTTP server, mute fake player).
    pub fn with_sink(port: u16, sink: Arc<dyn AudioSink>) -> Result<Self, String> {
        Ok(Self {
            port,
            client: reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .map_err(|e| format!("reqwest client: {e}"))?,
            health: std::sync::Mutex::new(None),
            sink,
            stop_requested: AtomicBool::new(false),
        })
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Port of litesuite_tts `_available`: health cached 2 s; up means
    /// 200 + `{"ok":true,"app":"LiteSuite"}`.
    fn available(&self) -> bool {
        if let Some((at, up)) = self.health.lock().unwrap().as_ref() {
            if at.elapsed() < HEALTH_TTL {
                return *up;
            }
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_millis(250))
            .build()
            .expect("health client builds");
        let up = client
            .get(format!("{}/v1/health", self.base()))
            .send()
            .ok()
            .and_then(|r| r.json::<serde_json::Value>().ok())
            .map(|v| v.get("ok").and_then(|o| o.as_bool()) == Some(true)
                && v.get("app").and_then(|a| a.as_str()) == Some("LiteSuite"))
            .unwrap_or(false);
        *self.health.lock().unwrap() = Some((std::time::Instant::now(), up));
        up
    }

    /// The external-speaking lease. Errors are ignored on purpose: the API's
    /// watchdog expires a dead caller's lease, and failing to declare must
    /// not break speech.
    fn lease(&self, speaking: bool) {
        let _ = self
            .client
            .post(format!("{}/v1/tts/external-speaking", self.base()))
            .json(&serde_json::json!({ "speaking": speaking }))
            .timeout(std::time::Duration::from_millis(500))
            .send();
    }
}

impl TtsBackend for VoiceApiBackend {
    fn dispatch(&self, chunk: &str) -> TtsDispatch {
        if self.stop_requested.load(Ordering::SeqCst) {
            return TtsDispatch::RefusedUncertain;
        }
        if !self.available() {
            return TtsDispatch::Unavailable;
        }
        let resp = self
            .client
            .post(format!("{}/v1/tts/generate", self.base()))
            .header("X-LiteSuite-Origin", ORIGIN_HEADER)
            .json(&serde_json::json!({ "text": chunk }))
            .send();
        let resp = match resp {
            Ok(r) => r,
            Err(e) if e.is_connect() => {
                // Definite refusal before delivery: fallback is safe.
                *self.health.lock().unwrap() = Some((std::time::Instant::now(), false));
                return TtsDispatch::Unavailable;
            }
            Err(_) => {
                // Sent, then failed/timeout: may have landed. Never replay.
                return TtsDispatch::RefusedUncertain;
            }
        };
        if !resp.status().is_success() {
            return TtsDispatch::RefusedUncertain;
        }
        let wav = match resp.bytes() {
            Ok(b) => b.to_vec(),
            Err(_) => return TtsDispatch::RefusedUncertain,
        };
        self.lease(true);
        let _ = self.sink.play_blocking(&wav);
        self.lease(false);
        if self.stop_requested.load(Ordering::SeqCst) {
            return TtsDispatch::RefusedUncertain;
        }
        TtsDispatch::Spoken
    }

    fn stop_playback(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        self.sink.stop();
    }

    fn playing(&self) -> bool {
        self.sink.playing()
    }

    /// Without this the flag stayed set after the first barge-in and every
    /// later reply was refused: LiteHands went mute for good.
    fn new_utterance(&self) {
        self.stop_requested.store(false, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Windows SAPI fallback (standalone mode)
// ---------------------------------------------------------------------------

/// SAPI's `SpVoice` CLSID (registry: HKCR\SAPI.SPVoice\CLSID, read
/// 2026-12-15 — the windows 0.59 crate does not ship it).
#[cfg(windows)]
const CLSID_SPVOICE: windows::core::GUID =
    windows::core::GUID::from_u128(0x96749377_3391_11d2_9ee3_00c04f797396);

#[cfg(windows)]
const SVS_FLAGS_ASYNC: u32 = 0x1;
/// Speak("", ASYNC|PURGE_BEFORE) stops current speech and clears the queue —
/// the documented SAPI stop trick (pyttsx3's sapi5 driver uses flags 3).
#[cfg(windows)]
const SVS_STOP_PURGE: u32 = 0x1 | 0x2;

#[cfg(windows)]
enum SapiMsg {
    Speak(String, std::sync::mpsc::Sender<()>),
    // No Shutdown variant: the thread's `while let Ok(msg) = rx.recv()`
    // exits when the last SapiBackend (and its Sender) drops.
}

/// NUL-terminated UTF-16 for the COM string params (PCWSTR requires it).
#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// SAPI5 backend behind a thread facade: COM wants one apartment thread,
/// `TtsBackend` wants Send+Sync. The thread owns CoInitialize + ISpVoice;
/// stop works by polling a shared flag between utterances and purging.
#[cfg(windows)]
pub struct SapiBackend {
    tx: std::sync::mpsc::Sender<SapiMsg>,
    stop_requested: Arc<AtomicBool>,
    playing: Arc<AtomicBool>,
}

#[cfg(windows)]
impl SapiBackend {
    pub fn new() -> Result<Self, String> {
        let (tx, rx) = channel::<SapiMsg>();
        let stop_requested = Arc::new(AtomicBool::new(false));
        let playing = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop_requested.clone();
        let playing_for_thread = playing.clone();

        std::thread::Builder::new()
            .name("lh-voice-sapi".into())
            .spawn(move || sapi_thread(rx, stop_for_thread, playing_for_thread))
            .map_err(|e| format!("sapi thread: {e}"))?;
        Ok(Self { tx, stop_requested, playing })
    }
}

#[cfg(windows)]
fn sapi_thread(
    rx: std::sync::mpsc::Receiver<SapiMsg>,
    stop_requested: Arc<AtomicBool>,
    playing: Arc<AtomicBool>,
) {
    use windows::Win32::Media::Speech::ISpVoice;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoInitialize};

    // HRESULT S_OK = 0.
    let hr = unsafe { CoInitialize(None) };
    if hr.is_err() {
        eprintln!("lh-voice: CoInitialize failed: {hr}");
        return;
    }
    let mut voice: Option<ISpVoice> = None;
    while let Ok(msg) = rx.recv() {
        match msg {
            SapiMsg::Speak(text, reply) => {
                if voice.is_none() {
                    match unsafe {
                        CoCreateInstance::<_, ISpVoice>(&CLSID_SPVOICE, None, CLSCTX_INPROC_SERVER)
                    } {
                        Ok(v) => voice = Some(v),
                        Err(e) => {
                            eprintln!("lh-voice: SpVoice create failed: {e}");
                            let _ = reply.send(());
                            continue;
                        }
                    }
                }
                let voice = voice.as_ref().unwrap();
                stop_requested.store(false, Ordering::SeqCst);
                playing.store(true, Ordering::SeqCst);
                let text_wide = wide(&text);
                let _ = unsafe {
                    voice.Speak(
                        windows::core::PCWSTR::from_raw(text_wide.as_ptr()),
                        SVS_FLAGS_ASYNC,
                        None,
                    )
                };
                // Poll until done or stopped (20 ms granularity; 5 min cap).
                for _ in 0..15000 {
                    if stop_requested.load(Ordering::SeqCst) {
                        break;
                    }
                    let mut status = unsafe { std::mem::zeroed() };
                    if unsafe { voice.GetStatus(&mut status, std::ptr::null_mut()) }.is_err() {
                        break;
                    }
                    if status.dwRunningState == 0 {
                        break; // SPVRS_IDLE
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                if stop_requested.load(Ordering::SeqCst) {
                    let empty = wide("");
                    let _ = unsafe {
                        voice.Speak(
                            windows::core::PCWSTR::from_raw(empty.as_ptr()),
                            SVS_STOP_PURGE,
                            None,
                        )
                    };
                }
                playing.store(false, Ordering::SeqCst);
                let _ = reply.send(());
            }
        }
    }
}

#[cfg(windows)]
impl TtsBackend for SapiBackend {
    fn dispatch(&self, chunk: &str) -> TtsDispatch {
        if self.stop_requested.load(Ordering::SeqCst) {
            return TtsDispatch::RefusedUncertain;
        }
        let (reply_tx, reply_rx) = channel();
        match self.tx.send(SapiMsg::Speak(chunk.to_string(), reply_tx)) {
            Ok(()) => {}
            Err(_) => return TtsDispatch::RefusedUncertain, // thread died
        }
        // Block until the utterance finished or was purged by a stop.
        match reply_rx.recv() {
            Ok(()) => TtsDispatch::Spoken,
            Err(_) => TtsDispatch::RefusedUncertain,
        }
    }

    fn stop_playback(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
    }

    fn playing(&self) -> bool {
        self.playing.load(Ordering::SeqCst)
    }

    /// Same trap as the Voice API backend: a stop while nothing played
    /// left `dispatch` refusing everything.
    fn new_utterance(&self) {
        self.stop_requested.store(false, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Backend selection
// ---------------------------------------------------------------------------

/// Pick the runtime backend: LiteSuite's Voice API when it answers health,
/// SAPI standalone otherwise. Runtime-only (touches network/device); tests
/// inject fakes instead.
#[cfg(windows)]
pub fn build_backend() -> Result<Arc<dyn TtsBackend>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_millis(250))
        .build()
        .map_err(|e| e.to_string())?;
    let up = client
        .get(format!("http://127.0.0.1:{DEFAULT_VOICE_API_PORT}/v1/health"))
        .send()
        .ok()
        .and_then(|r| r.json::<serde_json::Value>().ok())
        .map(|v| v.get("ok").and_then(|o| o.as_bool()) == Some(true)
            && v.get("app").and_then(|a| a.as_str()) == Some("LiteSuite"))
        .unwrap_or(false);
    if up {
        Ok(Arc::new(VoiceApiBackend::new()?))
    } else {
        Ok(Arc::new(SapiBackend::new()?))
    }
}

#[cfg(not(windows))]
pub fn build_backend() -> Result<Arc<dyn TtsBackend>, String> {
    Err("lh-voice TTS backends are Windows-only in v1".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_for_speech_strips_code_and_paths() {
        let raw = "run ```python\nimport os\n``` now and `inline` done; see C:\\Users\\x\\y.txt and /a/b/c ok";
        let clean = clean_for_speech(raw, 600);
        assert!(!clean.contains("import os"), "fenced code gone: {clean}");
        assert!(!clean.contains("inline"), "inline code gone: {clean}");
        assert!(!clean.contains("C:\\Users"), "drive path gone: {clean}");
        assert!(!clean.contains("/a/b/c"), "unix path gone: {clean}");
        assert!(clean.contains("run"), "prose kept: {clean}");
    }

    #[test]
    fn clean_for_speech_caps_on_char_boundary() {
        let clean = clean_for_speech(&"é".repeat(900), 600);
        assert_eq!(clean.chars().count(), 600);
    }

    #[test]
    fn clean_for_speech_blank_is_blank() {
        assert_eq!(clean_for_speech("   \n ", 600), "");
    }

    #[test]
    fn chunk_sentences_splits_on_terminators() {
        assert_eq!(
            chunk_sentences("Hello. World! How are you?"),
            vec!["Hello.", "World!", "How are you?"]
        );
        assert_eq!(chunk_sentences("One.\nTwo."), vec!["One.", "Two."]);
        assert_eq!(chunk_sentences("No punctuation here"), vec!["No punctuation here"]);
        assert_eq!(
            chunk_sentences("Wait... what?!",),
            vec!["Wait...", "what?!"]
        );
        assert_eq!(chunk_sentences("\"Quoted end.\" Next."), vec!["\"Quoted end.\"", "Next."]);
    }

    #[test]
    fn resample_identity_and_upsample() {
        let s = vec![0i16, 1000, 2000, 3000];
        assert_eq!(resample_linear(&s, 16000, 16000), s, "identity");
        // 16k -> 32k doubles the length; endpoints preserved.
        let up = resample_linear(&s, 16000, 32000);
        assert_eq!(up.len(), 8);
        assert_eq!(up[0], 0);
        assert_eq!(up[6], 3000);
        // 32k -> 16k halves.
        let down = resample_linear(&up, 32000, 16000);
        assert_eq!(down.len(), 4);
    }

    #[test]
    fn empty_resample_is_safe() {
        assert!(resample_linear(&[], 16000, 48000).is_empty());
    }
}