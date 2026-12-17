//! T4.2/T4.5/T4.6 verification at the session level (sub-ws4-voice.md):
//!
//! - barge-in: speech during TTS stops it, logs `barge_in`, and the stop
//!   lands within 5 frames (150 ms at 30 ms/frame) of speech onset;
//! - the spoken word "stop" alone calls lh-act's idempotent halt;
//! - typed chat goes down the same turn path;
//! - PTT gating and the wake-phrase gate.
//!
//! Test safety (Sentinel WS4 rules): every mic sample comes from the
//! committed recorded fixtures; nothing opens a real microphone; nothing
//! plays sound (the TTS fake records, never speaks); every temp log dir is
//! removed at the end of its test.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use lh_act::safety::Safety;
use lh_log::Log;
use lh_voice::modes::{ListenMode, PttKey, VoiceSettings};
use lh_voice::session::{PttState, Session, TurnSink, TurnSource, ptt_never};
use lh_voice::stt::SttTransport;
use lh_voice::tts::{TtsBackend, TtsDispatch};
use lh_voice::wav::read_wav;

// ---------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------

struct FakeStt {
    response: Arc<std::sync::Mutex<String>>,
    calls: AtomicUsize,
}

impl FakeStt {
    fn new(response: &str) -> Arc<Self> {
        Arc::new(Self {
            response: Arc::new(std::sync::Mutex::new(response.to_string())),
            calls: AtomicUsize::new(0),
        })
    }
}

impl SttTransport for FakeStt {
    fn transcribe_wav(&self, wav_bytes: &[u8]) -> Result<String, String> {
        assert!(!wav_bytes.is_empty(), "STT got an empty wav");
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.response.lock().unwrap().clone())
    }
}

struct FakeTts {
    dispatches: Arc<std::sync::Mutex<Vec<String>>>,
    playing: std::sync::atomic::AtomicBool,
    /// Frame counter the test advances; the stop records it (frame-granular
    /// barge-in latency proof: 1 frame = 30 ms).
    frame: Arc<AtomicUsize>,
    stop_frame: AtomicUsize,
    stop_count: AtomicUsize,
    /// Like the real backends: a stop refuses dispatch until new_utterance.
    stopped: std::sync::atomic::AtomicBool,
}

impl FakeTts {
    fn new(playing: bool) -> Arc<Self> {
        Arc::new(Self {
            dispatches: Arc::new(std::sync::Mutex::new(Vec::new())),
            playing: std::sync::atomic::AtomicBool::new(playing),
            frame: Arc::new(AtomicUsize::new(0)),
            stop_frame: AtomicUsize::new(usize::MAX),
            stop_count: AtomicUsize::new(0),
            stopped: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

impl TtsBackend for FakeTts {
    fn dispatch(&self, chunk: &str) -> TtsDispatch {
        if self.stopped.load(Ordering::SeqCst) {
            return TtsDispatch::RefusedUncertain;
        }
        self.dispatches.lock().unwrap().push(chunk.to_string());
        TtsDispatch::Spoken
    }
    fn new_utterance(&self) {
        self.stopped.store(false, Ordering::SeqCst);
    }
    fn stop_playback(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.playing.store(false, Ordering::SeqCst);
        self.stop_frame.store(self.frame.load(Ordering::SeqCst), Ordering::SeqCst);
        self.stop_count.fetch_add(1, Ordering::SeqCst);
    }
    fn playing(&self) -> bool {
        self.playing.load(Ordering::SeqCst)
    }
}

struct FakeSink {
    turns: Arc<std::sync::Mutex<Vec<(String, TurnSource)>>>,
    /// "resume" and "yes"/"no" as they arrive.
    commands: std::sync::Mutex<Vec<String>>,
    safety: std::sync::OnceLock<Arc<Safety>>,
    /// Whether an action waits for a yes.
    waiting: std::sync::atomic::AtomicBool,
}

impl FakeSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            turns: Arc::new(std::sync::Mutex::new(Vec::new())),
            commands: std::sync::Mutex::new(Vec::new()),
            safety: std::sync::OnceLock::new(),
            waiting: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

impl TurnSink for FakeSink {
    fn submit_turn(&self, text: String, source: TurnSource) {
        self.turns.lock().unwrap().push((text, source));
    }
    fn resume(&self) -> Result<(), String> {
        self.commands.lock().unwrap().push("resume".into());
        match self.safety.get() {
            Some(safety) => safety.resume("voice"),
            None => Err("no safety".into()),
        }
    }
    fn answer(&self, yes: bool) -> Result<(), String> {
        if !self.waiting.swap(false, Ordering::SeqCst) {
            return Err("nothing is waiting for a yes".into());
        }
        self.commands.lock().unwrap().push(if yes { "yes" } else { "no" }.into());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn fixture_samples(name: &str) -> Vec<i16> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
    let bytes = std::fs::read(format!("{path}{name}")).expect("fixture readable");
    let wav = read_wav(&bytes).expect("fixture is 16 kHz mono");
    wav.samples
}

/// First frame index whose RMS exceeds the energy gate (= speech onset).
fn onset_frame(samples: &[i16]) -> usize {
    for (i, chunk) in samples.chunks(480).enumerate() {
        let sum: f64 = chunk.iter().map(|&s| (s as f64) * (s as f64)).sum();
        if (sum / chunk.len() as f64).sqrt() > 15.0 {
            return i;
        }
    }
    panic!("no energized frame");
}

struct Harness {
    session: Session,
    safety: Arc<Safety>,
    stt: Arc<FakeStt>,
    tts: Arc<FakeTts>,
    sink: Arc<FakeSink>,
    ptt: Arc<PttState>,
    log_dir: std::path::PathBuf,
    log_path: std::path::PathBuf,
}

fn harness(tag: &str, stt_response: &str, tts_playing: bool, settings: VoiceSettings) -> Harness {
    let dir = std::env::temp_dir().join(format!("lh-voice-session-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = Arc::new(Log::open_at("session-test", &dir).unwrap());
    let log_path = log.path().to_path_buf();
    let safety = Safety::new(log.clone(), Some("t-ws4".into()));
    let stt = FakeStt::new(stt_response);
    let tts = FakeTts::new(tts_playing);
    let sink = FakeSink::new();
    let _ = sink.safety.set(safety.clone());
    let ptt = PttState::new();
    let ptt_query = PttState::as_query(ptt.clone());
    let session = Session::new(
        log,
        safety.clone(),
        settings,
        stt.clone(),
        tts.clone(),
        sink.clone(),
        ptt_query,
    );
    Harness { session, safety, stt, tts, sink, ptt, log_dir: dir, log_path }
}

impl Harness {
    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }
    fn count(&self, event: &str) -> usize {
        self.log_text().lines().filter(|l| l.contains(&format!("\"{event}\""))).count()
    }
    fn turns(&self) -> Vec<(String, TurnSource)> {
        self.sink.turns.lock().unwrap().clone()
    }
    fn cleanup(self) {
        let _ = std::fs::remove_dir_all(self.log_dir);
    }
}

/// Feed one frame at a time so the frame counter tracks detector time.
fn feed_frames(h: &mut Harness, samples: &[i16]) {
    for chunk in samples.chunks(480) {
        h.tts.frame.fetch_add(1, Ordering::SeqCst);
        h.session.feed(chunk);
    }
}

// ---------------------------------------------------------------------------
// T4.5 barge-in
// ---------------------------------------------------------------------------

#[test]
fn barge_in_stops_tts_within_five_frames_of_onset() {
    let mut settings = VoiceSettings::default();
    settings.barge_in = true;
    let mut h = harness("barge", "open explorer", true, settings);

    let samples = fixture_samples("speech_known.wav");
    let onset = onset_frame(&samples);
    feed_frames(&mut h, &samples);
    h.session.flush_stream();

    assert_eq!(h.count("speech_start"), 1, "one utterance");
    assert_eq!(h.count("barge_in"), 1, "barge_in logged exactly once");
    assert_eq!(h.tts.stop_count.load(Ordering::SeqCst), 1, "TTS stopped once");
    assert!(!h.tts.playing.load(Ordering::SeqCst), "TTS no longer playing");

    let stop_frame = h.tts.stop_frame.load(Ordering::SeqCst);
    // 5 frames = 150 ms at 30 ms/frame: the sub-plan's stop budget.
    assert!(
        stop_frame >= onset && stop_frame - onset <= 5,
        "TTS stop at frame {stop_frame} vs onset {onset} (budget: onset..onset+5)"
    );

    // Barge-in starts a NEW turn: the interrupted utterance still lands.
    let turns = h.turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].0, "open explorer");
    assert_eq!(turns[0].1, TurnSource::Voice);
    h.cleanup();
}

#[test]
fn barge_in_disabled_does_not_stop_tts() {
    let mut settings = VoiceSettings::default();
    settings.barge_in = false;
    let mut h = harness("barge-off", "open explorer", true, settings);
    let samples = fixture_samples("speech_known.wav");
    feed_frames(&mut h, &samples);
    h.session.flush_stream();
    assert_eq!(h.count("barge_in"), 0);
    assert_eq!(h.tts.stop_count.load(Ordering::SeqCst), 0);
    assert!(h.tts.playing.load(Ordering::SeqCst), "TTS keeps playing");
    h.cleanup();
}

// ---------------------------------------------------------------------------
// T4.5 spoken "stop" → lh-act halt
// ---------------------------------------------------------------------------

#[test]
fn spoken_stop_alone_halts() {
    let mut h = harness("stop", "stop", false, VoiceSettings::default());
    let samples = fixture_samples("speech_known.wav");
    feed_frames(&mut h, &samples);
    h.session.flush_stream();

    assert!(h.safety.is_halted(), "spoken 'stop' halted the session");
    assert_eq!(h.count("halt"), 1, "exactly one halt line");
    assert!(h.turns().is_empty(), "no turn for a stop command");
    // Idempotent: a second halt (e.g. Shift+Esc after spoken stop) is fine.
    h.safety.halt("shift+esc").unwrap();
    assert_eq!(h.count("halt"), 1);
    h.cleanup();
}

#[test]
fn stop_word_boundary_is_exact() {
    // "Stop!" still halts (punctuation/case stripped)...
    let mut h = harness("stop-bang", "Stop!", false, VoiceSettings::default());
    feed_frames(&mut h, &fixture_samples("speech_known.wav"));
    h.session.flush_stream();
    assert!(h.safety.is_halted());
    h.cleanup();

    // ...but "stop, please" is a real request, not the stop word.
    let mut h = harness("stop-please", "stop, please open explorer", false, VoiceSettings::default());
    feed_frames(&mut h, &fixture_samples("speech_known.wav"));
    h.session.flush_stream();
    assert!(!h.safety.is_halted(), "composite phrase is not the stop word");
    let turns = h.turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].0, "stop, please open explorer");
    h.cleanup();
}

/// A halted session used to stop listening, so a spoken "resume" could
/// never be heard. Now it listens and acts on "resume" alone.
#[test]
fn halted_session_hears_only_resume() {
    let mut h = harness("halted", "open explorer", false, VoiceSettings::default());
    h.safety.halt("pre-halted").unwrap();
    feed_frames(&mut h, &fixture_samples("speech_known.wav"));
    h.session.flush_stream();
    h.session.typed_input("open explorer");
    h.session.typed_input("yes");
    assert!(h.turns().is_empty(), "halted session submits nothing");
    assert!(h.sink.commands.lock().unwrap().is_empty(), "and answers nothing");
    assert!(h.safety.is_halted());

    // The same mic path, now hearing "Resume.": the halt ends.
    *h.stt.response.lock().unwrap() = "Resume.".into();
    feed_frames(&mut h, &fixture_samples("speech_known.wav"));
    h.session.flush_stream();
    assert_eq!(*h.sink.commands.lock().unwrap(), vec!["resume"]);
    assert!(!h.safety.is_halted(), "spoken resume ended the halt");
    h.cleanup();
}

#[test]
fn yes_and_no_answer_the_waiting_action_and_are_never_turns() {
    let mut h = harness("yes-no", "", false, VoiceSettings::default());
    h.session.typed_input("yes"); // nothing waits: dropped, logged
    assert!(h.turns().is_empty());
    assert_eq!(h.count("answer_unused"), 1);
    h.sink.waiting.store(true, Ordering::SeqCst);
    h.session.typed_input("No.");
    assert_eq!(*h.sink.commands.lock().unwrap(), vec!["no"]);
    assert!(h.turns().is_empty(), "an answer is not a task");
    h.session.typed_input("yes, open the other one");
    assert_eq!(h.turns().len(), 1, "a sentence with yes in it is a request");
    h.cleanup();
}

// ---------------------------------------------------------------------------
// T4.6 typed chat
// ---------------------------------------------------------------------------

#[test]
fn typed_chat_shares_the_turn_path() {
    let mut h = harness("typed", "", false, VoiceSettings::default());
    h.session.typed_input("what time is it");
    h.session.typed_input("   "); // blank: nothing
    h.session.typed_input("stop"); // stop word: same path as spoken
    assert!(h.safety.is_halted());
    let turns = h.turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0], ("what time is it".to_string(), TurnSource::Typed));
    assert_eq!(h.count("speech_start"), 0, "typed chat logs no VAD events");
    h.cleanup();
}

// ---------------------------------------------------------------------------
// T4.2 modes + wake phrase
// ---------------------------------------------------------------------------

#[test]
fn ptt_mode_gates_the_mic() {
    let mut settings = VoiceSettings::default();
    settings.mode = ListenMode::Ptt;
    settings.ptt_key = PttKey::RightCtrl;
    let mut h = harness("ptt", "open explorer", false, settings);
    let samples = fixture_samples("speech_known.wav");

    // Not held: the mic collects nothing — no speech_start at all.
    feed_frames(&mut h, &samples);
    h.session.flush_stream();
    assert_eq!(h.count("speech_start"), 0);
    assert!(h.turns().is_empty());

    // Held: the utterance lands.
    h.ptt.press();
    feed_frames(&mut h, &samples);
    h.ptt.release(); // release mid-stream closes the utterance
    h.session.flush_stream();
    assert_eq!(h.count("speech_start"), 1);
    assert_eq!(h.count("speech_end"), 1);
    assert_eq!(h.turns().len(), 1);
    h.cleanup();
}

#[test]
fn wake_phrase_gates_turns() {
    let mut settings = VoiceSettings::default();
    settings.wake_phrase = Some("hey hands".into());
    let mut h = harness("wake", "open explorer", false, settings.clone());
    feed_frames(&mut h, &fixture_samples("speech_known.wav"));
    h.session.flush_stream();
    assert_eq!(h.count("speech_end"), 1, "speech was heard and logged");
    assert!(h.turns().is_empty(), "no wake phrase: no turn");

    // Same fixture, phrase in the transcript: the turn lands.
    let mut h = harness("wake-hit", "hey hands open explorer", false, settings);
    feed_frames(&mut h, &fixture_samples("speech_known.wav"));
    h.session.flush_stream();
    assert_eq!(h.turns().len(), 1);
    assert_eq!(h.turns()[0].0, "hey hands open explorer");
    h.cleanup();
}

// ---------------------------------------------------------------------------
// Silence + speak_reply
// ---------------------------------------------------------------------------

#[test]
fn silence_fixture_produces_nothing() {
    let mut h = harness("silence", "should never be asked", false, VoiceSettings::default());
    feed_frames(&mut h, &fixture_samples("silence.wav"));
    h.session.flush_stream();
    assert_eq!(h.count("speech_start"), 0);
    assert_eq!(h.stt.calls.load(Ordering::SeqCst), 0, "STT never called");
    assert!(h.turns().is_empty());
    h.cleanup();
}

#[test]
fn speak_reply_chunks_and_respects_halt() {
    let mut h = harness("speak", "", false, VoiceSettings::default());
    h.session.speak_reply("Hello there. Ready when you are!");
    assert_eq!(*h.tts.dispatches.lock().unwrap(), vec!["Hello there.", "Ready when you are!"]);

    // Code and paths never reach the speakers.
    h.session.speak_reply("run `ls C:\\secret\\path.txt` now.");
    let dispatches = h.tts.dispatches.lock().unwrap();
    assert!(!dispatches.iter().any(|d| d.contains("secret")), "cleaned: {dispatches:?}");
    drop(dispatches);

    // Halted: nothing more is spoken, except an announcement.
    h.safety.halt("x").unwrap();
    let before = h.tts.dispatches.lock().unwrap().len();
    h.session.speak_reply("More words.");
    assert_eq!(h.tts.dispatches.lock().unwrap().len(), before);
    h.session.speaker().announce("Stopped.");
    assert_eq!(h.tts.dispatches.lock().unwrap().last().map(String::as_str), Some("Stopped."));
    h.cleanup();
}

/// The stop flag used to outlive the reply it stopped: after one barge-in
/// every later reply was refused.
#[test]
fn a_reply_after_a_barge_in_is_spoken() {
    let mut h = harness("after-stop", "", false, VoiceSettings::default());
    h.tts.stop_playback();
    h.session.speak_reply("Still here.");
    assert_eq!(*h.tts.dispatches.lock().unwrap(), vec!["Still here."]);
    h.cleanup();
}

/// Spoken "stop": playback stops BEFORE the halt, so the halt's own
/// "Stopped" (said by a halt hook in the app) is not cut off.
#[test]
fn spoken_stop_silences_before_it_halts() {
    let mut h = harness("stop-order", "", false, VoiceSettings::default());
    let speaker = h.session.speaker();
    h.safety.add_hook(Arc::new(move |_| speaker.announce("Stopped.")));
    h.session.typed_input("stop");
    assert!(h.safety.is_halted());
    assert_eq!(*h.tts.dispatches.lock().unwrap(), vec!["Stopped."], "the announcement got through");
    h.cleanup();
}

#[test]
fn unavailable_tts_is_logged_not_retried() {
    struct UnavailableTts;
    impl TtsBackend for UnavailableTts {
        fn dispatch(&self, _chunk: &str) -> TtsDispatch {
            TtsDispatch::Unavailable
        }
        fn stop_playback(&self) {}
        fn playing(&self) -> bool {
            false
        }
    }
    let dir = std::env::temp_dir().join("lh-voice-session-unavail");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = Arc::new(Log::open_at("unavail-test", &dir).unwrap());
    let log_path = log.path().to_path_buf();
    let mut session = Session::new(
        log.clone(),
        Safety::new(log, None),
        VoiceSettings::default(),
        FakeStt::new(""),
        Arc::new(UnavailableTts),
        FakeSink::new(),
        ptt_never(),
    );
    session.speak_reply("One. Two. Three.");
    let text = std::fs::read_to_string(log_path).unwrap();
    assert!(text.contains("tts_unavailable"), "fallback gap is logged: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}
// ---------------------------------------------------------------------------
// Idea #4: early transcription
// ---------------------------------------------------------------------------

/// A frame is voice when its first sample is loud: the state machine's own
/// test classifier, so frame timing is exact.
struct Loud;

impl lh_voice::vad::FrameClassifier for Loud {
    fn is_voice(&mut self, frame: &[i16]) -> Result<bool, ()> {
        Ok(frame[0] > 1000)
    }
}

fn frames(voice: bool, n: usize) -> Vec<i16> {
    let mut out = Vec::new();
    for _ in 0..n {
        let mut f = vec![0i16; 480];
        if voice {
            f.iter_mut().enumerate().for_each(|(i, s)| *s = if i % 2 == 0 { 20_000 } else { -20_000 });
        }
        out.extend(f);
    }
    out
}

fn early_harness(tag: &str, early_ms: u64) -> Harness {
    let mut settings = VoiceSettings::default();
    settings.early_stt_ms = early_ms;
    let mut h = harness(tag, "scroll down", false, settings);
    let detector = lh_voice::vad::SpeechDetector::with_classifier(Box::new(Loud), 300).with_pause((early_ms > 0).then_some(early_ms));
    h.session = std::mem::replace(&mut h.session, dummy_session(tag)).with_detector(detector);
    let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("lh-voice-session-dummy-{tag}")));
    h
}

fn dummy_session(tag: &str) -> Session {
    let dir = std::env::temp_dir().join(format!("lh-voice-session-dummy-{tag}"));
    let _ = std::fs::create_dir_all(&dir);
    let log = Arc::new(Log::open_at("dummy", &dir).unwrap());
    let safety = Safety::new(log.clone(), None);
    Session::new(log, safety, VoiceSettings::default(), FakeStt::new(""), FakeTts::new(false), FakeSink::new(), ptt_never())
}

#[test]
fn an_utterance_that_ends_at_the_pause_uses_the_early_take() {
    let mut h = early_harness("early-hit", 150);
    let mut audio = frames(true, 20);
    audio.extend(frames(false, 12)); // 360 ms: past the 300 ms hangover
    feed_frames(&mut h, &audio);
    assert_eq!(h.stt.calls.load(Ordering::SeqCst), 1, "one Whisper call, at the pause");
    assert_eq!(h.turns(), vec![("scroll down".to_string(), TurnSource::Voice)]);
    let text = h.log_text();
    assert!(text.contains("\"stt_early\"") && text.contains("\"early\":true"), "{text}");
    assert!(text.contains("\"since_voice_end_ms\""), "{text}");
    h.cleanup();
}

#[test]
fn speech_after_the_pause_drops_the_early_take() {
    let mut h = early_harness("early-drop", 150);
    let mut audio = frames(true, 10);
    audio.extend(frames(false, 6)); // 180 ms: a pause, not an end
    audio.extend(frames(true, 10));
    audio.extend(frames(false, 12));
    feed_frames(&mut h, &audio);
    assert_eq!(h.stt.calls.load(Ordering::SeqCst), 2, "the dropped take and the second one");
    assert_eq!(h.count("stt_early_dropped"), 1);
    assert_eq!(h.turns().len(), 1, "still one turn");
    assert!(h.log_text().contains("\"early\":true"));
    h.cleanup();
}

#[test]
fn with_early_transcription_off_whisper_runs_once_at_the_end() {
    let mut h = early_harness("early-off", 0);
    let mut audio = frames(true, 20);
    audio.extend(frames(false, 12));
    feed_frames(&mut h, &audio);
    assert_eq!(h.stt.calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.count("stt_early"), 0);
    assert!(h.log_text().contains("\"early\":false"));
    h.cleanup();
}

#[test]
fn long_clips_get_no_early_take() {
    let mut h = early_harness("early-long", 150);
    let mut audio = frames(true, 110); // 3.3 s
    audio.extend(frames(false, 12));
    feed_frames(&mut h, &audio);
    assert_eq!(h.count("stt_early"), 0, "clips over 3 s wait for the end");
    assert_eq!(h.stt.calls.load(Ordering::SeqCst), 1);
    h.cleanup();
}