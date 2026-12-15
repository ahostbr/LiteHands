//! lh-voice — microphone in, transcript and speech out (T1466 WS4,
//! sub-ws4-voice.md).
//!
//! - [`capture`]: mic behind a trait; tests use a recorded WAV stream, never
//!   the real microphone (Sentinel WS4 rule).
//! - [`vad`]: WebRTC VAD frames + the utterance state machine.
//! - [`wav`]: 16 kHz mono s16le reading/writing (fixtures + STT upload).
//! - [`modes`]: always-listening ↔ push-to-talk, wake phrase.
//! - [`stt`]: whisper.cpp HTTP client (:8080) + silence gate + hallucination
//!   filter (ports of LiteTUI's stt_backend.py).
//! - [`tts`]: LiteSuite Voice API synthesis (:7438) + local playback +
//!   SAPI standalone fallback; sentence chunking; the external-speaking
//!   lease while playing.
//! - [`session`]: the turn path — barge-in, spoken "stop" → lh-act halt,
//!   typed chat on the same path.
//!
//! Everything logs through lh-log (stage `voice`): speech_start,
//! speech_end, barge_in, halt (via lh-act), plus stt_failed /
//! tts_unavailable.

pub mod capture;
pub mod modes;
pub mod session;
pub mod stt;
pub mod tts;
pub mod vad;
pub mod wav;