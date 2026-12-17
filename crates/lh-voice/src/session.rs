//! The voice session: mic frames → VAD → utterance → STT → turn, plus
//! barge-in (T4.5), the spoken "stop" → [`lh_act::safety::Safety::halt`]
//! rule, and typed chat on the same turn path (T4.6).
//!
//! Commands said (or typed) alone: "stop" halts; while halted, "resume" is
//! the only word acted on; "yes" / "no" answer the action waiting in
//! Confirm mode. A halted session keeps listening so it can hear "resume".
//!
//! Speaking goes through [`Speaker`], which the app runs on a thread of its
//! own: a reply blocks while it plays, and the mic must keep being read so
//! barge-in can fire.
//!
//! Threading: `Session` is single-threaded and synchronous — `feed` runs on
//! whatever thread delivers mic frames (WS5 wires the capture loop),
//! `typed_input` on the UI thread. If both can fire concurrently, the caller
//! serializes them (one mutex or one channel); the crate does not hide that.
//!
//! Barge-in budget: frames are classified one 30 ms frame at a time and the
//! stop is synchronous inside `feed`, so TTS stops within one frame of
//! speech onset — 30 ms + call cost, inside the 150 ms requirement.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use lh_act::safety::Safety;
use lh_log::Log;

use crate::modes::{ListenMode, VoiceSettings};
use crate::stt::{self, SttTransport};
use crate::tts::{TtsBackend, TtsDispatch, chunk_sentences, clean_for_speech};
use crate::vad::{FRAME_SAMPLES, SpeechDetector, VadEvent};
use crate::wav;

/// Where a turn came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnSource {
    Voice,
    Typed,
}

/// The turn path: a final transcript (voice) or typed chat text lands here.
/// WS5 wires this to the model; tests record.
pub trait TurnSink: Send + Sync {
    fn submit_turn(&self, text: String, source: TurnSource);
    /// "resume" while halted. The app refuses while the halted task ends.
    fn resume(&self) -> Result<(), String> {
        Err("resume is not wired".to_string())
    }
    /// "yes" / "no" to the action waiting in Confirm mode; an error when
    /// nothing waits.
    fn answer(&self, _yes: bool) -> Result<(), String> {
        Err("nothing is waiting for a yes".to_string())
    }
}

/// Speaks replies. Cheap to clone; safe on any thread.
#[derive(Clone)]
pub struct Speaker {
    log: Arc<Log>,
    safety: Arc<Safety>,
    tts: Arc<dyn TtsBackend>,
}

impl Speaker {
    pub fn new(log: Arc<Log>, safety: Arc<Safety>, tts: Arc<dyn TtsBackend>) -> Self {
        Self { log, safety, tts }
    }

    /// Speak a reply: cleaned, sentence-chunked, dispatched chunk by chunk.
    /// `Unavailable` means the rest falls silent and is logged. A chunk
    /// that was maybe delivered is NEVER replayed (litesuite_tts semantics).
    /// Nothing is said while halted.
    pub fn speak(&self, text: &str) {
        self.say(text, true);
    }

    /// Say a short status line even while halted ("Stopped.").
    pub fn announce(&self, text: &str) {
        self.say(text, false);
    }

    pub fn stop(&self) {
        self.tts.stop_playback();
    }

    fn say(&self, text: &str, quiet_when_halted: bool) {
        let halted = || quiet_when_halted && self.safety.is_halted();
        if halted() {
            return;
        }
        let cleaned = clean_for_speech(text, 600);
        if cleaned.is_empty() {
            return;
        }
        // A barge-in or halt stopped the previous reply, not this one.
        self.tts.new_utterance();
        for chunk in chunk_sentences(&cleaned) {
            if halted() {
                break;
            }
            match self.tts.dispatch(&chunk) {
                TtsDispatch::Spoken => {}
                TtsDispatch::Unavailable => {
                    let _ = self.log.emit(
                        lh_log::Stage::Voice,
                        "tts_unavailable",
                        serde_json::json!({ "chunk_len": chunk.len() }),
                    );
                    break;
                }
                TtsDispatch::RefusedUncertain => break,
            }
        }
    }
}

pub struct Session {
    log: Arc<Log>,
    safety: Arc<Safety>,
    settings: VoiceSettings,
    stt: Arc<dyn SttTransport>,
    tts: Arc<dyn TtsBackend>,
    sink: Arc<dyn TurnSink>,
    ptt_held: Arc<dyn Fn() -> bool + Send + Sync>,
    detector: SpeechDetector,
    /// Samples of the open utterance (from SpeechStart until flush).
    utterance: Vec<i16>,
    /// Samples not yet a full frame (session owns the framing so barge-in
    /// latency is one frame, not one feed chunk).
    pending: Vec<i16>,
    /// Early transcription (idea #4): the take made at a pause, as (the
    /// utterance's length then, the raw text), kept while no voice follows.
    early: Option<(usize, String, u64)>,
    early_tries: u8,
    /// When the last voiced frame was read: speech ended there.
    last_voice: Option<(std::time::Instant, i64)>,
}

/// Early takes per utterance, and the longest clip worth one (opensky
/// docs/fast-voice.md: at most twice, clips of 3 s or less).
const EARLY_TRIES: u8 = 2;
const EARLY_MAX_SAMPLES: usize = 3 * 16_000;

fn detector_for(s: &VoiceSettings) -> SpeechDetector {
    SpeechDetector::new(s.vad_mode, s.end_hangover_ms).with_pause((s.early_stt_ms > 0).then_some(s.early_stt_ms))
}

impl Session {
    pub fn new(
        log: Arc<Log>,
        safety: Arc<Safety>,
        settings: VoiceSettings,
        stt: Arc<dyn SttTransport>,
        tts: Arc<dyn TtsBackend>,
        sink: Arc<dyn TurnSink>,
        ptt_held: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        let detector = detector_for(&settings);
        Self {
            log,
            safety,
            settings,
            stt,
            tts,
            sink,
            ptt_held,
            detector,
            utterance: Vec::new(),
            pending: Vec::new(),
            early: None,
            early_tries: 0,
            last_voice: None,
        }
    }

    /// Use another detector (tests: a deterministic classifier).
    pub fn with_detector(mut self, detector: SpeechDetector) -> Self {
        self.detector = detector;
        self
    }

    pub fn settings(&self) -> &VoiceSettings {
        &self.settings
    }

    pub fn speaker(&self) -> Speaker {
        Speaker::new(self.log.clone(), self.safety.clone(), self.tts.clone())
    }

    pub fn set_mode(&mut self, mode: ListenMode) {
        self.settings.mode = mode;
        // A mode switch resets the detector: PTT frames must not leak into
        // an always-listening utterance (or vice versa).
        self.detector = detector_for(&self.settings);
        self.utterance.clear();
        self.pending.clear();
        self.early = None;
    }

    /// Feed one chunk of 16 kHz mono mic samples. While halted it still
    /// listens, for "resume" (see [`Session::on_text`]).
    pub fn feed(&mut self, samples: &[i16]) {
        // PTT gating (T4.2): in Ptt mode the mic only collects while held;
        // releasing mid-utterance closes it.
        if self.settings.mode == ListenMode::Ptt && !(self.ptt_held)() {
            if self.detector.is_in_speech() {
                self.finalize_utterance();
            }
            self.detector = detector_for(&self.settings);
            self.utterance.clear();
            self.pending.clear();
            self.early = None;
            return;
        }

        self.pending.extend_from_slice(samples);
        while self.pending.len() >= FRAME_SAMPLES {
            let frame: Vec<i16> = self.pending.drain(..FRAME_SAMPLES).collect();
            let was_in_speech = self.detector.is_in_speech();
            let events = self.detector.process(&frame);

            // Buffer the frame when it is (part of) an utterance: started
            // here, already open, or still open after this frame.
            let started_here = events
                .iter()
                .any(|e| matches!(e, VadEvent::SpeechStart { .. }));
            if was_in_speech || self.detector.is_in_speech() || started_here {
                self.utterance.extend_from_slice(&frame);
            }
            // A voiced frame: speech goes on (or starts) here. An early take
            // made at a pause no longer covers the utterance.
            if self.detector.is_in_speech() && self.detector.silence_ms() == 0 {
                self.last_voice = Some((std::time::Instant::now(), lh_log::unix_now_millis()));
                if let Some((len, _, _)) = self.early.take() {
                    let _ = self.log.emit(
                        lh_log::Stage::Voice,
                        "stt_early_dropped",
                        serde_json::json!({ "reason": "speech resumed", "take_ms": len as u64 * 1000 / 16_000 }),
                    );
                }
            }

            for ev in events {
                match ev {
                    VadEvent::Pause { .. } => self.try_early(),
                    VadEvent::SpeechStart { .. } => {
                        self.early = None;
                        self.early_tries = 0;
                        let _ = self.log.speech_start();
                        // T4.5 barge-in: user speech during TTS stops it
                        // within one frame (30 ms), logs barge_in, and the
                        // open utterance becomes the new turn.
                        if self.tts.playing() && self.settings.barge_in {
                            let _ = self.log.barge_in();
                            self.tts.stop_playback();
                        }
                    }
                    VadEvent::SpeechEnd { .. } => self.finalize_utterance(),
                }
            }
        }
        // Leftover partial stays in `pending` for the next feed.
    }

    /// End of stream (device stopped, task finished): close an open
    /// utterance so the last words are not dropped.
    pub fn flush_stream(&mut self) {
        // Pad the partial frame so the detector sees whole frames.
        if !self.pending.is_empty() {
            let take = self.pending.len();
            self.pending.resize(FRAME_SAMPLES, 0);
            let frame: Vec<i16> = self.pending.drain(..).collect();
            let was_in_speech = self.detector.is_in_speech();
            let events = self.detector.process(&frame);
            if was_in_speech || self.detector.is_in_speech() {
                // Only the real samples, not the zero padding.
                self.utterance.extend_from_slice(&frame[..take]);
            }
            for ev in events {
                if matches!(ev, VadEvent::SpeechEnd { .. }) {
                    self.finalize_utterance();
                }
            }
        }
        for ev in self.detector.flush() {
            if matches!(ev, VadEvent::SpeechEnd { .. }) {
                self.finalize_utterance();
            }
        }
    }

    /// T4.6 typed chat: the same turn path as a final transcript. The
    /// spoken-"stop" rule applies here too (same `on_text`).
    pub fn typed_input(&mut self, text: &str) {
        self.on_text(text.to_string(), TurnSource::Typed);
    }

    /// Speak a reply on this thread. The app uses [`Session::speaker`] on
    /// a thread of its own instead, so the mic keeps being read.
    pub fn speak_reply(&mut self, text: &str) {
        self.speaker().speak(text);
    }

    // -- internals ----------------------------------------------------------

    /// Idea #4: the utterance went quiet for the pause time; transcribe it
    /// now, so that if it ends here the text is ready when the hangover is
    /// over. Short clips only, at most [`EARLY_TRIES`] an utterance.
    fn try_early(&mut self) {
        if self.early.is_some()
            || self.early_tries >= EARLY_TRIES
            || self.utterance.len() > EARLY_MAX_SAMPLES
            || stt::is_silent(&self.utterance)
        {
            return;
        }
        self.early_tries += 1;
        let started = std::time::Instant::now();
        let wav_bytes = wav::write_wav_16k_mono(&self.utterance);
        match self.stt.transcribe_wav(&wav_bytes) {
            Ok(text) => {
                let ms = started.elapsed().as_millis() as u64;
                let _ = self.log.emit(
                    lh_log::Stage::Voice,
                    "stt_early",
                    serde_json::json!({ "stt_ms": ms, "clip_ms": self.utterance.len() as u64 * 1000 / 16_000, "try": self.early_tries }),
                );
                self.early = Some((self.utterance.len(), text, ms));
            }
            Err(e) => {
                let _ = self.log.emit(lh_log::Stage::Voice, "stt_failed", serde_json::json!({ "error": e, "early": true }));
            }
        }
    }

    /// Close the open utterance: silence gate → STT (or the early take) →
    /// hallucination filter → wake phrase → `speech_end` log → turn (or halt).
    fn finalize_utterance(&mut self) {
        let utterance = std::mem::take(&mut self.utterance);
        let early = self.early.take();
        self.early_tries = 0;
        if utterance.is_empty() {
            return;
        }
        // Silence gate BEFORE the STT call (stt_backend.py lesson: whisper
        // hallucinates "You" on silent/ultra-short clips).
        if stt::is_silent(&utterance) {
            return;
        }
        let started = std::time::Instant::now();
        let (raw, stt_ms, early_used) = match early {
            // Nothing voiced since the take: its text is the utterance's.
            Some((_, text, ms)) => (text, ms, true),
            None => {
                let wav_bytes = wav::write_wav_16k_mono(&utterance);
                match self.stt.transcribe_wav(&wav_bytes) {
                    Ok(t) => (t, started.elapsed().as_millis() as u64, false),
                    Err(e) => {
                        // A failed take is reported, not retried silently.
                        let _ = self.log.emit(
                            lh_log::Stage::Voice,
                            "stt_failed",
                            serde_json::json!({ "error": e }),
                        );
                        return;
                    }
                }
            }
        };
        // Stage boundary for idea #4's measure: speech ended at the last
        // voiced frame; the text is ready now.
        let _ = self.log.emit(
            lh_log::Stage::Voice,
            "utterance",
            serde_json::json!({
                "clip_ms": utterance.len() as u64 * 1000 / 16_000,
                "stt_ms": stt_ms,
                "early": early_used,
                "voice_end_unix_ms": self.last_voice.map(|v| v.1),
                "since_voice_end_ms": self.last_voice.map(|v| v.0.elapsed().as_millis() as u64),
            }),
        );
        let text = stt::filter_hallucination(&raw);
        if text.is_empty() {
            return;
        }
        let _ = self.log.speech_end(&text);
        if !self.settings.wake_phrase_matches(&text) {
            return; // heard, but not addressed to us
        }
        self.on_text(text, TurnSource::Voice);
    }

    /// The shared turn path. A command word said alone (whitespace,
    /// punctuation and case ignored; "stop, please" is a request, not the
    /// word): "stop" halts; while halted only "resume" is acted on; "yes" /
    /// "no" answer the waiting action. Anything else is a turn.
    fn on_text(&mut self, text: String, source: TurnSource) {
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return;
        }
        let word: String = cleaned
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase();
        if self.safety.is_halted() {
            if word == "resume" {
                if let Err(e) = self.sink.resume() {
                    let _ = self.log.emit(lh_log::Stage::Voice, "resume_refused", serde_json::json!({ "error": e }));
                }
            }
            return;
        }
        if word == "stop" {
            // Silence the reply first, then halt: the halt's own hooks say
            // "Stopped", and a stop after them would cut that off.
            self.tts.stop_playback();
            let _ = self.safety.halt("spoken stop");
            return;
        }
        if word == "yes" || word == "no" {
            if let Err(e) = self.sink.answer(word == "yes") {
                let _ = self.log.emit(lh_log::Stage::Voice, "answer_unused", serde_json::json!({ "error": e }));
            }
            return;
        }
        self.sink.submit_turn(cleaned.to_string(), source);
    }
}

/// Convenience: a ptt_held closure that is always false (Always mode never
/// consults it; Ptt-mode tests inject their own).
pub fn ptt_never() -> Arc<dyn Fn() -> bool + Send + Sync> {
    Arc::new(|| false)
}

/// Convenience: a shared mutable PTT state for tests and the WS5 hotkey
/// adapter — the hook thread stores press/release, the session thread reads.
pub struct PttState {
    held: AtomicBool,
}

impl PttState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { held: AtomicBool::new(false) })
    }
    pub fn press(&self) {
        self.held.store(true, Ordering::SeqCst);
    }
    pub fn release(&self) {
        self.held.store(false, Ordering::SeqCst);
    }
    /// Consumes an Arc handle and returns a 'static query closure (the
    /// caller keeps its own handle via clone; the hook thread and the
    /// session thread share the state through the Arc).
    pub fn as_query(this: Arc<Self>) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let me = this.clone();
        Arc::new(move || me.held.load(Ordering::SeqCst))
    }
}

impl Default for PttState {
    fn default() -> Self {
        Self { held: AtomicBool::new(false) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ptt_state_flips() {
        let s = PttState::new();
        let q = PttState::as_query(s.clone());
        assert!(!q());
        s.press();
        assert!(q());
        s.release();
        assert!(!q());
    }
}