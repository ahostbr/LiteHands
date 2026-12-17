//! T4.1 speech detection: WebRTC VAD frames + a start/end state machine.
//!
//! The WebRTC VAD answers per 30 ms frame; the product needs *utterances*.
//! This module is the pure state machine on top: it consumes sample streams
//! (no threads, no I/O) and emits `SpeechStart` / `SpeechEnd` with millisecond
//! positions. The session layer owns what happens next (buffer, STT, turn).
//!
//! Hangover: `SpeechEnd` fires only after `end_hangover_ms` of continuous
//! non-speech, so inter-word pauses inside one utterance do not split it.

/// One utterance-boundary event, positioned in the stream's milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VadEvent {
    SpeechStart { ms: u64 },
    /// The utterance has been quiet for the pause time (shorter than the
    /// hangover): early enough to start transcribing it, in case it ends
    /// here. Once per silence run; speech resuming cancels nothing here,
    /// the session drops its early take (idea #4, early transcription).
    Pause { ms: u64 },
    SpeechEnd { ms: u64 },
}

/// Aggressiveness mirror (webrtc-vad's enum is not Copy/Debug-friendly and
/// belongs to the FFI crate; settings carry ours).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VadMode {
    Quality,
    LowBitrate,
    #[default]
    Aggressive,
    VeryAggressive,
}

impl VadMode {
    fn inner(self) -> webrtc_vad::VadMode {
        match self {
            VadMode::Quality => webrtc_vad::VadMode::Quality,
            VadMode::LowBitrate => webrtc_vad::VadMode::LowBitrate,
            VadMode::Aggressive => webrtc_vad::VadMode::Aggressive,
            VadMode::VeryAggressive => webrtc_vad::VadMode::VeryAggressive,
        }
    }
}

/// Frame length: WebRTC VAD accepts 10/20/30 ms frames. 30 ms is the cheapest
/// per-frame overhead and fine-grained enough for the ±100 ms fixture proof.
pub const FRAME_MS: u64 = 30;
/// Samples per frame at 16 kHz.
pub const FRAME_SAMPLES: usize = 480;

/// Per-frame voice verdict. Injectable so the state machine is testable
/// without depending on the WebRTC GMM's opinion of synthetic audio.
///
/// Not `Send`: the WebRTC handle is a raw pointer, and the detector is meant
/// to live on one thread (the WS5 app loop owns the threading around it).
pub trait FrameClassifier {
    /// `frame` must be exactly [`FRAME_SAMPLES`] s16 samples (30 ms @ 16 kHz).
    fn is_voice(&mut self, frame: &[i16]) -> Result<bool, ()>;
}

/// The WebRTC VAD itself: 16 kHz, configurable aggressiveness.
pub struct WebRtcClassifier {
    vad: webrtc_vad::Vad,
}

impl WebRtcClassifier {
    pub fn new(mode: VadMode) -> Self {
        Self {
            vad: webrtc_vad::Vad::new_with_rate_and_mode(
                webrtc_vad::SampleRate::Rate16kHz,
                mode.inner(),
            ),
        }
    }
}

impl FrameClassifier for WebRtcClassifier {
    fn is_voice(&mut self, frame: &[i16]) -> Result<bool, ()> {
        self.vad.is_voice_segment(frame)
    }
}

pub struct SpeechDetector {
    classifier: Box<dyn FrameClassifier>,
    /// Position of the next sample in the stream, milliseconds.
    position_ms: u64,
    /// Samples buffered toward the next frame boundary.
    pending: Vec<i16>,
    in_speech: bool,
    /// Continuous non-speech so far inside the current utterance (ms).
    silence_run_ms: u64,
    /// SpeechEnd fires after this much continuous silence (ms).
    end_hangover_ms: u64,
    /// Pause fires after this much (None: never).
    pause_ms: Option<u64>,
    /// Pause already fired in this silence run.
    paused: bool,
}

impl SpeechDetector {
    pub fn new(mode: VadMode, end_hangover_ms: u64) -> Self {
        Self::with_classifier(Box::new(WebRtcClassifier::new(mode)), end_hangover_ms)
    }

    /// Injectable-classifier constructor (state-machine tests use it).
    pub fn with_classifier(classifier: Box<dyn FrameClassifier>, end_hangover_ms: u64) -> Self {
        Self {
            classifier,
            position_ms: 0,
            pending: Vec::with_capacity(FRAME_SAMPLES),
            in_speech: false,
            silence_run_ms: 0,
            end_hangover_ms,
            pause_ms: None,
            paused: false,
        }
    }

    /// Also emit [`VadEvent::Pause`] after `pause_ms` of silence inside an
    /// utterance (only when shorter than the hangover).
    pub fn with_pause(mut self, pause_ms: Option<u64>) -> Self {
        self.pause_ms = pause_ms.filter(|&p| p > 0 && p < self.end_hangover_ms);
        self
    }

    pub fn is_in_speech(&self) -> bool {
        self.in_speech
    }

    /// Continuous non-speech so far inside the current utterance (ms): 0
    /// right after a voiced frame.
    pub fn silence_ms(&self) -> u64 {
        self.silence_run_ms
    }

    /// Feed samples (any chunking); returns the boundary events they caused.
    /// Call [`SpeechDetector::flush`] at stream end to close an open utterance.
    pub fn process(&mut self, samples: &[i16]) -> Vec<VadEvent> {
        let mut events = Vec::new();
        let mut chunk = samples;
        loop {
            let need = FRAME_SAMPLES - self.pending.len();
            if chunk.len() < need {
                self.pending.extend_from_slice(chunk);
                break;
            }
            self.pending.extend_from_slice(&chunk[..need]);
            chunk = &chunk[need..];

            // A full frame: ask the classifier.
            let frame: &[i16] = &self.pending[..FRAME_SAMPLES];
            let voice = self.classifier.is_voice(frame).unwrap_or(false);
            self.pending.clear();
            self.position_ms += FRAME_MS;

            if voice {
                if !self.in_speech {
                    self.in_speech = true;
                    self.silence_run_ms = 0;
                    events.push(VadEvent::SpeechStart {
                        ms: self.position_ms.saturating_sub(FRAME_MS),
                    });
                }
                self.silence_run_ms = 0;
                self.paused = false;
            } else if self.in_speech {
                self.silence_run_ms += FRAME_MS;
                if self.silence_run_ms >= self.end_hangover_ms {
                    self.in_speech = false;
                    self.silence_run_ms = 0;
                    self.paused = false;
                    events.push(VadEvent::SpeechEnd { ms: self.position_ms });
                } else if self.pause_ms.is_some_and(|p| self.silence_run_ms >= p) && !self.paused {
                    self.paused = true;
                    events.push(VadEvent::Pause { ms: self.position_ms });
                }
            }
        }
        events
    }

    /// Close an utterance that is still open when the stream ends.
    pub fn flush(&mut self) -> Vec<VadEvent> {
        if self.in_speech {
            self.in_speech = false;
            self.silence_run_ms = 0;
            return vec![VadEvent::SpeechEnd { ms: self.position_ms }];
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// State-machine tests use a deterministic pattern classifier: a frame is
    /// "voice" iff its first sample exceeds 1000. The WebRTC GMM's opinion of
    /// synthetic audio has no place here — it gets the real fixture instead
    /// (tests/vad_fixture_test.rs).
    struct PatternClassifier;

    impl FrameClassifier for PatternClassifier {
        fn is_voice(&mut self, frame: &[i16]) -> Result<bool, ()> {
            Ok(frame[0] > 1000)
        }
    }

    fn pattern_detector(hangover_ms: u64) -> SpeechDetector {
        SpeechDetector::with_classifier(Box::new(PatternClassifier), hangover_ms)
    }

    fn voice_frame(seed: u32) -> Vec<i16> {
        let mut f = vec![0i16; FRAME_SAMPLES];
        f[0] = 20_000 + seed as i16;
        f
    }

    fn silence_frame() -> Vec<i16> {
        vec![0i16; FRAME_SAMPLES]
    }

    #[test]
    fn silence_never_starts_speech() {
        let mut det = pattern_detector(300);
        for _ in 0..30 {
            let events = det.process(&silence_frame());
            assert!(events.is_empty(), "silence must not produce events");
        }
        assert!(!det.is_in_speech());
        assert!(det.flush().is_empty());
    }

    #[test]
    fn start_end_positions_with_hangover() {
        let mut det = pattern_detector(90);
        // 3 frames silence: nothing.
        for _ in 0..3 {
            assert!(det.process(&silence_frame()).is_empty());
        }
        // One voice frame: SpeechStart at 90 ms (frame 4 ends at 120, starts
        // at 90).
        let ev = det.process(&voice_frame(1));
        assert_eq!(ev, vec![VadEvent::SpeechStart { ms: 90 }]);

        // Two voice frames: no new events (already in speech).
        assert!(det.process(&voice_frame(2)).is_empty());
        assert!(det.process(&voice_frame(3)).is_empty());

        // Silence with 90 ms hangover: runs 30, 60, then 90 >= 90 -> End.
        // Frames: voice are 4,5,6; silent are 7,8,9 -> end at 9*30 = 270 ms.
        assert!(det.process(&silence_frame()).is_empty());
        assert!(det.process(&silence_frame()).is_empty());
        let ev = det.process(&silence_frame());
        assert_eq!(ev, vec![VadEvent::SpeechEnd { ms: 270 }]);
        assert!(!det.is_in_speech());
    }

    #[test]
    fn short_pause_does_not_split_utterance() {
        let mut det = pattern_detector(120);
        assert!(matches!(
            det.process(&voice_frame(1))[0],
            VadEvent::SpeechStart { .. }
        ));
        // Two silent frames = 60 ms < 120 ms hangover: still one utterance.
        assert!(det.process(&silence_frame()).is_empty());
        assert!(det.process(&silence_frame()).is_empty());
        assert!(det.is_in_speech());
        // Voice again: still no second start.
        assert!(det.process(&voice_frame(2)).is_empty());
        // Flush closes it.
        assert_eq!(det.flush(), vec![VadEvent::SpeechEnd { ms: det.position_ms }]);
    }

    #[test]
    fn a_pause_fires_once_per_silence_run_before_the_end() {
        let mut det = pattern_detector(300).with_pause(Some(150));
        assert!(matches!(det.process(&voice_frame(1))[0], VadEvent::SpeechStart { .. }));
        let mut seen = Vec::new();
        // 4 silent frames = 120 ms: nothing; the 5th (150 ms) pauses.
        for _ in 0..5 {
            seen.extend(det.process(&silence_frame()));
        }
        assert_eq!(seen, vec![VadEvent::Pause { ms: 180 }]);
        assert_eq!(det.silence_ms(), 150);
        // Speech resumes: the next silence run may pause again.
        assert!(det.process(&voice_frame(2)).is_empty());
        assert_eq!(det.silence_ms(), 0);
        let mut later = Vec::new();
        for _ in 0..10 {
            later.extend(det.process(&silence_frame()));
        }
        assert!(matches!(later[..], [VadEvent::Pause { .. }, VadEvent::SpeechEnd { .. }]), "{later:?}");
        // A pause at or past the hangover is ignored.
        let mut no = pattern_detector(90).with_pause(Some(120));
        no.process(&voice_frame(1));
        let evs: Vec<_> = (0..3).flat_map(|_| no.process(&silence_frame())).collect();
        assert!(matches!(evs[..], [VadEvent::SpeechEnd { .. }]), "{evs:?}");
    }

    #[test]
    fn partial_frames_are_buffered_across_calls() {
        let mut det = pattern_detector(90);
        // Feed 100-sample chunks: only whole 480-sample frames may fire.
        let mut all = Vec::new();
        for i in 0..10 {
            all.extend(voice_frame(i));
        }
        let mut events = Vec::new();
        for chunk in all.chunks(100) {
            events.extend(det.process(chunk));
        }
        // 4800 samples = 10 frames; every frame is voice -> one start.
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], VadEvent::SpeechStart { ms: 0 }));
        // Flush closes the utterance.
        assert_eq!(det.flush().len(), 1);
    }

    #[test]
    fn webrtc_classifier_reads_real_silence_as_not_voice() {
        // The classifier half on genuine near-digital silence: this is the
        // negative side of the fixture proof, without needing the fixture.
        let mut vad = WebRtcClassifier::new(VadMode::Aggressive);
        let frame = vec![3i16; FRAME_SAMPLES];
        assert_eq!(vad.is_voice(&frame), Ok(false));
    }
}