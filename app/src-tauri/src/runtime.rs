//! App runtime (T5.3/T5.5): modes, frames, task submission, voice wiring.
//!
//! Deliberately free of Tauri types: the command layer (submit, mode
//! changes, frames) is testable headless — Sentinel rule 2026-12-15: never
//! open a window during tests; test the command layer headless.
//!
//! Runtime-only paths (real mic, real input, screen capture) are constructed
//! here and never touched by tests: [`Runtime::new`] only builds state and
//! offline constructors; the mic, the capture loop and the PTT hook are
//! started by explicit calls from the app shell.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use lh_act::actions::{ActionRunner, Mode, Surface};
use lh_act::input::{InputBackend, SendInputBackend};
use lh_act::safety::Safety;
use lh_act::tools::{ShellLauncher, Tools};
use lh_agent::agent::{AgentLoop, ModelChoice, Shot, TaskInput, TaskOutcome};
use lh_agent::backend::{BackendKind, BackendSettings, build_backend, build_backend_raw};
use lh_agent::control::{FrameProvider, ModeSnapshot};
use lh_agent::verify::{Area, Probe};
use lh_log::{Log, Stage};
use lh_perceive::monitors::Layout;
use lh_voice::capture::AudioCapture;
use lh_voice::capture::mic::CpalCapture;
use lh_voice::modes::{ListenMode, PttKey, VoiceSettings};
use lh_voice::session::{Session, Speaker, TurnSink, TurnSource};
use lh_voice::stt::{SttTransport, WhisperCpp};

/// Frame cadence for the "what it sees" thumbnails.
pub const FRAME_INTERVAL_MS: u64 = 800;
/// Where Basalt listens unless settings say otherwise.
pub const DEFAULT_BASALT_URL: &str = "http://127.0.0.1:8091";
/// One 30 ms mic frame (16 kHz mono).
const MIC_FRAME_SAMPLES: usize = 480;

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// Persisted app settings (`%APPDATA%\LiteHands\settings.json`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppSettings {
    /// basalt | openai_compatible | anthropic | claude_cli | cloud_openai
    pub backend: String,
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// T5.2 hard-step switch (off by default).
    pub hard_step_claude: bool,
    /// off | always | ptt. Off: the microphone is not opened at all.
    pub listen: String,
    /// auto | confirm
    pub act: String,
    pub control_port: u16,
    /// auto | video | screenshots: what a task's turns carry of each changed
    /// monitor (Ryan 2026-12-17, "a toggle for either or").
    #[serde(default = "default_vision")]
    pub vision: String,
    /// The most frames the model server samples from one clip.
    #[serde(default = "default_video_max_frames")]
    pub video_max_frames: u32,
    /// Settings > Theme: the driving border's colour and opacity (gold by
    /// default); the user's own overlay images live beside this file.
    #[serde(default)]
    pub theme: crate::theme::ThemeSettings,
    /// Tasks go to LiteTUI's tools first; the screen loop is the last resort.
    #[serde(default)]
    pub litetui: crate::litetui::LiteTuiSettings,
    /// The folder the user named for LiteHands' own reading and writing; a
    /// file anywhere else asks first, in every mode. None: every file asks.
    #[serde(default)]
    pub work_folder: Option<String>,
}

fn default_vision() -> String {
    // Ryan 2026-12-17 via Sentinel becb7072: Auto is the default.
    "auto".into()
}

fn default_video_max_frames() -> u32 {
    lh_agent::agent::DEFAULT_CLIP_FRAMES
}

/// The vision setting as the loop reads it.
fn vision_of(s: &AppSettings) -> lh_agent::motion::VisionSettings {
    lh_agent::motion::VisionSettings {
        mode: lh_agent::motion::Vision::parse(&s.vision).unwrap_or(lh_agent::motion::Vision::Auto),
        max_frames: s.video_max_frames.clamp(4, 768),
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            backend: "basalt".into(),
            base_url: None,
            model: None,
            hard_step_claude: false,
            listen: "always".into(),
            act: "auto".into(),
            control_port: lh_agent::control::DEFAULT_PORT,
            vision: default_vision(),
            video_max_frames: default_video_max_frames(),
            theme: crate::theme::ThemeSettings::default(),
            litetui: crate::litetui::LiteTuiSettings::default(),
            work_folder: None,
        }
    }
}

impl AppSettings {
    /// What a NEW user starts with, when there is no settings file yet: the
    /// microphone stays off until they switch it on, and every action asks
    /// first. Auto is their own choice. A settings file that is there already
    /// is never changed by this (Sentinel e16cf09d, 2026-12-28).
    pub fn for_new_user() -> Self {
        Self { listen: "off".into(), act: "confirm".into(), ..Self::default() }
    }

    pub fn path() -> PathBuf {
        lh_log::data_root().unwrap_or_else(|| std::env::temp_dir().join("LiteHands-test").join("LiteHands")).join("settings.json")
    }

    /// Load, or a new user's settings when the file is missing/corrupt (a
    /// corrupt file must not brick the app; the caller logs the difference).
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<AppSettings>(&t).ok())
            .unwrap_or_else(Self::for_new_user)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("settings dir: {e}"))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| format!("settings: {e}"))?;
        std::fs::write(path, text).map_err(|e| format!("settings write: {e}"))
    }
}

pub fn parse_listen(s: &str) -> ListenMode {
    match s {
        "ptt" => ListenMode::Ptt,
        _ => ListenMode::Always,
    }
}

pub fn parse_act(s: &str) -> Mode {
    match s {
        "confirm" => Mode::Confirm,
        _ => Mode::Auto,
    }
}

pub fn parse_backend_kind(s: &str) -> Result<BackendKind, String> {
    serde_json::from_value(Value::String(s.to_string())).map_err(|_| {
        format!(
            "unknown backend kind: {s} (basalt|openai_compatible|anthropic|claude_cli|cloud_openai)"
        )
    })
}

fn settings_to_backend(s: &AppSettings) -> BackendSettings {
    BackendSettings {
        kind: parse_backend_kind(&s.backend).unwrap_or(BackendKind::Basalt),
        base_url: s.base_url.clone(),
        model: s.model.clone(),
        // The key the user typed on the first-start page, from Windows'
        // credential store. None: the backend looks for its environment
        // variable, as before.
        api_key: crate::secrets::key(&s.backend, s.base_url.as_deref()),
        vision: true,
        // Basalt reads video since FFmpeg sits beside it (video priority
        // step 1), and the loop asks the server itself (GET /v1/models
        // `basalt.video`) before sending a clip. Hard-coded false here kept
        // every app task on pictures (found by the Mon1 live run,
        // 2026-12-17: "video OFF: ... Caps.video is false" on every turn,
        // while the probes, building their own backend, sent clips).
        // Other servers: no video until one is known to read it.
        video: parse_backend_kind(&s.backend).is_ok_and(|k| k == BackendKind::Basalt),
        hard_step_claude: s.hard_step_claude,
    }
}

/// The model id for requests. Only Basalt is asked which model it has
/// loaded: an LM Studio-style server lists models it has NOT loaded, and
/// naming one of those loads it. Every other backend needs a name.
fn model_choice(s: &AppSettings) -> Result<ModelChoice, String> {
    if let Some(model) = s.model.clone().filter(|m| !m.trim().is_empty()) {
        return Ok(ModelChoice::Named(model));
    }
    match parse_backend_kind(&s.backend)? {
        BackendKind::Basalt => Ok(ModelChoice::Served {
            base_url: s.base_url.clone().unwrap_or_else(|| DEFAULT_BASALT_URL.to_string()),
        }),
        _ => Err(format!("the {} backend needs a model name in settings", s.backend)),
    }
}

fn is_loopback(url: &str) -> bool {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = if let Some(v6) = rest.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        rest.split(['/', ':']).next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "::1" || host.starts_with("127.")
}

/// Where the primary backend's requests go when that is off this machine:
/// those are logged as `cloud/call`.
fn cloud_endpoint(s: &AppSettings) -> Option<String> {
    let url = match parse_backend_kind(&s.backend).ok()? {
        BackendKind::Basalt => s.base_url.clone().unwrap_or_else(|| DEFAULT_BASALT_URL.to_string()),
        BackendKind::OpenAiCompatible => s.base_url.clone()?,
        BackendKind::Anthropic => s.base_url.clone().unwrap_or_else(|| "https://api.anthropic.com".to_string()),
        BackendKind::CloudOpenai => s.base_url.clone().unwrap_or_else(|| "https://api.openai.com".to_string()),
        BackendKind::ClaudeCli => return Some("claude-cli (Anthropic)".to_string()),
    };
    (!is_loopback(&url)).then_some(url)
}

/// RUNTIME ONLY: a fresh screenshot of every monitor, downscaled to long
/// side 1280 (`lh_perceive::idle`), with the monitor it shows.
pub fn capture_shots() -> Result<Vec<Shot>, String> {
    let layout = lh_perceive::capture::enumerate_run()?;
    layout.monitors().iter().map(shot_of).collect()
}

/// RUNTIME ONLY: one monitor as the model is sent it, with its luminance on
/// the same grid for the screen checks.
fn shot_of(m: &lh_perceive::monitors::Monitor) -> Result<Shot, String> {
    let rgba = lh_perceive::capture::capture_monitor(m)?;
    let (w, h, jpeg) = lh_perceive::idle::downscale_jpeg(m, &rgba)?;
    let gray = lh_perceive::change::Gray::downsample(&rgba, m.width, m.height, w, h)?;
    Ok(Shot { monitor: *m, w, h, jpeg, gray: Some(Arc::new(gray)) })
}

/// The running task's active stream (`lh_perceive::stream`), shared by the
/// screen checks, the frames after each round and the clips. `None` while
/// idle (D5: screenshots only then).
pub type StreamSlot = Arc<Mutex<Option<Arc<lh_perceive::stream::Recorder>>>>;

/// The stream's latest frame of `monitor` when it is on the `w`x`h` grid.
fn streamed(slot: &StreamSlot, monitor: u32, w: u32, h: u32) -> Option<Arc<lh_perceive::stream::Snapshot>> {
    let rec = slot.lock().unwrap().clone()?;
    rec.latest(monitor).filter(|s| (s.w, s.h) == (w, h))
}

/// RUNTIME ONLY: the live desktop for the screen checks around each input
/// action (lh_agent::verify): the active stream's frames and the OS change
/// reports while a task streams, else BitBlt; GetGUIThreadInfo for the
/// caret; the foreground window's rectangle.
pub struct DesktopProbe {
    pub stream: StreamSlot,
}

impl Probe for DesktopProbe {
    fn gray(&self, monitor: &lh_perceive::monitors::Monitor, w: u32, h: u32) -> Result<lh_perceive::change::Gray, String> {
        match streamed(&self.stream, monitor.id, w, h) {
            Some(s) => Ok((*s.gray).clone()),
            None => lh_perceive::capture::gray_of(monitor, w, h),
        }
    }
    fn changes_since(
        &self,
        monitor: &lh_perceive::monitors::Monitor,
        w: u32,
        h: u32,
        t: std::time::Instant,
    ) -> Option<Vec<lh_perceive::change::Rect>> {
        streamed(&self.stream, monitor.id, w, h)?;
        let rec = self.stream.lock().unwrap().clone()?;
        rec.changes_since(monitor.id, t)
    }
    fn caret(&self) -> Option<Area> {
        lh_perceive::focus::caret().map(area)
    }
    fn foreground(&self) -> Option<Area> {
        lh_perceive::focus::foreground().map(area)
    }
    fn controls(&self) -> Option<Result<lh_perceive::targets::Controls, String>> {
        Some(lh_perceive::uia::foreground_controls(CONTROLS_MAX_NODES, CONTROLS_BUDGET))
    }
}

/// Clip frames a second (lh_perceive::video: 2-4).
pub const STREAM_FPS: u32 = 3;
/// Longest wait for every monitor's first streamed frame at task start
/// (measured 249 ms for 3 monitors, 2026-12-17).
pub const STREAM_READY: Duration = Duration::from_secs(2);

/// RUNTIME ONLY: the active stream for the agent loop (lh_agent::motion):
/// DXGI duplication of every monitor while a task runs, clips encoded by the
/// bundled LGPL ffmpeg into a per-task folder under %TEMP% that is deleted
/// when the task ends.
pub struct DesktopMotion {
    pub stream: StreamSlot,
    pub log: Arc<Log>,
}

impl DesktopMotion {
    fn dir(task_id: &str) -> PathBuf {
        std::env::temp_dir().join("litehands-clips").join(task_id)
    }
}

impl lh_agent::motion::Motion for DesktopMotion {
    fn begin(&self, task_id: &str) -> Result<(), String> {
        let layout = lh_perceive::capture::enumerate_run()?;
        let started = std::time::Instant::now();
        let rec = Arc::new(lh_perceive::stream::Recorder::start(layout.monitors(), STREAM_FPS));
        let ready = rec.ready(STREAM_READY);
        let failed: Vec<String> =
            ready.iter().filter_map(|(id, r)| r.as_ref().err().map(|e| format!("monitor {id}: {e}"))).collect();
        let _ = self.log.emit_task(
            task_id,
            Stage::Perceive,
            "stream_start",
            json!({ "monitors": ready.len(), "failed": failed, "ready_ms": started.elapsed().as_millis() as u64, "fps": STREAM_FPS }),
        );
        if failed.len() == ready.len() {
            return Err(failed.join("; "));
        }
        *self.stream.lock().unwrap() = Some(rec);
        Ok(())
    }

    fn clips_ready(&self) -> Result<(), String> {
        lh_perceive::ffmpeg::find_encoder().map(|_| ())
    }

    fn shots(&self) -> Result<Vec<Shot>, String> {
        let rec = self.stream.lock().unwrap().clone().ok_or("no stream")?;
        rec.monitors()
            .iter()
            .map(|m| match rec.latest(m.id) {
                Some(s) => Ok(Shot { monitor: *m, w: s.w, h: s.h, jpeg: s.jpeg()?, gray: Some(s.gray.clone()) }),
                // A monitor that does not stream is a screenshot all task.
                None => shot_of(m),
            })
            .collect()
    }

    fn clip(&self, task_id: &str, monitor: &lh_perceive::monitors::Monitor, since: std::time::Instant) -> Result<lh_perceive::stream::Clip, String> {
        let rec = self.stream.lock().unwrap().clone().ok_or("no stream")?;
        let dir = Self::dir(task_id);
        std::fs::create_dir_all(&dir).map_err(|e| format!("clip folder {}: {e}", dir.display()))?;
        let out = dir.join(format!("m{}-{}.mp4", monitor.id, uuid::Uuid::now_v7()));
        let encoder = lh_perceive::video::FfmpegEncoder { binary: lh_perceive::ffmpeg::find_encoder()? };
        rec.clip(monitor.id, since, lh_perceive::video::TURN_MAX_FRAMES as usize, &encoder, &out)
    }

    fn end(&self, task_id: &str) {
        let rec = self.stream.lock().unwrap().take();
        if let Some(rec) = rec {
            let stats: Vec<Value> = rec
                .stats()
                .iter()
                .map(|s| json!({ "monitor": s.monitor, "updates": s.updates, "rects": s.rects, "reopened": s.reopened, "error": s.error }))
                .collect();
            drop(rec); // stops and joins the monitor threads
            let _ = self.log.emit_task(task_id, Stage::Perceive, "stream_end", json!({ "monitors": stats }));
        }
        let _ = std::fs::remove_dir_all(Self::dir(task_id));
    }
}

/// Idea #1: how much of the foreground window's UI Automation tree is read
/// per round at most.
pub const CONTROLS_MAX_NODES: usize = 600;
pub const CONTROLS_BUDGET: Duration = Duration::from_millis(800);

fn area(r: lh_perceive::focus::ScreenRect) -> Area {
    Area { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

/// Every loop is built here, so each gets the shared busy flag, the fresh
/// screenshots and its cloud endpoints. Builds offline: nothing is called.
fn build_loop(
    s: &AppSettings,
    runner: &Arc<ActionRunner>,
    tools: &Arc<Tools>,
    safety: &Arc<Safety>,
    log: &Arc<Log>,
    busy: &Arc<AtomicBool>,
    stream: &StreamSlot,
    vision: &Arc<Mutex<lh_agent::motion::VisionSettings>>,
) -> Result<AgentLoop, String> {
    let primary = build_backend(&settings_to_backend(s))?;
    let escalation = build_escalation(s)?;
    let escalation_cloud = escalation.as_ref().map(|_| "claude-cli (Anthropic)".to_string());
    Ok(AgentLoop::new(
        primary,
        escalation,
        s.hard_step_claude,
        runner.clone(),
        tools.clone(),
        safety.clone(),
        log.clone(),
        model_choice(s)?,
    )?
    .sharing_busy(busy.clone())
    .with_screens(Arc::new(capture_shots))
    .with_probe(Arc::new(DesktopProbe { stream: stream.clone() }))
    .with_motion(Arc::new(DesktopMotion { stream: stream.clone(), log: log.clone() }))
    .with_vision(vision.clone())
    .with_cloud_endpoints(cloud_endpoint(s), escalation_cloud))
}

// ---------------------------------------------------------------------------
// Frames ("what it sees")
// ---------------------------------------------------------------------------

/// Latest JPEG per monitor, refreshed by the capture loop. The same bytes
/// feed the thumbnails (`GET /frame/<id>`) and task input (perception
/// parts), so what the user sees is what the model gets.
pub struct FrameStore {
    frames: Mutex<HashMap<u32, Shot>>,
    ids: Mutex<Vec<u32>>,
}

impl FrameStore {
    pub fn new() -> Self {
        Self {
            frames: Mutex::new(HashMap::new()),
            ids: Mutex::new(Vec::new()),
        }
    }

    /// Capture every monitor in `layout`, downscaled to long side 1280 (the
    /// size the model is sent). A monitor that fails this tick keeps its
    /// previous frame (monitor_lost is logged by the capture loop's caller).
    pub fn refresh_from_layout(&self, layout: &Layout) {
        for m in layout.monitors() {
            if let Ok(shot) = shot_of(m) {
                self.frames.lock().unwrap().insert(m.id, shot);
            }
        }
        *self.ids.lock().unwrap() = layout.ids();
    }

    /// While a task streams: the thumbnails are the stream's frames (D5:
    /// no screenshots while working). A monitor with no streamed frame keeps
    /// its last one.
    pub fn refresh_from_stream(&self, rec: &lh_perceive::stream::Recorder) {
        for m in rec.monitors() {
            let Some(s) = rec.latest(m.id) else { continue };
            if let Ok(jpeg) = s.jpeg() {
                let shot = Shot { monitor: *m, w: s.w, h: s.h, jpeg, gray: Some(s.gray.clone()) };
                self.frames.lock().unwrap().insert(m.id, shot);
            }
        }
    }

    /// All frames in monitor order — the task's perception parts.
    pub fn shots(&self) -> Vec<Shot> {
        let frames = self.frames.lock().unwrap();
        let ids = self.ids.lock().unwrap();
        ids.iter().filter_map(|id| frames.get(id).cloned()).collect()
    }
}

impl FrameProvider for FrameStore {
    fn monitor_ids(&self) -> Vec<u32> {
        self.ids.lock().unwrap().clone()
    }
    fn latest_jpeg(&self, monitor: u32) -> Option<Vec<u8>> {
        self.frames.lock().unwrap().get(&monitor).map(|s| s.jpeg.clone())
    }
}

pub fn encode_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    let img = image::RgbaImage::from_raw(w, h, rgba.to_vec())
        .ok_or_else(|| "rgba buffer does not match monitor dims".to_string())?;
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
        .map_err(|e| format!("png encode: {e}"))?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Voice commands
// ---------------------------------------------------------------------------

/// Commands to the single-threaded voice session thread (WS4's Session is
/// not Sync; the thread owns it and serializes mic frames against commands).
/// Speaking is not one of them: it has its own thread (see `start_voice`).
pub enum VoiceCommand {
    Typed(String),
    SetMode(ListenMode),
    Quit,
}

/// The voice session's turn path lands here: a spoken (or typed) turn is
/// just another task submission.
pub struct VoiceSink {
    pub rt: Arc<Runtime>,
    /// Idea #4: a spoken exact phrase ("scroll down") acts without the
    /// model. Off only for the voice probe's model arm.
    pub local_lane: bool,
}

impl TurnSink for VoiceSink {
    fn submit_turn(&self, text: String, source: TurnSource) {
        if self.local_lane && source == TurnSource::Voice && self.rt.try_local(&text) {
            return;
        }
        let src = match source {
            TurnSource::Voice => "voice",
            TurnSource::Typed => "typed",
        };
        let task_id = uuid::Uuid::now_v7().to_string();
        self.rt.submit_spawn(task_id, text, src);
    }

    fn resume(&self) -> Result<(), String> {
        self.rt.resume("voice")
    }

    fn answer(&self, yes: bool) -> Result<(), String> {
        self.rt.runner.answer(None, yes).map(|_| ())
    }
}

/// What the speaker thread says.
enum Say {
    /// A task's answer; silent while halted.
    Reply(String),
    /// A status line said even while halted ("Stopped.").
    Announce(String),
}

fn voice_loop(
    mut session: Session,
    mut capture: CpalCapture,
    cmd_rx: Receiver<VoiceCommand>,
    log: Arc<Log>,
) {
    let mut buf = vec![0i16; MIC_FRAME_SAMPLES];
    loop {
        // Commands first, with a short timeout so a blocking mic read can
        // never starve them for long.
        match cmd_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(VoiceCommand::Typed(t)) => session.typed_input(&t),
            Ok(VoiceCommand::SetMode(m)) => session.set_mode(m),
            Ok(VoiceCommand::Quit) => break,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // One blocking mic read, then feed.
        match capture.read(&mut buf) {
            Ok(0) => break, // source exhausted
            Ok(n) => session.feed(&buf[..n]),
            Err(e) => {
                let _ = log.emit(Stage::Voice, "mic_error", json!({ "error": e }));
                break;
            }
        }
        // Commands that arrived during the read.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                VoiceCommand::Typed(t) => session.typed_input(&t),
                VoiceCommand::SetMode(m) => session.set_mode(m),
                VoiceCommand::Quit => {
                    session.flush_stream();
                    return;
                }
            }
        }
    }
    // Device loss or quit: close an open utterance so the last words count.
    session.flush_stream();
}

// ---------------------------------------------------------------------------
// --script: the harness contract (harness/src/runner.rs)
// ---------------------------------------------------------------------------

/// What the app reads from a suite task file. The harness owns the rest
/// (checks, setup, vars), so unknown fields are ignored here.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Script {
    pub id: String,
    pub spoken: String,
    /// Spoken WAVs (relative to `harness/`) played into the voice session
    /// instead of running `spoken` through the model (idea #4, live).
    #[serde(default)]
    pub audio: Vec<String>,
}

/// Live runs (`LITEHANDS_ONLY_AREA`): a window the run opens lands where
/// Windows puts it, often the primary monitor. Every 30 ms this moves each
/// NEW captioned window that sits off the area onto it, without activating
/// it. Only windows of processes started after the app (or explorer.exe,
/// which hosts every folder window), never one of the app's own, never a
/// protected one, and never one that appeared within 2 s of the user's own
/// input (it may be theirs). Each move is logged `window_moved`.
#[cfg(windows)]
pub fn start_window_mover(log: Arc<Log>, area: [i32; 4], watch: Arc<lh_act::human::HumanWatch>) {
    use lh_act::guard::live;
    let started = lh_log::unix_now_millis() - 2_000;
    let initial: std::collections::HashSet<isize> = lh_act::guard::window_facts().iter().map(|w| w.hwnd).collect();
    let me = std::process::id();
    let _ = std::thread::Builder::new().name("lh-mover".into()).spawn(move || {
        let mut tries: HashMap<isize, u8> = HashMap::new();
        loop {
            std::thread::sleep(Duration::from_millis(30));
            for w in lh_act::guard::window_facts() {
                if initial.contains(&w.hwnd) || w.pid == me || tries.get(&w.hwnd).is_some_and(|n| *n >= 3) {
                    continue;
                }
                let (style, ex) = live::styles(w.hwnd);
                const WS_CAPTION: u32 = 0x00C0_0000;
                const WS_EX_TOOLWINDOW: u32 = 0x80;
                if style & WS_CAPTION != WS_CAPTION || ex & WS_EX_TOOLWINDOW != 0 {
                    continue;
                }
                let Some(r) = live::rect(w.hwnd) else { continue };
                if lh_perceive::monitors::area_contains(area, (r[0] + r[2]) / 2, (r[1] + r[3]) / 2) {
                    continue;
                }
                let run_process = w.process == "explorer.exe" || live::process_started_ms(w.pid).is_some_and(|t| t >= started);
                if !run_process {
                    continue;
                }
                if watch.since_human().is_some_and(|d| d < Duration::from_secs(2)) {
                    *tries.entry(w.hwnd).or_default() = 3; // maybe the user's: never touch it
                    let _ = log.emit(Stage::Task, "window_not_moved", json!({ "hwnd": w.hwnd, "title": w.title, "process": w.process, "reason": "user input in the last 2 s" }));
                    continue;
                }
                *tries.entry(w.hwnd).or_default() += 1;
                let ok = live::move_into(w.hwnd, area);
                let _ = log.emit(
                    Stage::Task,
                    "window_moved",
                    json!({ "hwnd": w.hwnd, "title": w.title, "process": w.process, "from": r, "to": live::rect(w.hwnd), "ok": ok }),
                );
            }
        }
    });
}

pub fn parse_script(text: &str) -> Result<Script, String> {
    toml::from_str(text).map_err(|e| format!("task file: {e}"))
}

// ---------------------------------------------------------------------------
// Runtime
// ---------------------------------------------------------------------------

pub struct Runtime {
    pub log: Arc<Log>,
    pub safety: Arc<Safety>,
    pub settings: Arc<Mutex<AppSettings>>,
    pub settings_path: PathBuf,
    pub frames: Arc<FrameStore>,
    pub runner: Arc<ActionRunner>,
    pub tools: Arc<Tools>,
    /// One busy flag for every loop the runtime ever builds.
    busy: Arc<AtomicBool>,
    /// The running task's active stream, shared by every loop.
    pub stream: StreamSlot,
    /// Video or screenshots, shared by every loop.
    pub vision: Arc<Mutex<lh_agent::motion::VisionSettings>>,
    /// Swapped wholesale when the backend or the hard-step switch changes;
    /// a task in flight keeps the loop it started with.
    pub loop_cell: RwLock<Arc<AgentLoop>>,
    pub ptt_held: Arc<AtomicBool>,
    ptt_installed: AtomicBool,
    voice_tx: Mutex<Option<Sender<VoiceCommand>>>,
    speaker_tx: Mutex<Option<Sender<Say>>>,
    /// Idea #4: the voice phrases that act without the model.
    lane: Mutex<lh_agent::lane::Lane>,
    /// The overlay window, once open: theme changes go to it.
    overlay: Mutex<Option<Arc<lh_act::overlay::OverlaySurface>>>,
    /// The LiteHands agent in LiteTUI: tools first.
    pub litetui: Arc<crate::litetui::LiteTui>,
    /// Whether this start may open the microphone at all (never headless,
    /// never with `--no-voice`). The app shell says so before any mode change.
    voice_allowed: AtomicBool,
    /// The reply voice, once built: kept while the microphone is switched off
    /// and on again, so its thread and its halt hook exist only once.
    tts: Mutex<Option<Arc<dyn lh_voice::tts::TtsBackend>>>,
    /// Why speaking does not work right now, for the window; None when it
    /// works or is switched off.
    speech_note: Mutex<Option<String>>,
}

/// What a user is told when nothing can turn their speech into text.
pub const NO_SPEECH_SERVER: &str = "Speaking is off. To understand what you say LiteHands needs a speech-to-text server on this PC \
(whisper.cpp, answering at 127.0.0.1:8080), and none answers. LiteHands does not bring one yet. \
The microphone stays closed; typing works without it.";

/// Whether the speech-to-text server answers (a connection only: nothing is sent).
pub fn speech_server_answers() -> bool {
    let addr = lh_voice::stt::DEFAULT_STT_BASE.trim_start_matches("http://");
    addr.parse::<std::net::SocketAddr>()
        .is_ok_and(|a| std::net::TcpStream::connect_timeout(&a, Duration::from_millis(400)).is_ok())
}

impl Runtime {
    /// Build the runtime state. Offline constructors only — no mic, no
    /// capture, no hook, no network. Safe to call from tests.
    pub fn new(
        log: Arc<Log>,
        safety: Arc<Safety>,
        settings: AppSettings,
        settings_path: PathBuf,
    ) -> Result<Arc<Self>, String> {
        let input =
            Arc::new(SendInputBackend::new(None).map_err(|e| format!("input backend: {e}"))?);
        let rt = Self::with_backends(log, safety, settings, settings_path, input, Arc::new(ShellLauncher))?;
        // Idea #5: real input gets the risk check; a recording one (probes)
        // has no desktop to read.
        rt.runner.set_risk_desk(Arc::new(lh_act::risk::Win32RiskDesk));
        Ok(rt)
    }

    /// The same runtime with its input and launches going elsewhere: the
    /// voice probe records them instead of sending them.
    pub fn with_backends(
        log: Arc<Log>,
        safety: Arc<Safety>,
        settings: AppSettings,
        settings_path: PathBuf,
        input: Arc<dyn InputBackend>,
        launcher: Arc<dyn lh_act::tools::Launcher>,
    ) -> Result<Arc<Self>, String> {
        // First hook, so a halt lets go of the mouse and keys before
        // anything slower runs.
        let held_input = input.clone();
        safety.add_hook(Arc::new(move |_| {
            let _ = held_input.release_held();
        }));
        let runner = ActionRunner::new(
            input,
            safety.clone(),
            log.clone(),
            None,
            parse_act(&settings.act),
        );
        runner.set_work_folder(settings.work_folder.as_deref().map(PathBuf::from));
        let tools = Tools::new(log.clone(), safety.clone(), None, launcher);
        let busy = Arc::new(AtomicBool::new(false));
        let stream: StreamSlot = Arc::new(Mutex::new(None));
        let vision = Arc::new(Mutex::new(vision_of(&settings)));
        let loop_ = build_loop(&settings, &runner, &tools, &safety, &log, &busy, &stream, &vision)?;
        let settings = Arc::new(Mutex::new(settings));
        let litetui_dir = settings_path.parent().map(Path::to_path_buf).unwrap_or_else(std::env::temp_dir);
        let litetui = crate::litetui::LiteTui::new(log.clone(), safety.clone(), litetui_dir);
        Ok(Arc::new(Self {
            log,
            safety,
            settings,
            settings_path,
            frames: Arc::new(FrameStore::new()),
            runner,
            tools,
            busy,
            stream,
            vision,
            loop_cell: RwLock::new(Arc::new(loop_)),
            ptt_held: Arc::new(AtomicBool::new(false)),
            ptt_installed: AtomicBool::new(false),
            voice_tx: Mutex::new(None),
            speaker_tx: Mutex::new(None),
            lane: Mutex::new(lh_agent::lane::Lane::default()),
            overlay: Mutex::new(None),
            litetui,
            voice_allowed: AtomicBool::new(false),
            tts: Mutex::new(None),
            speech_note: Mutex::new(None),
        }))
    }

    /// RUNTIME ONLY: this start may open the microphone when listening is on
    /// (the app shell calls it for a window or tray start, never headless).
    pub fn allow_voice(&self) {
        self.voice_allowed.store(true, Ordering::SeqCst);
    }

    /// Whether the microphone is open now.
    pub fn microphone_open(&self) -> bool {
        self.voice_tx.lock().unwrap().is_some()
    }

    /// Idea #4: act on a spoken exact phrase without the model. True when
    /// the phrase was taken (the action runs on its own thread, because in
    /// Confirm mode it waits for a spoken yes that this voice thread must
    /// still be free to hear). False: the text goes to the model as a turn.
    /// Skipped while a task drives, so a phrase never interleaves with the
    /// model's own actions.
    pub fn try_local(&self, text: &str) -> bool {
        use lh_agent::lane::Local;
        if self.loop_cell.read().unwrap().is_busy() {
            return false;
        }
        let Some(local) = self.lane.lock().unwrap().parse(text, std::time::Instant::now()) else {
            return false;
        };
        let action = match &local {
            Local::Scroll(n) => json!({ "scroll": n }),
            Local::Keys(vks) => json!({ "keys": vks }),
        };
        let _ = self
            .log
            .emit(Stage::Voice, "local_command", json!({ "text": text, "action": action }));
        let runner = self.runner.clone();
        let log = self.log.clone();
        let spawned = std::thread::Builder::new().name("lh-local".into()).spawn(move || {
            let t0 = std::time::Instant::now();
            let r = match local {
                Local::Scroll(n) => runner.scroll(n),
                Local::Keys(vks) => runner.chord(&vks),
            };
            let _ = log.emit(
                Stage::Voice,
                "local_done",
                json!({
                    "ok": r.is_ok(),
                    "ms": t0.elapsed().as_millis() as u64,
                    "error": r.err(),
                }),
            );
        });
        // No thread, no action: the model gets the turn instead.
        spawned.is_ok()
    }

    pub fn snapshot(&self) -> ModeSnapshot {
        let s = self.settings.lock().unwrap();
        ModeSnapshot {
            listen: s.listen.clone(),
            act: s.act.clone(),
            backend: s.backend.clone(),
            hard_step_claude: s.hard_step_claude,
            vision: s.vision.clone(),
            work_folder: s.work_folder.clone(),
            microphone: self.microphone_open(),
            speech: self.speech_note.lock().unwrap().clone(),
        }
    }

    /// The command layer behind `POST /mode` and the tray toggles.
    /// Validate-then-apply: nothing is committed unless every piece
    /// succeeds (a failed backend rebuild leaves the old loop in place).
    pub fn apply_mode(self: &Arc<Self>, body: Value) -> Result<ModeSnapshot, String> {
        // 1. Parse into a candidate without touching live state.
        let candidate = {
            let s = self.settings.lock().unwrap().clone();
            let mut c = s.clone();
            if let Some(v) = body.get("listen").and_then(Value::as_str) {
                if v != "off" && v != "always" && v != "ptt" {
                    return Err(format!("listen must be off|always|ptt, got {v}"));
                }
                c.listen = v.to_string();
            }
            if let Some(v) = body.get("work_folder") {
                c.work_folder = match v.as_str().map(str::trim).filter(|p| !p.is_empty()) {
                    None => None,
                    Some(p) if Path::new(p).is_dir() => Some(p.to_string()),
                    Some(p) => return Err(format!("{p} is not a folder on this PC")),
                };
            }
            if let Some(v) = body.get("act").and_then(Value::as_str) {
                if v != "auto" && v != "confirm" {
                    return Err(format!("act must be auto|confirm, got {v}"));
                }
                c.act = v.to_string();
            }
            if let Some(v) = body.get("backend").and_then(Value::as_str) {
                parse_backend_kind(v)?; // validate before committing
                if c.backend != v {
                    // The old backend's address is not the new one's: a cloud
                    // key must not go to a server that was set before.
                    c.base_url = None;
                }
                c.backend = v.to_string();
            }
            if let Some(v) = body.get("base_url") {
                c.base_url = v.as_str().map(str::to_string);
            }
            if let Some(v) = body.get("model") {
                c.model = v.as_str().map(str::to_string);
            }
            if let Some(v) = body.get("hard_step_claude").and_then(Value::as_bool) {
                c.hard_step_claude = v;
            }
            if let Some(v) = body.get("vision").and_then(Value::as_str) {
                lh_agent::motion::Vision::parse(v)?;
                c.vision = v.to_string();
            }
            c
        };

        let old = { self.settings.lock().unwrap().clone() };
        let loop_rebuild = old.backend != candidate.backend
            || old.base_url != candidate.base_url
            || old.model != candidate.model
            || old.hard_step_claude != candidate.hard_step_claude;

        // 2. Backend-affecting change: build the new loop FIRST so a
        //    failure leaves every old state intact.
        if loop_rebuild {
            let new_loop = build_loop(&candidate, &self.runner, &self.tools, &self.safety, &self.log, &self.busy, &self.stream, &self.vision)?;
            *self.loop_cell.write().unwrap() = Arc::new(new_loop);
        }

        // 2b. Listening switched on: open the microphone FIRST, so a PC
        //     without one says so and the mode stays as it was.
        //     Also when the mode did not change but the microphone is closed
        //     (a saved "always" whose speech server was not running at the
        //     start): the click is how the user tries again.
        if body.get("listen").is_some()
            && candidate.listen != "off"
            && self.voice_allowed.load(Ordering::SeqCst)
            && !self.microphone_open()
        {
            self.open_microphone(&candidate.listen)?;
        }
        if candidate.listen == "off" {
            *self.speech_note.lock().unwrap() = None;
        }

        // 3. Commit settings + side effects.
        {
            let mut s = self.settings.lock().unwrap();
            *s = candidate.clone();
        }
        if old.act != candidate.act {
            self.runner.set_mode(parse_act(&candidate.act));
        }
        if old.work_folder != candidate.work_folder {
            self.runner.set_work_folder(candidate.work_folder.as_deref().map(PathBuf::from));
        }
        // Read by every loop at its next task's start.
        *self.vision.lock().unwrap() = vision_of(&candidate);
        if old.listen != candidate.listen {
            // A mode switch resets the PTT flag (WS4's set_mode does the
            // same to the detector): a held key must not leak across.
            self.ptt_held.store(false, Ordering::SeqCst);
            if candidate.listen == "ptt" {
                self.install_ptt_hook()?;
            } else if self.ptt_installed.load(Ordering::SeqCst) {
                lh_act::ptt_hook::hook::uninstall();
                self.ptt_installed.store(false, Ordering::SeqCst);
            }
            if candidate.listen == "off" {
                // Off closes the microphone, it does not just stop listening.
                self.stop_voice();
                let _ = self.log.emit(Stage::Voice, "voice_stopped", json!({ "listen": "off" }));
            } else if let Some(tx) = self.voice_tx.lock().unwrap().clone() {
                let _ = tx.send(VoiceCommand::SetMode(parse_listen(&candidate.listen)));
            }
        }
        if let Err(e) = candidate.save(&self.settings_path) {
            // The mode is applied in memory; a settings write failure is
            // reported, not hidden.
            let _ = self
                .log
                .emit(Stage::Task, "settings_save_failed", json!({ "error": e }));
        }
        // Live sync: the UI and the tray both render mode_changed, so a
        // toggle from either side shows up on the other.
        let _ = self
            .log
            .emit(Stage::Task, "mode_changed", serde_json::to_value(self.snapshot()).unwrap_or_default());
        Ok(self.snapshot())
    }

    /// The first-start page's "Use this": make this backend, address and
    /// model the one that sees the screen. The loop is always built anew,
    /// because a key just kept changes it even when the names did not; a
    /// build that fails leaves everything as it was.
    pub fn use_backend(self: &Arc<Self>, kind: &str, base_url: Option<&str>, model: Option<&str>) -> Result<ModeSnapshot, String> {
        parse_backend_kind(kind)?;
        let mut candidate = self.settings.lock().unwrap().clone();
        candidate.backend = kind.to_string();
        candidate.base_url = base_url.map(str::to_string);
        candidate.model = model.map(str::to_string);
        let new_loop = build_loop(&candidate, &self.runner, &self.tools, &self.safety, &self.log, &self.busy, &self.stream, &self.vision)?;
        *self.loop_cell.write().unwrap() = Arc::new(new_loop);
        *self.settings.lock().unwrap() = candidate.clone();
        candidate.save(&self.settings_path)?;
        let _ = self.log.emit(Stage::Task, "mode_changed", serde_json::to_value(self.snapshot()).unwrap_or_default());
        Ok(self.snapshot())
    }

    /// The testable core of task submission: log the user turn, gather the
    /// perception parts, return the input. No thread, no model call.
    pub fn submit(&self, task_id: &str, transcript: &str, source: &str) -> TaskInput {
        let _ = self.log.emit_task(
            task_id,
            Stage::Task,
            "user_turn",
            json!({ "source": source, "transcript": transcript }),
        );
        TaskInput {
            task_id: task_id.to_string(),
            transcript: transcript.to_string(),
            shots: self.frames.shots(),
            system: None,
        }
    }

    /// Whether a new task may start: not while halted (only an explicit
    /// resume ends a halt) and not while one runs (D10). The `/task` route
    /// answers with this instead of saying ok for a task that never runs.
    pub fn accepts_tasks(&self) -> Result<(), String> {
        if let Err(halted) = self.safety.check() {
            return Err(format!("LiteHands is {halted}; resume it first"));
        }
        if self.loop_cell.read().unwrap().is_busy() {
            return Err("a task is already running (one at a time)".to_string());
        }
        Ok(())
    }

    /// Run one task on this thread to its end: the `--script` path.
    pub fn run_now(&self, task_id: &str, transcript: &str, source: &str) -> Result<TaskOutcome, String> {
        let input = self.submit(task_id, transcript, source);
        let l = self.loop_cell.read().unwrap().clone();
        l.run_task(input)
    }

    /// Run one task (0.1.1, Ryan via Sentinel a0a2a47f: "for all the calling
    /// tools first, we just run it all through light TUI"): LiteTUI's agent
    /// gets it first, and the screen loop only takes what LiteTUI hands over
    /// (or what it failed at). Without LiteTUI, `litetui.when_missing` says
    /// whether the screen loop runs it alone (the default) or it is refused.
    pub fn run_task(&self, input: TaskInput) -> Result<TaskOutcome, String> {
        let screen = self.loop_cell.read().unwrap().clone();
        let (cfg, act) = {
            let s = self.settings.lock().unwrap();
            (s.litetui.clone(), s.act.clone())
        };
        if !cfg.enabled {
            return screen.run_task(input);
        }
        let Some(exe) = crate::litetui::find(cfg.path.as_deref()) else {
            let _ = self.log.emit_task(
                &input.task_id,
                Stage::Task,
                "litetui_missing",
                json!({
                    "when_missing": cfg.when_missing,
                    "install_command": crate::litetui::INSTALL_COMMAND,
                    "install_url": crate::litetui::INSTALL_URL,
                }),
            );
            if cfg.when_missing == "refuse" {
                return Err(format!(
                    "LiteTUI is not installed, and Settings say to refuse a task without it. LiteTUI is a Python package (`{}`, needs Python): {}. Or choose \"Do the whole task on the screen\" in Settings > LiteTUI.",
                    crate::litetui::INSTALL_COMMAND,
                    crate::litetui::INSTALL_URL
                ));
            }
            return screen.run_task(input);
        };
        self.run_litetui_first(&screen, crate::litetui::Launcher::of(exe), &cfg, &act, input)
    }

    /// [`Runtime::run_task`] with the launcher given (a test passes a fake).
    pub fn run_litetui_first(
        &self,
        screen: &Arc<AgentLoop>,
        launcher: crate::litetui::Launcher,
        cfg: &crate::litetui::LiteTuiSettings,
        act: &str,
        input: TaskInput,
    ) -> Result<TaskOutcome, String> {
        use crate::litetui::Outcome;
        // One task at a time (D10), LiteTUI's part included.
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err("one task at a time (D10): a task is already running".to_string());
        }
        let task_id = input.task_id.clone();
        let start_ms = lh_log::unix_now_millis();
        let _ = self.log.emit_task(&task_id, Stage::Task, "litetui_start", json!({ "agent": crate::litetui::AGENT_NAME }));
        let runner = self.runner.clone();
        let out = self.litetui.run(
            &launcher,
            cfg.conversation.as_deref(),
            &task_id,
            &input.transcript,
            crate::litetui::profile_for(act),
            &|summary| runner.wait_for_confirm("litetui", summary),
        );
        self.keep_conversation(cfg);
        self.busy.store(false, Ordering::SeqCst);
        let end = |outcome: lh_log::Outcome, extra: Value| {
            let mut data = json!({ "outcome": outcome.as_str(), "via": "litetui", "duration_ms": lh_log::unix_now_millis() - start_ms });
            if let (Some(d), Some(e)) = (data.as_object_mut(), extra.as_object()) {
                d.extend(e.clone());
            }
            let _ = self.log.emit_task(&task_id, Stage::Task, lh_log::events::TASK_END, data);
        };
        match out {
            Outcome::Done(text) => {
                // The UI's reply bubble and the spoken reply, as the screen loop's.
                let _ = self.log.emit_task(&task_id, Stage::Task, "turn_end", json!({ "text": text, "via": "litetui" }));
                end(lh_log::Outcome::Pass, json!({ "text_chars": text.chars().count() }));
                Ok(TaskOutcome::Completed { text })
            }
            Outcome::Halted => {
                end(lh_log::Outcome::Halted, json!({}));
                Ok(TaskOutcome::Halted)
            }
            Outcome::Screen { done, step } => {
                let _ = self.log.emit_task(&task_id, Stage::Task, "litetui_handoff", json!({ "done": done, "step": step }));
                let transcript = crate::litetui::screen_task(&input.transcript, &done, &step);
                screen.run_task(TaskInput { transcript, ..input })
            }
            Outcome::Failed(reason) => {
                // The screen loop is the last resort, and it still has the task.
                let _ = self.log.emit_task(&task_id, Stage::Task, "litetui_failed", json!({ "reason": reason }));
                screen.run_task(input)
            }
        }
    }

    /// Save the agent's conversation id when LiteTUI started a new one, so
    /// the next task and the next launch resume it.
    fn keep_conversation(&self, cfg: &crate::litetui::LiteTuiSettings) {
        let Some(now) = self.litetui.conversation() else { return };
        if cfg.conversation.as_deref() == Some(now.as_str()) {
            return;
        }
        let snapshot = {
            let mut s = self.settings.lock().unwrap();
            s.litetui.conversation = Some(now);
            s.clone()
        };
        if let Err(e) = snapshot.save(&self.settings_path) {
            let _ = self.log.emit(Stage::Task, "settings_save_failed", json!({ "error": e }));
        }
    }

    /// POST /litetui: `enabled`, `when_missing`, `path` (validated first).
    pub fn set_litetui(&self, patch: &Value) -> Result<crate::litetui::LiteTuiSettings, String> {
        let mut c = self.settings.lock().unwrap().litetui.clone();
        if let Some(v) = patch.get("enabled").and_then(Value::as_bool) {
            c.enabled = v;
        }
        if let Some(v) = patch.get("when_missing").and_then(Value::as_str) {
            c.when_missing = v.to_string();
        }
        if let Some(v) = patch.get("path") {
            c.path = v.as_str().map(str::trim).filter(|p| !p.is_empty()).map(str::to_string);
        }
        c.validate()?;
        let snapshot = {
            let mut s = self.settings.lock().unwrap();
            s.litetui = c.clone();
            s.clone()
        };
        snapshot.save(&self.settings_path)?;
        Ok(c)
    }

    /// Submit and run on a worker thread (D10: the loop itself enforces one
    /// task at a time; a second submission is refused by the loop and
    /// reported, not lost). Non-blocking: this is the control API's
    /// `/task` handler and the voice sink's path.
    pub fn submit_spawn(self: &Arc<Self>, task_id: String, transcript: String, source: &str) {
        let input = self.submit(&task_id, &transcript, source);
        let rt = self.clone();
        let speaker_tx = self.speaker_tx.lock().unwrap().clone();
        let log = self.log.clone();
        let tid = task_id.clone();
        let tid_err = task_id.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("lh-task-{tid}"))
            .spawn(move || match rt.run_task(input) {
                Ok(TaskOutcome::Completed { text }) => {
                    if !text.is_empty() {
                        if let Some(tx) = speaker_tx {
                            let _ = tx.send(Say::Reply(text));
                        }
                    }
                }
                // Halted/Failed: the loop already logged task_end.
                Ok(_) => {}
                Err(e) => {
                    let _ = log.emit_task(
                        &tid,
                        Stage::Task,
                        "task_rejected",
                        json!({ "error": e }),
                    );
                }
            });
        if spawned.is_err() {
            let _ = self.log.emit_task(
                &tid_err,
                Stage::Task,
                "task_rejected",
                json!({ "error": "worker thread spawn failed" }),
            );
        }
    }

    /// RUNTIME ONLY: arm Shift+Esc. LiteHands never drives the PC without a
    /// working panic key, so a failure halts it and is logged as the reason.
    pub fn arm_panic_key(&self) -> Result<(), String> {
        lh_act::hotkey::hook::install(self.safety.clone()).inspect_err(|e| {
            let _ = self.safety.halt(&format!("panic key unavailable: {e}"));
        })
    }

    /// Let LiteHands act again after a halt. Only for an explicit request by
    /// the user. Refused until the halted task has really ended, so that its
    /// remaining steps cannot pick up where they left off.
    pub fn resume(&self, source: &str) -> Result<(), String> {
        if self.loop_cell.read().unwrap().is_busy() {
            return Err("the halted task is still ending; try again in a moment".to_string());
        }
        if self.safety.is_halted() {
            // Covers a halt caused by the key failing to arm.
            lh_act::hotkey::hook::install(self.safety.clone())
                .map_err(|e| format!("the panic key does not work, staying halted: {e}"))?;
        }
        self.safety.resume(source)
    }

    /// RUNTIME ONLY: open the overlay (driving indicator, the action waiting
    /// for a yes). Never called from tests: it opens a window.
    pub fn start_overlay(&self) -> Result<(), String> {
        let surface = lh_act::overlay::OverlaySurface::start(self.log.clone())?;
        self.runner.set_surface(surface.clone());
        *self.overlay.lock().unwrap() = Some(surface.clone());
        self.apply_theme();
        // A halt takes the indicator down at once, not when the halted task
        // has finished ending.
        self.safety.add_hook(Arc::new(move |_| surface.driving(false)));
        Ok(())
    }

    /// Where the user's theme images live.
    pub fn theme_dir(&self) -> PathBuf {
        crate::theme::theme_dir(&self.settings_path)
    }

    /// Send the current theme to the overlay (when it is open); a picture
    /// that does not decode is logged and drawn as the default.
    pub fn apply_theme(&self) {
        let t = self.settings.lock().unwrap().theme.clone();
        let (theme, errors) = crate::theme::overlay_theme(&t, &self.theme_dir());
        if !errors.is_empty() {
            let _ = self.log.emit(Stage::Task, "theme_image_error", json!({ "errors": errors }));
        }
        if let Some(o) = self.overlay.lock().unwrap().as_ref() {
            o.set_theme(theme);
        }
    }

    /// Settings > Theme: change the border colour or opacity, save, apply.
    pub fn set_theme(&self, patch: &serde_json::Value) -> Result<crate::theme::ThemeSettings, String> {
        let next = {
            let mut s = self.settings.lock().unwrap();
            s.theme = crate::theme::patched(&s.theme, patch)?;
            s.save(&self.settings_path)?;
            s.theme.clone()
        };
        self.apply_theme();
        let _ = self.log.emit(Stage::Task, "theme_changed", serde_json::to_value(&next).unwrap_or_default());
        Ok(next)
    }

    /// RUNTIME ONLY: open the microphone for mode `listen`, but only when
    /// something can understand what it hears. Without a speech server the
    /// microphone stays closed and the window is told why
    /// ([`NO_SPEECH_SERVER`]); the same when Windows gives no microphone.
    pub fn open_microphone(self: &Arc<Self>, listen: &str) -> Result<(), String> {
        let result = if speech_server_answers() {
            self.start_voice_as(self.clone(), listen).map_err(|e| format!("Speaking is off: the microphone could not be opened ({e}). Typing works without it."))
        } else {
            Err(NO_SPEECH_SERVER.to_string())
        };
        *self.speech_note.lock().unwrap() = result.as_ref().err().cloned();
        let _ = match &result {
            Ok(()) => self.log.emit(Stage::Voice, "voice_started", json!({ "listen": listen })),
            Err(e) => self.log.emit(Stage::Voice, "voice_disabled", json!({ "error": e })),
        };
        result
    }

    /// The key hook for "Listen: PTT". `apply_mode` installs it when the mode
    /// changes to PTT; the start installs it for a PTT that was saved.
    pub fn install_ptt_hook(&self) -> Result<(), String> {
        if self.ptt_installed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let held = self.ptt_held.clone();
        let settings = self.settings.clone();
        // The matcher reads live settings: Right-Ctrl by default, and only
        // while the mode is Ptt (VoiceSettings::ptt_matches enforces both).
        let matcher = Arc::new(move |vk: u32, ext: bool| -> bool {
            let s = settings.lock().unwrap();
            let vs = VoiceSettings {
                mode: parse_listen(&s.listen),
                ptt_key: PttKey::RightCtrl,
                ..Default::default()
            };
            vs.ptt_matches(vk, ext)
        }) as Arc<dyn Fn(u32, bool) -> bool + Send + Sync>;
        lh_act::ptt_hook::hook::install(held, matcher)?;
        self.ptt_installed.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// RUNTIME ONLY: opens the real microphone. Never called from tests
    /// (Sentinel WS4 rule); the app shell calls it after deciding the mode.
    pub fn start_voice(&self, rt: Arc<Self>) -> Result<(), String> {
        let listen = self.settings.lock().unwrap().listen.clone();
        self.start_voice_as(rt, &listen)
    }

    /// RUNTIME ONLY: open the microphone and listen in mode `listen` (always
    /// or ptt). Called at start when listening is on, and when the user
    /// switches it on.
    pub fn start_voice_as(&self, rt: Arc<Self>, listen: &str) -> Result<(), String> {
        let capture = CpalCapture::open()?;
        let (cmd_tx, cmd_rx) = channel::<VoiceCommand>();
        let voice_settings = VoiceSettings {
            mode: parse_listen(listen),
            ptt_key: PttKey::RightCtrl,
            ..Default::default()
        };
        let tts = self.reply_voice()?;

        let held = self.ptt_held.clone();
        let log = self.log.clone();
        let safety = self.safety.clone();
        let sink = Arc::new(VoiceSink { rt, local_lane: true }) as Arc<dyn TurnSink>;
        let stt = Arc::new(WhisperCpp::new()) as Arc<dyn SttTransport>;
        // Session (and its WebRTC VAD handle) is deliberately NOT Send (WS4
        // design), so it is constructed ON the thread that uses it.
        std::thread::Builder::new()
            .name("lh-voice".into())
            .spawn(move || {
                let session = Session::new(log.clone(), safety, voice_settings, stt, tts, sink, {
                    let held = held.clone();
                    Arc::new(move || held.load(Ordering::SeqCst))
                        as Arc<dyn Fn() -> bool + Send + Sync>
                });
                voice_loop(session, capture, cmd_rx, log)
            })
            .map_err(|e| format!("voice thread: {e}"))?;
        // Only now: a sender in the slot means the microphone is open.
        *self.voice_tx.lock().unwrap() = Some(cmd_tx);
        Ok(())
    }

    /// The reply voice with its thread and the "Stopped." on a halt. Built at
    /// the first call and kept: switching the microphone off and on again
    /// must not add a second speaker or a second halt hook.
    fn reply_voice(&self) -> Result<Arc<dyn lh_voice::tts::TtsBackend>, String> {
        if let Some(tts) = self.tts.lock().unwrap().clone() {
            return Ok(tts);
        }
        // LiteSuite's Voice API when it answers its health check, SAPI
        // otherwise (before, SAPI was used only when no speaker existed).
        let tts = lh_voice::tts::build_backend()?;

        // Replies are spoken on their own thread: speaking blocks, and the
        // voice thread must keep reading the mic so barge-in can fire.
        let speaker = Speaker::new(self.log.clone(), self.safety.clone(), tts.clone());
        let (say_tx, say_rx) = channel::<Say>();
        let thread_speaker = speaker.clone();
        std::thread::Builder::new()
            .name("lh-speak".into())
            .spawn(move || {
                while let Ok(say) = say_rx.recv() {
                    match say {
                        Say::Reply(text) => thread_speaker.speak(&text),
                        Say::Announce(text) => thread_speaker.announce(&text),
                    }
                }
            })
            .map_err(|e| format!("speaker thread: {e}"))?;
        *self.speaker_tx.lock().unwrap() = Some(say_tx.clone());
        // T3.6: a halt cuts the reply off and says "Stopped".
        self.safety.add_hook(Arc::new(move |_| {
            speaker.stop();
            let _ = say_tx.send(Say::Announce("Stopped.".to_string()));
        }));
        *self.tts.lock().unwrap() = Some(tts.clone());
        Ok(tts)
    }

    /// Send a typed turn to the voice session's turn path (the UI's typed
    /// chat and the API's /task share the loop; typed_input additionally
    /// applies the spoken-"stop" rule). No-op when voice is not running.
    pub fn typed_to_voice(&self, text: &str) -> bool {
        if let Some(tx) = self.voice_tx.lock().unwrap().clone() {
            let _ = tx.send(VoiceCommand::Typed(text.to_string()));
            true
        } else {
            false
        }
    }

    /// RUNTIME ONLY: screen capture loop for the thumbnails. Never called
    /// from tests.
    pub fn start_capture_loop(&self) {
        let frames = self.frames.clone();
        let log = self.log.clone();
        let stream = self.stream.clone();
        let _ = std::thread::Builder::new()
            .name("lh-capture".into())
            .spawn(move || {
                // First tick immediately: the UI should not wait 800 ms.
                loop {
                    let streaming = stream.lock().unwrap().clone();
                    if let Some(rec) = streaming {
                        frames.refresh_from_stream(&rec);
                        std::thread::sleep(Duration::from_millis(FRAME_INTERVAL_MS));
                        continue;
                    }
                    match lh_perceive::capture::enumerate_run() {
                        Ok(layout) => frames.refresh_from_layout(&layout),
                        Err(e) => {
                            let _ = log.emit(
                                Stage::Perceive,
                                "capture_error",
                                json!({ "error": e }),
                            );
                        }
                    }
                    std::thread::sleep(Duration::from_millis(FRAME_INTERVAL_MS));
                }
            });
    }

    /// Stop the voice thread (quit command): it lets go of the microphone.
    /// The slot is emptied, so the app knows the microphone is closed and a
    /// later "listen on" opens it again. A dead thread just drops the command.
    pub fn stop_voice(&self) {
        if let Some(tx) = self.voice_tx.lock().unwrap().take() {
            let _ = tx.send(VoiceCommand::Quit);
        }
    }
}

/// The Claude CLI escalation backend's settings. Its model is the CLI's own
/// default: `s.model` names the LOCAL model and means nothing to Claude.
fn escalation_settings() -> BackendSettings {
    BackendSettings { kind: BackendKind::ClaudeCli, model: None, ..BackendSettings::default() }
}

fn build_escalation(s: &AppSettings) -> Result<Option<Arc<dyn litetui_backends::backend::Backend>>, String> {
    if !s.hard_step_claude {
        return Ok(None);
    }
    // ClaudeCli is text-only by construction (honest placeholders for
    // images); it is valid as the escalation backend, never the primary —
    // build_backend_raw skips the caps gate on purpose.
    Ok(Some(build_backend_raw(&escalation_settings())?))
}

// ---------------------------------------------------------------------------
// Headless tests (Sentinel rule: no windows, no mic, no real input, no
// model calls — the loop is only ever BUILT here, never run).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn test_rt(tag: &str) -> (Arc<Runtime>, Arc<Log>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("lh-app-rt-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("rt-test", &dir).unwrap());
        let safety = Safety::new(log.clone(), Some("t-rt".into()));
        let rt = Runtime::new(
            log.clone(),
            safety,
            AppSettings::default(),
            dir.join("settings.json"),
        )
        .expect("runtime builds offline");
        (rt, log, dir)
    }

    #[test]
    fn settings_round_trip_and_defaults() {
        let d = AppSettings::default();
        assert_eq!(d.backend, "basalt");
        assert_eq!(d.listen, "always");
        assert_eq!(d.act, "auto");
        assert!(!d.hard_step_claude);
        assert_eq!(d.control_port, 7480);

        let dir = std::env::temp_dir().join("lh-app-settings");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("settings.json");
        let mut s = AppSettings::default();
        s.backend = "openai_compatible".into();
        s.base_url = Some("http://127.0.0.1:9999".into());
        s.save(&path).unwrap();
        let loaded = AppSettings::load(&path);
        assert_eq!(loaded.backend, "openai_compatible");
        assert_eq!(loaded.base_url.as_deref(), Some("http://127.0.0.1:9999"));
        // Corrupt file falls back to defaults, not a panic.
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(AppSettings::load(&path).backend, "basalt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ryan's toggle: video | screenshots, checked, saved, and read by the
    /// loops at their next task (no loop rebuild).
    #[test]
    fn the_vision_toggle_validates_and_reaches_the_loops() {
        let (rt, _log, dir) = test_rt("vision");
        assert_eq!(rt.snapshot().vision, "auto");
        assert!(rt.apply_mode(json!({ "vision": "pictures" })).is_err());
        let snap = rt.apply_mode(json!({ "vision": "screenshots" })).unwrap();
        assert_eq!(snap.vision, "screenshots");
        assert_eq!(rt.vision.lock().unwrap().mode, lh_agent::motion::Vision::Screenshots);
        let saved = std::fs::read_to_string(&rt.settings_path).unwrap();
        assert!(saved.contains("\"vision\": \"screenshots\""), "{saved}");
        // An older settings file without the field loads as auto.
        let old: AppSettings = serde_json::from_str(r#"{"backend":"basalt","base_url":null,"model":null,"hard_step_claude":false,"listen":"always","act":"auto","control_port":7431}"#).unwrap();
        assert_eq!((old.vision.as_str(), old.video_max_frames), ("auto", lh_agent::agent::DEFAULT_CLIP_FRAMES));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_mode_validates_and_moves_state() {
        let (rt, _log, dir) = test_rt("apply");
        assert_eq!(rt.snapshot().listen, "always");

        // Invalid values are refused and change nothing.
        assert!(rt.apply_mode(json!({ "listen": "shout" })).is_err());
        assert!(rt.apply_mode(json!({ "act": "maybe" })).is_err());
        assert!(rt.apply_mode(json!({ "backend": "gpt5" })).is_err());
        assert_eq!(rt.snapshot(), rt.snapshot());
        assert_eq!(rt.snapshot().listen, "always");

        // Act: live through the runner (Confirm gating is WS3's).
        let snap = rt.apply_mode(json!({ "act": "confirm" })).unwrap();
        assert_eq!(snap.act, "confirm");
        assert_eq!(rt.runner.mode(), Mode::Confirm);
        rt.apply_mode(json!({ "act": "auto" })).unwrap();
        assert_eq!(rt.runner.mode(), Mode::Auto);

        // Backend change to a valid-but-incomplete config: openai_compatible
        // without base_url must fail the rebuild and leave everything old.
        let err = rt.apply_mode(json!({ "backend": "openai_compatible" }));
        assert!(err.is_err(), "{err:?}");
        assert_eq!(rt.snapshot().backend, "basalt", "failed rebuild changes nothing");

        // Settings persisted.
        let saved = AppSettings::load(&dir.join("settings.json"));
        assert_eq!(saved.act, "auto");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn submit_logs_the_user_turn_and_carries_frames() {
        let (rt, log, dir) = test_rt("submit");
        // Seed one frame so the perception parts are observable.
        let shot = fake_shot(3, b"PNG3");
        rt.frames.frames.lock().unwrap().insert(3, shot.clone());
        rt.frames.ids.lock().unwrap().push(3);

        let input = rt.submit("t-1", "open explorer", "api");
        assert_eq!(input.task_id, "t-1");
        assert_eq!(input.transcript, "open explorer");
        assert_eq!(input.shots, vec![shot]);

        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("user_turn"), "{text}");
        assert!(text.contains("open explorer"), "{text}");
        assert!(text.contains("\"source\":\"api\"") || text.contains("api"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fake_shot(id: u32, png: &[u8]) -> Shot {
        let monitor = lh_perceive::monitors::Monitor { id, left: 0, top: 0, width: 1920, height: 1080, primary: false, scale: 1.0 };
        Shot { monitor, w: 1280, h: 720, jpeg: png.to_vec(), gray: None }
    }

    #[test]
    fn frame_store_orders_by_monitor_and_serves_provider() {
        let store = FrameStore::new();
        assert!(store.shots().is_empty());
        assert!(<FrameStore as FrameProvider>::latest_jpeg(&store, 0).is_none());
        store.frames.lock().unwrap().insert(1, fake_shot(1, b"B"));
        store.frames.lock().unwrap().insert(0, fake_shot(0, b"A"));
        *store.ids.lock().unwrap() = vec![0, 1];
        let pngs: Vec<Vec<u8>> = store.shots().into_iter().map(|s| s.jpeg).collect();
        assert_eq!(pngs, vec![b"A".to_vec(), b"B".to_vec()]);
        assert_eq!(
            <FrameStore as FrameProvider>::monitor_ids(&store),
            vec![0, 1]
        );
        assert_eq!(
            <FrameStore as FrameProvider>::latest_jpeg(&store, 1),
            Some(b"B".to_vec())
        );
    }

    #[test]
    fn png_encoding_matches_dims() {
        // 2x2 RGBA: red, green, blue, white.
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let png = encode_png(&rgba, 2, 2).unwrap();
        assert_eq!(&png[1..4], b"PNG", "png magic");
        // Wrong dims are refused, not silently truncated.
        assert!(encode_png(&rgba, 3, 3).is_err());
    }

    /// "basalt" used to go out as the model id; the escalation got the local
    /// model's name; video was declared though nothing sends it.
    #[test]
    fn model_ids_cloud_lines_and_capabilities() {
        let mut s = AppSettings::default();
        assert_eq!(
            model_choice(&s).unwrap(),
            ModelChoice::Served { base_url: DEFAULT_BASALT_URL.to_string() }
        );
        s.model = Some("Qwen4-35B".into());
        assert_eq!(model_choice(&s).unwrap(), ModelChoice::Named("Qwen4-35B".into()));
        s.model = None;
        s.backend = "openai_compatible".into();
        s.base_url = Some("http://127.0.0.1:1234".into());
        assert!(model_choice(&s).unwrap_err().contains("needs a model name"), "never guess on a server that loads on demand");

        assert_eq!(escalation_settings().model, None);
        // Basalt declares video (the server's own report then decides);
        // any other server does not until it is known to read it.
        assert!(settings_to_backend(&AppSettings::default()).video);
        assert!(!settings_to_backend(&s).video, "openai_compatible");

        assert_eq!(cloud_endpoint(&AppSettings::default()), None, "local Basalt is not cloud");
        s.base_url = Some("http://192.168.1.20:1234/v1".into());
        assert_eq!(cloud_endpoint(&s).as_deref(), Some("http://192.168.1.20:1234/v1"), "the LAN leaves the machine");
        s.backend = "anthropic".into();
        s.base_url = None;
        assert_eq!(cloud_endpoint(&s).as_deref(), Some("https://api.anthropic.com"));
        for local in ["http://localhost:8091", "http://127.0.0.1:8091/v1", "http://[::1]:8091"] {
            assert!(is_loopback(local), "{local}");
        }
        assert!(!is_loopback("http://127example.com"), "a host named like loopback is not");
    }

    /// Every v1 suite file is a valid --script for the app.
    #[test]
    fn the_app_reads_every_suite_task_as_a_script() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../harness/suite/v1");
        let mut seen = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "toml") {
                let script = parse_script(&std::fs::read_to_string(&path).unwrap()).unwrap();
                assert!(!script.id.is_empty() && !script.spoken.is_empty(), "{}", path.display());
                seen += 1;
            }
        }
        assert_eq!(seen, 5);
        assert!(parse_script("id = \"x\"").unwrap_err().contains("spoken"));
    }

    /// /task used to say ok while halted; the task then never ran.
    /// A runtime whose screen loop points at a closed port: a task that reaches
    /// it fails at once, with no model server asked anything.
    fn dead_server_rt(tag: &str, litetui: crate::litetui::LiteTuiSettings) -> (Arc<Runtime>, Arc<Log>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("lh-app-rt-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("rt-test", &dir).unwrap());
        let safety = Safety::new(log.clone(), Some("t-rt".into()));
        let settings = AppSettings { base_url: Some("http://127.0.0.1:9".into()), litetui, ..AppSettings::default() };
        let rt = Runtime::new(log.clone(), safety, settings, dir.join("settings.json")).expect("runtime builds offline");
        (rt, log, dir)
    }

    fn lines_for<'a>(text: &'a str, task: &str) -> Vec<&'a str> {
        let id = format!("\"task_id\":\"{task}\"");
        text.lines().filter(|l| l.contains(&id)).collect()
    }

    /// Clause 5: LiteTUI first; the screen loop only takes what it hands over.
    #[test]
    fn litetui_goes_first_and_the_screen_loop_takes_only_the_handover() {
        let (rt, log, dir) = dead_server_rt("litetui-first", Default::default());
        let screen = rt.loop_cell.read().unwrap().clone();
        let cfg = rt.settings.lock().unwrap().litetui.clone();
        let fake = crate::litetui::fake_launcher;

        let out = rt.run_litetui_first(&screen, fake(), &cfg, "auto", rt.submit("lt-1", "list my files", "test")).unwrap();
        assert!(matches!(&out, TaskOutcome::Completed { text } if text.starts_with("done: list my files")), "{out:?}");
        // The conversation is kept for the next task and the next launch.
        assert_eq!(rt.settings.lock().unwrap().litetui.conversation.as_deref(), Some("convo-new"));
        assert!(std::fs::read_to_string(&rt.settings_path).unwrap().contains("convo-new"));

        let cfg = rt.settings.lock().unwrap().litetui.clone();
        let out = rt.run_litetui_first(&screen, fake(), &cfg, "confirm", rt.submit("lt-2", "save it on screen", "test")).unwrap();
        // The screen loop ran it (and failed on the closed port, asking nobody).
        assert!(matches!(&out, TaskOutcome::Failed { .. }), "{out:?}");

        let text = std::fs::read_to_string(log.path()).unwrap();
        let one = lines_for(&text, "lt-1").join("\n");
        assert!(one.contains("\"via\":\"litetui\"") && one.contains("\"outcome\":\"pass\""), "{one}");
        assert!(!one.contains("\"task_start\""), "the screen loop never started for lt-1: {one}");
        let two = lines_for(&text, "lt-2").join("\n");
        assert!(two.contains("\"litetui_handoff\"") && two.contains("click Save in the Paint window"), "{two}");
        assert!(two.contains("\"task_start\""), "the screen loop took the handover: {two}");
        assert!(!rt.loop_cell.read().unwrap().is_busy(), "busy is released");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Clause 4 + Sentinel 0eefa313: no LiteTUI -> say so with the install;
    /// the setting picks the screen loop (default) or a refusal. No install.
    #[test]
    fn without_litetui_the_setting_decides_and_the_install_is_named() {
        if std::env::var_os("LITEHANDS_LITETUI").is_some() {
            return; // an explicit launcher overrides the missing path
        }
        let missing = crate::litetui::LiteTuiSettings { path: Some("Z:\\nowhere\\litetui.exe".into()), ..Default::default() };
        let (rt, log, dir) = dead_server_rt("litetui-missing", missing);
        let out = rt.run_task(rt.submit("lm-1", "hello", "test")).unwrap();
        assert!(matches!(out, TaskOutcome::Failed { .. }), "the screen loop ran it: {out:?}");
        rt.set_litetui(&json!({ "when_missing": "refuse" })).unwrap();
        let err = rt.run_task(rt.submit("lm-2", "hello", "test")).unwrap_err();
        assert!(err.contains("pip install litetui") && err.contains("litesuite.dev/apps/litetui"), "{err}");
        assert!(rt.set_litetui(&json!({ "when_missing": "sometimes" })).is_err());
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(text.matches("\"litetui_missing\"").count(), 2, "{text}");
        assert!(lines_for(&text, "lm-2").iter().all(|l| !l.contains("\"task_start\"")), "refused: no screen task");
        let saved = std::fs::read_to_string(&rt.settings_path).unwrap();
        assert!(saved.contains("\"when_missing\": \"refuse\""), "{saved}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_halted_runtime_refuses_tasks_and_asks_no_server() {
        let (rt, log, dir) = test_rt("halted");
        rt.accepts_tasks().unwrap();
        rt.safety.halt("test").unwrap();
        let err = rt.accepts_tasks().unwrap_err();
        assert!(err.contains("halted") && err.contains("resume"), "{err}");
        // Even when run directly, the task ends at once as halted: the
        // default Basalt backend is not asked for its model.
        assert_eq!(rt.run_now("t-h", "go", "test").unwrap(), TaskOutcome::Halted);
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("\"outcome\":\"halted\""), "{text}");
        assert!(!text.contains("\"request\""), "no request was made: {text}");
        rt.resume("test").unwrap();
        rt.accepts_tasks().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A spoken "yes" reaches the runner's pending slot. (Spoken "resume"
    /// goes to Runtime::resume, which re-arms the real keyboard hook, so no
    /// ungated test calls it.)
    #[test]
    fn voice_sink_answers_through_the_runner() {
        let (rt, _log, dir) = test_rt("voice-sink");
        let sink = VoiceSink { rt: rt.clone(), local_lane: true };
        assert!(sink.answer(true).unwrap_err().contains("nothing is waiting"));
        rt.apply_mode(json!({ "act": "confirm" })).unwrap();
        let runner = rt.runner.clone();
        // Typing is the one action whose input never reaches SendInput here:
        // the answer is "no", so nothing is typed.
        let typing = std::thread::spawn(move || runner.type_text("x"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while rt.runner.pending().is_none() {
            assert!(std::time::Instant::now() < deadline, "nothing became pending");
            std::thread::sleep(Duration::from_millis(5));
        }
        sink.answer(false).unwrap();
        assert!(typing.join().unwrap().unwrap_err().contains("declined"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Idea #4: a spoken exact phrase goes through the runner (here: waits
    /// for a yes in Confirm mode, is declined, so nothing is pressed); any
    /// other text is left for the model.
    #[test]
    fn a_spoken_lane_phrase_acts_through_the_runner_without_the_model() {
        let (rt, log, dir) = test_rt("voice-lane");
        rt.apply_mode(json!({ "act": "confirm" })).unwrap();
        assert!(!rt.try_local("open notepad"), "not a lane phrase");
        let sink = VoiceSink { rt: rt.clone(), local_lane: true };
        sink.submit_turn("Next tab.".to_string(), TurnSource::Voice);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let pending = loop {
            if let Some(p) = rt.runner.pending() {
                break p;
            }
            assert!(std::time::Instant::now() < deadline, "nothing became pending");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(pending.kind, "key");
        sink.answer(false).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let text = loop {
            let text = std::fs::read_to_string(log.path()).unwrap();
            if text.contains("local_done") {
                break text;
            }
            assert!(std::time::Instant::now() < deadline, "no local_done: {text}");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(text.contains("local_command") && text.contains("\"ok\":false"), "{text}");
        assert!(!text.contains("user_turn"), "the model got no turn: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_kind_parsing() {
        assert_eq!(parse_backend_kind("basalt").unwrap(), BackendKind::Basalt);
        assert_eq!(
            parse_backend_kind("openai_compatible").unwrap(),
            BackendKind::OpenAiCompatible
        );
        assert_eq!(
            parse_backend_kind("claude_cli").unwrap(),
            BackendKind::ClaudeCli
        );
        assert!(parse_backend_kind("GPT5").is_err());
    }

    /// Sentinel e16cf09d: a new customer starts with the microphone off and
    /// with "ask first"; a settings file that is there already stays as it is.
    #[test]
    fn a_new_user_starts_safe_and_an_existing_settings_file_is_left_alone() {
        let dir = std::env::temp_dir().join("lh-app-newuser");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");

        let fresh = AppSettings::load(&path);
        assert_eq!((fresh.listen.as_str(), fresh.act.as_str()), ("off", "confirm"), "no file yet");
        assert_eq!(fresh.work_folder, None);

        std::fs::write(&path, b"{not json").unwrap();
        let broken = AppSettings::load(&path);
        assert_eq!((broken.listen.as_str(), broken.act.as_str()), ("off", "confirm"), "a broken file");

        // A settings file as 2.0.0 wrote it, with the open settings its owner chose.
        std::fs::write(
            &path,
            r#"{"backend":"basalt","base_url":null,"model":null,"hard_step_claude":false,"listen":"always","act":"auto","control_port":7480,"vision":"auto","video_max_frames":16}"#,
        )
        .unwrap();
        let old = AppSettings::load(&path);
        assert_eq!((old.listen.as_str(), old.act.as_str()), ("always", "auto"), "his own file is not touched");
        assert_eq!(parse_act(&fresh.act), Mode::Confirm);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listening_off_and_the_named_folder_go_through_the_mode_command() {
        let (rt, _log, dir) = test_rt("safety-modes");
        // A test runtime was never told it may use the microphone, so none of
        // this opens one.
        assert_eq!(rt.apply_mode(json!({ "listen": "off" })).unwrap().listen, "off");
        assert!(!rt.microphone_open());
        assert_eq!(rt.apply_mode(json!({ "listen": "always" })).unwrap().listen, "always");
        assert!(!rt.microphone_open(), "a test never opens the microphone");

        let missing = dir.join("nope").display().to_string();
        let err = rt.apply_mode(json!({ "work_folder": missing })).unwrap_err();
        assert!(err.contains("is not a folder"), "{err}");
        assert!(rt.runner.file_risk(&dir.join("x.txt")).is_some(), "no folder named: every file asks");

        let named = dir.display().to_string();
        let snap = rt.apply_mode(json!({ "work_folder": named })).unwrap();
        assert_eq!(snap.work_folder.as_deref(), Some(dir.display().to_string().as_str()));
        assert!(rt.runner.file_risk(&dir.join("x.txt")).is_none(), "inside the named folder");
        assert!(rt.runner.file_risk(Path::new(r"C:\Windows\win.ini")).is_some(), "outside it");
        assert_eq!(AppSettings::load(&rt.settings_path).work_folder, snap.work_folder, "saved");

        let snap = rt.apply_mode(json!({ "work_folder": null })).unwrap();
        assert_eq!(snap.work_folder, None);
        assert!(rt.runner.file_risk(&dir.join("x.txt")).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}