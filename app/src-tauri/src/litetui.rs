//! LiteTUI does the tool calling (0.1.1).
//!
//! Ryan, 2026-12-17 (via Sentinel a0a2a47f): "for the tool calling end, we
//! just tell them that they should have light TUI installed as well ... for
//! all the calling tools first, we just run it all through light TUI ... We
//! already have everything built." And (f74b049f): "have a dedicated
//! Light-Hands agent in Light2Y that can have persistent memory, can compact
//! and everything like that."
//!
//! So LiteHands builds no tool harness of its own here. It runs one headless
//! `litetui --rpc` child under the agent home named [`AGENT_NAME`] (LiteTUI's
//! own `LITETUI_SEAT_NAME`), resumes that agent's one conversation across tasks
//! and restarts (`--convo`), and sends each task as a prompt in it. LiteTUI's
//! loop, tools, memory files and compaction do the rest. A reply that ends in
//! [`SCREEN_MARKER`] hands the screen part to LiteHands' own loop, the last
//! resort.
//!
//! The model is whatever the user picked in LiteTUI: nothing here names one.
//! A headless `--rpc` child never starts a model engine (LiteTUI
//! `engine_autostart.py`: "A PERSON AT THE KEYBOARD ONLY").

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use lh_act::safety::Safety;
use lh_log::{Log, Stage};

/// The LiteTUI agent home LiteHands talks to.
pub const AGENT_NAME: &str = "LiteHands";
/// The last line of a reply that hands the rest to the screen.
pub const SCREEN_MARKER: &str = "LITEHANDS_SCREEN:";
pub const INSTALL_COMMAND: &str = "pip install litetui";
pub const INSTALL_URL: &str = "https://litesuite.dev/apps/litetui";
/// What the docs and Settings recommend (Ryan: "prefer Qwen 4").
pub const RECOMMENDED_MODEL: &str = "Qwen 4";
/// LiteTUI's `ready` took about 11 s on this box (LiteTUI app.py ~6539).
const READY_TIMEOUT: Duration = Duration::from_secs(120);
/// After a compaction inside a turn, LiteTUI ends the turn and resumes it
/// with a new one: wait this long for that resume before calling it done.
const RESUME_GRACE: Duration = Duration::from_millis(1500);
const POLL: Duration = Duration::from_millis(50);

/// LiteHands' instructions to its agent in LiteTUI.
pub const SYSTEM_PROMPT: &str = "\
You are LiteHands' agent, running inside LiteTUI. LiteHands is a Windows app the user talks to; \
each of their requests reaches you as a message in this one long conversation.\n\
\n\
Do every request with your own tools first: the shell, files, the web and any MCP tools you have. \
Keep replies short and plain, because LiteHands reads them aloud.\n\
\n\
Some requests can only be done on the screen: clicking or typing in another program's window, \
or reading something that is only visible on screen. Do not try those with your tools. Do any part \
your tools can do, say briefly what you did, and end the reply with one line exactly like this:\n\
LITEHANDS_SCREEN: <one sentence saying what to do on the screen>\n\
LiteHands then does that part itself with the mouse and keyboard.\n\
\n\
Do not ask the user questions with a form. If you need something from them, say so in your reply.";

fn yes() -> bool {
    true
}

fn default_when_missing() -> String {
    "screen".into()
}

/// Settings > LiteTUI, persisted in the app's settings.json.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LiteTuiSettings {
    /// Tasks go to LiteTUI first.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// screen | refuse: what a task does when LiteTUI is not installed
    /// (Sentinel 0eefa313: "a setting (default: run on the screen loop)").
    #[serde(default = "default_when_missing")]
    pub when_missing: String,
    /// The `litetui` launcher; empty means "find it on PATH".
    #[serde(default)]
    pub path: Option<String>,
    /// The LiteHands agent's conversation, resumed across tasks and restarts.
    #[serde(default)]
    pub conversation: Option<String>,
}

impl Default for LiteTuiSettings {
    fn default() -> Self {
        Self { enabled: true, when_missing: default_when_missing(), path: None, conversation: None }
    }
}

impl LiteTuiSettings {
    pub fn validate(&self) -> Result<(), String> {
        match self.when_missing.as_str() {
            "screen" | "refuse" => Ok(()),
            other => Err(format!("when_missing must be screen|refuse, got {other}")),
        }
    }
}

/// The `litetui` launcher: `LITEHANDS_LITETUI`, then the settings path, then
/// PATH (`litetui.exe`, `.cmd`, `.bat`).
pub fn find(configured: Option<&str>) -> Option<PathBuf> {
    let env = std::env::var("LITEHANDS_LITETUI").ok();
    find_in(env.as_deref().or(configured), std::env::var_os("PATH").as_deref())
}

/// [`find`] with its inputs given, so it is tested without touching the
/// process environment.
pub fn find_in(explicit: Option<&str>, path_var: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(p) = explicit.map(str::trim).filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let dirs = std::env::split_paths(path_var?).collect::<Vec<_>>();
    dirs.iter().find_map(|d| {
        ["litetui.exe", "litetui.cmd", "litetui.bat"]
            .iter()
            .map(|n| d.join(n))
            .find(|p| p.is_file())
    })
}

/// GET /litetui: whether it is installed, and what to do if not.
pub fn status_json(s: &LiteTuiSettings) -> Value {
    let found = find(s.path.as_deref());
    json!({
        "found": found.is_some(),
        "path": found.map(|p| p.display().to_string()),
        "enabled": s.enabled,
        "when_missing": s.when_missing,
        "agent": AGENT_NAME,
        "conversation": s.conversation,
        "install_command": INSTALL_COMMAND,
        "install_url": INSTALL_URL,
        "recommended_model": RECOMMENDED_MODEL,
    })
}

/// What one LiteTUI turn came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// LiteTUI did it; the reply text.
    Done(String),
    /// LiteTUI handed the screen part over: what it did, and the step.
    Screen { done: String, step: String },
    Halted,
    Failed(String),
}

/// Split a final reply on [`SCREEN_MARKER`] (its last such line wins).
pub fn read_reply(text: &str) -> Outcome {
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().rposition(|l| l.trim_start().starts_with(SCREEN_MARKER));
    match at {
        Some(i) => Outcome::Screen {
            done: lines[..i].join("\n").trim().to_string(),
            step: lines[i].trim_start()[SCREEN_MARKER.len()..].trim().to_string(),
        },
        None => Outcome::Done(text.trim().to_string()),
    }
}

/// How the child is started: the launcher, plus arguments before ours (a
/// test runs a Python fake as `python fake.py`).
#[derive(Clone, Debug)]
pub struct Launcher {
    pub program: PathBuf,
    pub prefix: Vec<String>,
}

impl Launcher {
    pub fn of(program: PathBuf) -> Self {
        Self { program, prefix: Vec::new() }
    }
}

struct Running {
    proc: Child,
    stdin: ChildStdin,
    events: Receiver<Value>,
    conversation: Option<String>,
    launcher: PathBuf,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "{}", json!({ "type": "shutdown" }));
        let _ = self.stdin.flush();
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            if matches!(self.proc.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(POLL);
        }
        let _ = self.proc.kill();
        let _ = self.proc.wait();
    }
}

/// The one LiteTUI child LiteHands keeps for its agent.
pub struct LiteTui {
    log: Arc<Log>,
    safety: Arc<Safety>,
    /// Where the system prompt file and the child's stderr log go.
    dir: PathBuf,
    child: Mutex<Option<Running>>,
    next_id: AtomicU64,
    /// Written by the halt hook while a turn runs.
    abort_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl LiteTui {
    pub fn new(log: Arc<Log>, safety: Arc<Safety>, dir: PathBuf) -> Arc<Self> {
        let me = Arc::new(Self {
            log,
            safety: safety.clone(),
            dir,
            child: Mutex::new(None),
            next_id: AtomicU64::new(1),
            abort_tx: Mutex::new(None),
        });
        // A halt (Shift+Esc, spoken stop) reaches a running LiteTUI turn at once.
        let weak = Arc::downgrade(&me);
        safety.add_hook(Arc::new(move |_| {
            if let Some(me) = weak.upgrade() {
                if let Some(tx) = me.abort_tx.lock().unwrap().as_ref() {
                    let _ = tx.send(());
                }
            }
        }));
        me
    }

    fn emit(&self, task_id: &str, event: &str, data: Value) {
        let _ = self.log.emit_task(task_id, Stage::Task, event, data);
    }

    /// Start the child under the LiteHands agent, resuming `conversation`.
    fn start(&self, launcher: &Launcher, conversation: Option<&str>) -> Result<Running, String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("litetui dir: {e}"))?;
        let prompt = self.dir.join("litetui-system.md");
        std::fs::write(&prompt, SYSTEM_PROMPT).map_err(|e| format!("litetui prompt: {e}"))?;
        let stderr = std::fs::File::create(self.dir.join("litetui-stderr.log"))
            .map_err(|e| format!("litetui stderr log: {e}"))?;
        let mut cmd = Command::new(&launcher.program);
        cmd.args(&launcher.prefix)
            .arg("--rpc")
            .arg("--system-prompt-file")
            .arg(&prompt);
        if let Some(c) = conversation {
            cmd.arg("--convo").arg(c);
        }
        cmd.env("LITETUI_SEAT_NAME", AGENT_NAME)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut proc = cmd.spawn().map_err(|e| format!("start {}: {e}", launcher.program.display()))?;
        let stdin = proc.stdin.take().ok_or("litetui: no stdin")?;
        let stdout = proc.stdout.take().ok_or("litetui: no stdout")?;
        let (tx, events) = channel();
        std::thread::Builder::new()
            .name("lh-litetui-out".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                        if tx.send(v).is_err() {
                            return;
                        }
                    }
                }
                let _ = tx.send(json!({ "type": "__exit" }));
            })
            .map_err(|e| format!("litetui reader: {e}"))?;
        let mut running = Running { proc, stdin, events, conversation: None, launcher: launcher.program.clone() };
        let until = Instant::now() + READY_TIMEOUT;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("LiteTUI was not ready within {READY_TIMEOUT:?}"));
            }
            match running.events.recv_timeout(left.min(Duration::from_millis(500))) {
                Ok(v) if v["type"] == "ready" => {
                    if v["launch_status"] == "blocked" {
                        return Err(format!("LiteTUI refused the launch: {}", v["launch_error"].as_str().unwrap_or("?")));
                    }
                    running.conversation = v["conversation_id"].as_str().map(str::to_string);
                    let _ = self.log.emit(
                        Stage::Task,
                        "litetui_ready",
                        json!({
                            "conversation": running.conversation,
                            "model": v["model"],
                            "backend": v["backend"],
                            "version": v["version"],
                            "tool_profile": v["tool_profile"],
                        }),
                    );
                    return Ok(running);
                }
                Ok(v) if v["type"] == "__exit" => {
                    let code = running.proc.wait().ok().and_then(|s| s.code());
                    return Err(format!("LiteTUI exited before it was ready (code {code:?}); see litetui-stderr.log"));
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err("LiteTUI's output closed".into()),
            }
        }
    }

    /// Make sure the child runs; resume `conversation`, or start a new one in
    /// the same agent home when that conversation is gone.
    fn ensure(&self, launcher: &Launcher, conversation: Option<&str>) -> Result<(), String> {
        let mut slot = self.child.lock().unwrap();
        let alive = slot.as_mut().is_some_and(|r| {
            matches!(r.proc.try_wait(), Ok(None)) && r.launcher == launcher.program
        });
        if alive {
            return Ok(());
        }
        *slot = None;
        let started = match self.start(launcher, conversation) {
            Err(e) if conversation.is_some() => {
                let _ = self.log.emit(
                    Stage::Task,
                    "litetui_resume_failed",
                    json!({ "conversation": conversation, "error": e }),
                );
                self.start(launcher, None)
            }
            other => other,
        }?;
        *slot = Some(started);
        Ok(())
    }

    /// The conversation the child is in (to keep in settings).
    pub fn conversation(&self) -> Option<String> {
        self.child.lock().unwrap().as_ref().and_then(|r| r.conversation.clone())
    }

    fn send(stdin: &mut ChildStdin, v: &Value) -> Result<(), String> {
        writeln!(stdin, "{v}").and_then(|_| stdin.flush()).map_err(|e| format!("write to LiteTUI: {e}"))
    }

    /// Run one task as a prompt in the agent's conversation. `profile` is
    /// LiteTUI's tool profile for this turn; `confirm` answers a tool approval
    /// LiteTUI asks for (LiteHands' own yes, the one its screen actions use).
    pub fn run(
        &self,
        launcher: &Launcher,
        conversation: Option<&str>,
        task_id: &str,
        transcript: &str,
        profile: &str,
        confirm: &dyn Fn(&str) -> Result<(), String>,
    ) -> Outcome {
        if self.safety.is_halted() {
            return Outcome::Halted;
        }
        if let Err(e) = self.ensure(launcher, conversation) {
            return Outcome::Failed(e);
        }
        let (abort_tx, abort_rx) = channel();
        *self.abort_tx.lock().unwrap() = Some(abort_tx);
        let out = self.turn(task_id, transcript, profile, confirm, &abort_rx);
        *self.abort_tx.lock().unwrap() = None;
        if matches!(out, Outcome::Failed(_)) {
            // A child in an unknown state is not reused.
            let mut slot = self.child.lock().unwrap();
            if slot.as_mut().is_some_and(|r| !matches!(r.proc.try_wait(), Ok(None))) {
                *slot = None;
            }
        }
        out
    }

    fn turn(
        &self,
        task_id: &str,
        transcript: &str,
        profile: &str,
        confirm: &dyn Fn(&str) -> Result<(), String>,
        abort: &Receiver<()>,
    ) -> Outcome {
        let mut guard = self.child.lock().unwrap();
        let Some(r) = guard.as_mut() else { return Outcome::Failed("LiteTUI is not running".into()) };
        let id = format!("lh-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let prompt = json!({ "type": "prompt", "id": id, "message": transcript, "tool_profile": profile });
        if let Err(e) = Self::send(&mut r.stdin, &prompt) {
            return Outcome::Failed(e);
        }
        self.emit(task_id, "litetui_prompt", json!({ "profile": profile, "conversation": r.conversation }));
        let mut text = String::new();
        let mut compacted = false;
        let mut ended_at: Option<Instant> = None;
        let mut aborted = false;
        loop {
            if !aborted && (abort.try_recv().is_ok() || self.safety.is_halted()) {
                aborted = true;
                let _ = Self::send(&mut r.stdin, &json!({ "type": "abort", "id": format!("{id}-abort") }));
                self.emit(task_id, "litetui_abort", json!({}));
            }
            if let Some(t) = ended_at {
                if t.elapsed() >= RESUME_GRACE {
                    return read_reply(&text);
                }
            }
            let v = match r.events.recv_timeout(POLL) {
                Ok(v) => v,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Outcome::Failed("LiteTUI's output closed".into()),
            };
            match v["type"].as_str().unwrap_or("") {
                "response" if v["id"] == json!(id) && v["ok"] == false => {
                    return Outcome::Failed(format!("LiteTUI refused the task: {}", v["error"].as_str().unwrap_or("?")));
                }
                "submit_refused" => {
                    return Outcome::Failed(format!("LiteTUI refused the task: {}", v["reason"].as_str().unwrap_or("?")));
                }
                "turn_start" if ended_at.is_some() => {
                    // The turn resumed after a compaction: keep reading.
                    ended_at = None;
                }
                "text_delta" => text.push_str(v["text"].as_str().unwrap_or("")),
                "tool_call" => self.emit(task_id, "litetui_tool", json!({ "name": v["name"] })),
                "compaction" => {
                    compacted = true;
                    self.emit(task_id, "litetui_compaction", json!({ "reason": v["reason"], "tokens_before": v["tokens_before"], "tokens_after": v["tokens_after"] }));
                }
                "tool_approval_requested" => {
                    let summary = format!("LiteTUI {}: {}", v["tool"].as_str().unwrap_or("tool"), v["input"]);
                    let allow = !aborted && confirm(&summary).is_ok();
                    self.emit(task_id, "litetui_approval", json!({ "tool": v["tool"], "allow": allow }));
                    let reply = json!({ "type": "approve", "id": format!("{id}-ap"), "approval_id": v["id"], "allow": allow });
                    if let Err(e) = Self::send(&mut r.stdin, &reply) {
                        return Outcome::Failed(e);
                    }
                }
                "user_input_requested" => {
                    // LiteHands has no form to show; the prompt says to ask in words.
                    let reply = json!({ "type": "answer", "id": format!("{id}-ask"), "ask_id": v["id"], "action": "cancel" });
                    if let Err(e) = Self::send(&mut r.stdin, &reply) {
                        return Outcome::Failed(e);
                    }
                }
                "turn_end" => {
                    let reason = v["stopReason"].as_str().unwrap_or("stop");
                    match reason {
                        "stop" if compacted => ended_at = Some(Instant::now()),
                        "stop" => return read_reply(&text),
                        "cancelled" | "approval" if aborted => return Outcome::Halted,
                        _ => {
                            let why = v["error"].as_str().map(str::to_string).unwrap_or_else(|| reason.to_string());
                            return Outcome::Failed(format!("LiteTUI's turn ended: {why}"));
                        }
                    }
                }
                "__exit" => {
                    *guard = None;
                    return if aborted { Outcome::Halted } else { Outcome::Failed("LiteTUI exited during the task".into()) };
                }
                _ => {}
            }
        }
    }
}

/// LiteHands' act mode as LiteTUI's tool profile: Auto acts without asking,
/// Confirm asks before anything that runs or writes.
pub fn profile_for(act: &str) -> &'static str {
    if act == "confirm" { "strict" } else { "autonomous" }
}

/// The task the screen loop gets after LiteTUI handed over.
pub fn screen_task(transcript: &str, done: &str, step: &str) -> String {
    let mut t = format!("{transcript}\n\n(LiteTUI already worked on this with its tools.");
    if !done.is_empty() {
        t.push_str(&format!(" It said: {done}"));
    }
    t.push_str(&format!(" What is left for the screen: {step})"));
    t
}

/// tests/fixtures/fake_litetui.py run by `python`: the wire, no model.
#[cfg(test)]
pub(crate) fn fake_launcher() -> Launcher {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_litetui.py");
    Launcher { program: PathBuf::from("python"), prefix: vec![script.display().to_string()] }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_without_the_marker_is_done_and_the_last_marker_line_wins() {
        assert_eq!(read_reply("  Saved the file.\n"), Outcome::Done("Saved the file.".into()));
        assert_eq!(
            read_reply("Opened the folder.\nLITEHANDS_SCREEN: click Save in Paint"),
            Outcome::Screen { done: "Opened the folder.".into(), step: "click Save in Paint".into() }
        );
        assert_eq!(
            read_reply("LITEHANDS_SCREEN: first\nmore\n  LITEHANDS_SCREEN: second "),
            Outcome::Screen { done: "LITEHANDS_SCREEN: first\nmore".into(), step: "second".into() }
        );
    }

    #[test]
    fn find_takes_an_explicit_path_then_searches_path_and_finds_a_cmd() {
        let d = std::env::temp_dir().join(format!("lh-litetui-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (empty, with) = (d.join("empty"), d.join("bin"));
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&with).unwrap();
        std::fs::write(with.join("litetui.cmd"), "@echo off\n").unwrap();
        let path = std::env::join_paths([&empty, &with]).unwrap();
        // Control: the empty folder alone finds nothing.
        let only_empty = std::env::join_paths([&empty]).unwrap();
        assert_eq!(find_in(None, Some(&only_empty)), None);
        assert_eq!(find_in(None, Some(&path)), Some(with.join("litetui.cmd")));
        assert_eq!(find_in(Some(" "), Some(&path)), Some(with.join("litetui.cmd")));
        // An explicit path that does not exist is not silently replaced.
        assert_eq!(find_in(Some(d.join("nope.exe").to_str().unwrap()), Some(&path)), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn settings_default_to_on_and_the_screen_loop_when_missing() {
        let s: LiteTuiSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, LiteTuiSettings::default());
        assert!(s.enabled);
        assert_eq!(s.when_missing, "screen");
        assert!(LiteTuiSettings { when_missing: "refuse".into(), ..s.clone() }.validate().is_ok());
        assert!(LiteTuiSettings { when_missing: "maybe".into(), ..s }.validate().is_err());
        assert_eq!(profile_for("auto"), "autonomous");
        assert_eq!(profile_for("confirm"), "strict");
    }

    // -- the wire, against tests/fixtures/fake_litetui.py (no model, no tools) --

    fn fake() -> Launcher {
        fake_launcher()
    }

    fn client(tag: &str) -> (Arc<LiteTui>, Arc<Safety>, Arc<Log>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("lh-litetui-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("litetui-test", &dir).unwrap());
        let safety = Safety::new(log.clone(), Some(format!("t-{tag}")));
        (LiteTui::new(log.clone(), safety.clone(), dir.clone()), safety, log, dir)
    }

    fn no(_: &str) -> Result<(), String> {
        Err("declined".into())
    }

    fn ok(_: &str) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn one_agent_one_conversation_across_tasks_and_restarts() {
        let (tui, _s, _log, dir) = client("convo");
        let first = tui.run(&fake(), None, "t1", "list my files", "autonomous", &ok);
        let Outcome::Done(text) = first else { panic!("{first:?}") };
        // Under the LiteHands agent, headless, with our prompt, and no model named.
        assert!(text.contains("seat LiteHands"), "{text}");
        assert!(text.contains("flags --rpc --system-prompt-file"), "{text}");
        assert!(!text.contains("--model") && !text.contains("--convo"), "{text}");
        assert!(text.contains("marker True") && text.contains("profile autonomous"), "{text}");
        assert_eq!(tui.conversation().as_deref(), Some("convo-new"));
        // The next task is the next turn of the SAME conversation, not a new child.
        let Outcome::Done(second) = tui.run(&fake(), None, "t2", "again", "strict", &ok) else { panic!() };
        assert!(second.contains("turn 2") && second.contains("profile strict"), "{second}");
        // An app restart resumes the saved conversation.
        drop(tui);
        let (tui, _s2, _l2, dir2) = client("convo-restart");
        let Outcome::Done(resumed) = tui.run(&fake(), Some("convo-new"), "t3", "hi", "autonomous", &ok) else { panic!() };
        assert!(resumed.contains("convo convo-new") && resumed.contains("--convo") && resumed.contains("turn 1"), "{resumed}");
        for d in [dir, dir2] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn a_lost_conversation_starts_a_new_one_in_the_same_agent() {
        let (tui, _s, log, dir) = client("lost");
        let out = tui.run(&fake(), Some("missing"), "t1", "hello", "autonomous", &ok);
        assert!(matches!(&out, Outcome::Done(t) if t.contains("convo convo-new") && t.contains("seat LiteHands")), "{out:?}");
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("litetui_resume_failed"), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_screen_marker_hands_over_and_approvals_get_litehands_yes() {
        let (tui, _s, log, dir) = client("handoff");
        assert_eq!(
            tui.run(&fake(), None, "t1", "save it on screen", "autonomous", &ok),
            Outcome::Screen { done: "Found the file.".into(), step: "click Save in the Paint window".into() }
        );
        assert_eq!(tui.run(&fake(), None, "t2", "approve this", "strict", &ok), Outcome::Done("allow=True id=ap-1".into()));
        assert_eq!(tui.run(&fake(), None, "t3", "approve this", "strict", &no), Outcome::Done("allow=False id=ap-1".into()));
        assert_eq!(tui.run(&fake(), None, "t4", "ask me", "autonomous", &ok), Outcome::Done("answer=cancel id=ask-1".into()));
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("\"litetui_tool\"") && text.contains("\"litetui_approval\""), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_compaction_mid_turn_keeps_the_task_and_failures_are_reported() {
        let (tui, _s, log, dir) = client("compact");
        assert_eq!(tui.run(&fake(), None, "t1", "compact please", "autonomous", &ok), Outcome::Done("part one, part two".into()));
        assert!(std::fs::read_to_string(log.path()).unwrap().contains("litetui_compaction"));
        let failed = tui.run(&fake(), None, "t2", "fail now", "autonomous", &ok);
        assert_eq!(failed, Outcome::Failed("LiteTUI's turn ended: the engine is not serving".into()));
        let died = tui.run(&fake(), None, "t3", "die now", "autonomous", &ok);
        assert_eq!(died, Outcome::Failed("LiteTUI exited during the task".into()));
        // The next task starts a fresh child.
        assert!(matches!(tui.run(&fake(), None, "t4", "hello", "autonomous", &ok), Outcome::Done(_)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_halt_aborts_the_running_turn() {
        let (tui, safety, _log, dir) = client("halt");
        let s = safety.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            let _ = s.halt("test");
        });
        assert_eq!(tui.run(&fake(), None, "t1", "slow job", "autonomous", &ok), Outcome::Halted);
        t.join().unwrap();
        // Halted: nothing new starts.
        assert_eq!(tui.run(&fake(), None, "t2", "hello", "autonomous", &ok), Outcome::Halted);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_status_names_the_install_and_no_model_is_wired() {
        let v = status_json(&LiteTuiSettings { path: Some("Z:\\nowhere\\litetui.exe".into()), ..Default::default() });
        if std::env::var_os("LITEHANDS_LITETUI").is_none() {
            assert_eq!(v["found"], false);
        }
        assert_eq!(v["install_command"], "pip install litetui");
        assert_eq!(v["install_url"], INSTALL_URL);
        assert_eq!(v["agent"], "LiteHands");
        assert_eq!(v["recommended_model"], "Qwen 4");
        assert!(!SYSTEM_PROMPT.to_lowercase().contains("qwen"), "the agent's prompt names no model");
    }
}
