//! T4.1 verification on recorded-audio fixtures (sub-ws4-voice.md):
//!
//! - `speech_known.wav`: real 16 kHz mono dictation audio, trimmed and
//!   re-padded by `make_fixtures build` so its speech spans are KNOWN by
//!   construction. The known spans below are re-derived with an RMS energy
//!   gate — an instrument independent of the WebRTC VAD under test — so the
//!   ±100 ms proof is not circular.
//! - `silence.wav`: negative case — zero `speech_start` events.
//!
//! No microphone, no playback: the fixtures are read from disk and fed to
//! the detector frame by frame, exactly like the mic path does.

use lh_voice::vad::{FRAME_MS, FRAME_SAMPLES, SpeechDetector, VadMode, VadEvent};
use lh_voice::wav::read_wav;

const HANGOVER_MS: u64 = 300;
const ENERGY_GATE: f64 = 15.0; // same instrument as make_fixtures build

fn fixture(name: &str) -> Vec<i16> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
    let bytes = std::fs::read(format!("{path}{name}")).expect("fixture readable");
    let wav = read_wav(&bytes).expect("fixture is a valid 16 kHz mono WAV");
    assert_eq!(wav.sample_rate, 16000);
    assert_eq!(wav.channels, 1);
    wav.samples
}

/// Energy-gate speech spans: first/last 30 ms frame above the RMS gate.
fn gate_spans(samples: &[i16]) -> (u64, u64) {
    let mut first: Option<u64> = None;
    let mut last: Option<u64> = None;
    for (i, chunk) in samples.chunks(FRAME_SAMPLES).enumerate() {
        let sum: f64 = chunk.iter().map(|&s| (s as f64) * (s as f64)).sum();
        let rms = (sum / chunk.len() as f64).sqrt();
        if rms > ENERGY_GATE {
            if first.is_none() {
                first = Some(i as u64 * FRAME_MS);
            }
            last = Some((i as u64 + 1) * FRAME_MS);
        }
    }
    (
        first.expect("fixture has energized frames"),
        last.expect("fixture has energized frames"),
    )
}

fn run_detector(samples: &[i16]) -> Vec<VadEvent> {
    let mut det = SpeechDetector::new(VadMode::Aggressive, HANGOVER_MS);
    let mut events = Vec::new();
    for chunk in samples.chunks(FRAME_SAMPLES) {
        events.extend(det.process(chunk));
    }
    events.extend(det.flush());
    events
}

#[test]
fn speech_fixture_spans_within_100ms() {
    let samples = fixture("speech_known.wav");
    let (onset, offset) = gate_spans(&samples);
    let events = run_detector(&samples);

    let starts: Vec<u64> = events
        .iter()
        .filter_map(|e| match e {
            VadEvent::SpeechStart { ms } => Some(*ms),
            _ => None,
        })
        .collect();
    let ends: Vec<u64> = events
        .iter()
        .filter_map(|e| match e {
            VadEvent::SpeechEnd { ms } => Some(*ms),
            _ => None,
        })
        .collect();

    assert_eq!(starts.len(), 1, "one utterance: got {events:?}");
    assert_eq!(ends.len(), 1, "one utterance end: got {events:?}");

    let start = starts[0];
    let end = ends[0];
    assert!(
        start as i64 - onset as i64 <= 100 && onset as i64 - start as i64 <= 100,
        "SpeechStart {start} ms vs energy-gate onset {onset} ms (±100 ms)"
    );
    // SpeechEnd = speech stop + hangover, quantized to 30 ms frames; the
    // quiet tail may end a frame or two early. The sub-plan's budget is
    // ±100 ms; measured margin on this fixture is 60 ms (2026-12-15).
    let expected_end = offset + HANGOVER_MS;
    assert!(
        end as i64 - expected_end as i64 <= 100 && expected_end as i64 - end as i64 <= 100,
        "SpeechEnd {end} ms vs offset+hangover {expected_end} ms (±100 ms)"
    );
}

#[test]
fn silence_fixture_yields_zero_speech_starts() {
    let samples = fixture("silence.wav");
    let events = run_detector(&samples);
    assert!(
        events.is_empty(),
        "silence-only WAV must yield zero events, got {events:?}"
    );
}