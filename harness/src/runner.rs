//! The run loop: spawn the app per task, tail its log, wait for `task_end`,
//! evaluate checks, collect the receipt.
//!
//! App contract (WS5's `litehands` must honor the same contract as the stub):
//! - argv: `--headless --script <task.toml>`
//! - env `LITEHANDS_LOG_DIR`: where to write the lh-log file (runner-created)
//! - env `LITEHANDS_RUN_ID`: run identifier stamped on every log line
//! - stdin: the line `panic` halts the task (harness `--break panic` stand-in
//!   for Shift+Esc until WS3 wires the real hotkey)
//! - the app logs `voice/speech_end` at injection and `task/task_end` when
//!   the task finishes.

use std::{
    collections::HashSet,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use lh_log::{Entry, Stage, events};
use serde::Serialize;

use crate::{
    checks::{self, CheckReport},
    ledger::{Ledger, OwnedWindow},
    task::{TaskDef, load_suite},
};

const POLL: Duration = Duration::from_millis(50);
/// Extra drain window after `task_end` so trailing lines are not cut off.
const GRACE: Duration = Duration::from_millis(200);
/// The panic promise: from the key to the `halt` line (master plan, D7).
const HALT_LIMIT_MS: i64 = 200;

#[derive(Debug)]
pub struct Options {
    /// Anchors check paths (`{var}`-free relative paths resolve here).
    pub root: PathBuf,
    /// Directory of `*.toml` task files.
    pub suite_dir: PathBuf,
    /// App binary (default `litehands`, resolved on PATH; tests pass the stub).
    pub app: String,
    pub log_dir: PathBuf,
    pub receipts_dir: PathBuf,
    pub repeat: u32,
    /// CLI override for every task's `timeout_s`.
    pub timeout_override: Option<u64>,
    /// `--break panic`: inject a halt mid-task and assert the receipt.
    pub break_panic: bool,
    /// Snapshot the windows open at the start and protect them from the run
    /// (Sentinel 9878ee57). Off only with `--no-window-guard` (runner tests).
    pub protect_windows: bool,
    /// `--only-area l,t,r,b`: a live run beside the user, limited to one
    /// monitor (passed to the app as `LITEHANDS_ONLY_AREA`).
    pub only_area: Option<[i32; 4]>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HaltReport {
    /// Wall-clock ms when the runner wrote `panic` to the app's stdin.
    pub sent_ms: Option<i64>,
    /// `ts` of the `act/halt` line, ms.
    pub halted_ms: Option<i64>,
    /// halted_ms - sent_ms.
    pub latency_ms: Option<i64>,
    /// `act` lines (other than `halt`) written after the halt line. Must be 0.
    pub acts_after: Option<usize>,
    /// Halted, within [`HALT_LIMIT_MS`], with no act line after it.
    pub ok: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct TaskReport {
    pub id: String,
    pub file: String,
    /// The app's own claimed outcome from `task_end` (None = never logged).
    pub app_outcome: Option<String>,
    /// The runner's verdict: checks on disk/geometry decide, not the claim.
    pub verdict: String,
    pub reason: String,
    pub checks: Vec<CheckReport>,
    pub t_speech_end_ms: Option<i64>,
    pub t_first_action_ms: Option<i64>,
    /// t_first_action - t_speech_end.
    pub latency_ms: Option<i64>,
    pub halt: Option<HaltReport>,
    /// Windows this task opened that the harness closed after it, as
    /// "closed|still open <exe> <hwnd> <title>" (Sentinel a32b9b58).
    pub cleanup: Vec<String>,
    /// The screen checks around the task's input actions (ideas #2, #3):
    /// verdict counts, refusals, and the check's own time.
    pub screen_checks: ScreenChecks,
    /// What each model turn was sent and what it took.
    pub turns: Vec<TurnReceipt>,
    /// Live runs: steps skipped because the focus was not the run's own
    /// window on the run's monitor (Sentinel e9f2f9dd: "the skip count per task").
    pub skipped_steps: usize,
    /// Live runs: pauses for the user's own mouse or keyboard input.
    pub human_pauses: usize,
    /// Live runs: what the harness saw (the confirm overlay's place, its answer).
    pub live: Vec<String>,
}

/// Counts of the app's `perceive/change_check` and refusal lines for a task.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ScreenChecks {
    pub near: usize,
    pub elsewhere: usize,
    pub none: usize,
    pub stale_refused: usize,
    pub repeat_refused: usize,
    pub skipped: usize,
    /// Median of each check's total time (capture before, action, looks after).
    pub check_ms_p50: Option<i64>,
}

/// One model turn as the receipt shows it (video priority step 4, Sentinel
/// bf7f3250: "mode_video vs image, segment seconds/frames/bytes, encode ms").
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TurnReceipt {
    pub turn: i64,
    /// "video" when a clip went with this turn's pictures, else "image".
    pub mode: Option<String>,
    /// "stream" (DXGI) or "screenshot" (BitBlt).
    pub source: Option<String>,
    /// Why video was off for the task, when it was asked for.
    pub video_off: Option<String>,
    /// The look's own time (pictures and their JPEGs).
    pub look_ms: Option<i64>,
    /// Sum over the turn's clips.
    pub clip_seconds: f64,
    pub clip_frames: i64,
    pub clip_bytes: i64,
    pub clip_encode_ms: i64,
    pub clips: usize,
    /// The model's side of the turn that read these pictures.
    pub first_token_ms: Option<i64>,
    pub model_ms: Option<i64>,
    pub prompt_tokens: Option<i64>,
}

/// One receipt row per model turn: the pictures/clips the turn was sent
/// (`perceive/turn_media` of turn N) and what the model then took
/// (`model/turn_end` of the request that carried them: turn N).
pub fn turn_receipts(entries: &[Entry]) -> Vec<TurnReceipt> {
    let int = |d: &serde_json::Value, k: &str| d.get(k).and_then(|v| v.as_i64());
    let mut rows: Vec<TurnReceipt> = Vec::new();
    for e in entries {
        let Some(turn) = int(&e.data, "turn") else { continue };
        let row = match rows.iter_mut().find(|r| r.turn == turn) {
            Some(r) => r,
            None => {
                rows.push(TurnReceipt { turn, ..TurnReceipt::default() });
                rows.last_mut().unwrap()
            }
        };
        match (e.stage, e.event.as_str()) {
            (Stage::Perceive, "turn_media") => {
                let s = |k: &str| e.data.get(k).and_then(|v| v.as_str()).map(str::to_string);
                row.mode = s("mode");
                row.source = s("source");
                row.video_off = s("video_off");
                row.look_ms = int(&e.data, "look_ms");
                for c in e.data.get("clips").and_then(|v| v.as_array()).into_iter().flatten() {
                    if c.get("error").is_some() {
                        continue;
                    }
                    row.clips += 1;
                    row.clip_seconds += c.get("seconds").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    row.clip_frames += int(c, "frames").unwrap_or(0);
                    row.clip_bytes += int(c, "bytes").unwrap_or(0);
                    row.clip_encode_ms += int(c, "encode_ms").unwrap_or(0);
                }
            }
            (Stage::Model, "turn_end") => {
                row.first_token_ms = int(&e.data, "first_token_ms");
                row.model_ms = int(&e.data, "model_ms");
                row.prompt_tokens = int(&e.data, "prompt_tokens");
            }
            _ => {}
        }
    }
    rows.retain(|r| r.mode.is_some() || r.model_ms.is_some());
    rows.sort_by_key(|r| r.turn);
    rows
}

/// Read the screen-check lines out of one task's log entries.
pub fn screen_checks(entries: &[Entry]) -> ScreenChecks {
    let mut s = ScreenChecks::default();
    let mut ms = Vec::new();
    for e in entries {
        match (e.stage, e.event.as_str()) {
            (Stage::Perceive, "change_check") => {
                match e.data.get("verdict").and_then(|v| v.as_str()) {
                    Some("near") => s.near += 1,
                    Some("elsewhere") => s.elsewhere += 1,
                    _ => s.none += 1,
                }
                if let Some(t) = e.data.get("total_ms").and_then(|v| v.as_i64()) {
                    ms.push(t);
                }
            }
            (Stage::Perceive, "stale_target") => s.stale_refused += 1,
            (Stage::Task, "repeat_refused") => s.repeat_refused += 1,
            (Stage::Task, "action_skipped") => s.skipped += 1,
            _ => {}
        }
    }
    s.check_ms_p50 = median(&ms);
    s
}

#[derive(Debug)]
pub struct RunOutcome {
    pub run_id: String,
    pub tasks: Vec<TaskReport>,
    /// Verbatim log lines of this run (receipt body before the summary).
    pub raw_lines: Vec<String>,
    pub p50_latency_ms: Option<i64>,
    /// True if any `--break panic` assertion failed (halt missing or late,
    /// or acts after halt). The run fails when this is set.
    pub break_violation: bool,
    /// Windows open at the start of the run, protected from it.
    pub protected_count: usize,
    /// Their handles and titles, "<hwnd> <title>".
    pub protected_list: Vec<String>,
    /// Titles of protected windows that no longer exist at the end. The run
    /// fails when any are listed.
    pub protected_closed: Vec<String>,
    /// Windows an EARLIER run left open, found through the ledger at the
    /// start and closed (never protected), "closed|killed|still open ...".
    pub prior_leftovers: Vec<String>,
    /// The end-of-run sweep: every window the run opened that was still up
    /// after the last task, and what became of it.
    pub swept: Vec<String>,
    /// Run windows still open after everything. The run fails when any are
    /// listed (Sentinel 3fb4c22a: every run ends with zero harness windows).
    pub windows_left: Vec<String>,
}

/// The app a run uses when `--app` is not given: the release build in the
/// workspace when there is one (timed runs are release runs, Sentinel
/// 3f500b60), else `litehands` on PATH.
pub fn default_app(root: &Path) -> String {
    let exe = root.join("target").join("release").join(format!("litehands-app{}", std::env::consts::EXE_SUFFIX));
    if exe.is_file() { exe.display().to_string() } else { "litehands".to_string() }
}

/// "debug", "release" or "unknown", from the app path's cargo profile folder.
pub fn app_build(app: &str) -> &'static str {
    let parts: Vec<String> = Path::new(app).components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    if parts.iter().any(|p| p == "debug") {
        "debug"
    } else if parts.iter().any(|p| p == "release") {
        "release"
    } else {
        "unknown"
    }
}

/// Run the whole suite. Returns the outcome; writing the receipt and exit
/// codes are the caller's (main.rs) job.
pub fn run_suite(opts: &Options) -> Result<RunOutcome, String> {
    let tasks = load_suite(&opts.suite_dir)?;
    std::fs::create_dir_all(&opts.log_dir).map_err(|e| e.to_string())?;

    let run_id = format!("harness-{}", lh_log::unix_now_millis() / 1000);
    let log_file = opts.log_dir.join(format!("{}.jsonl", lh_log::date_for_millis(lh_log::unix_now_millis())));
    // Check and setup paths are anchored at the HARNESS directory (fixtures/,
    // sandbox/, downloads/ all live under it), not at --root.
    let anchor = opts.root.join("harness");

    let mut raw_lines: Vec<String> = Vec::new();
    let mut task_reports: Vec<TaskReport> = Vec::new();
    let mut break_violation = false;

    // Windows an earlier run opened are the harness's, not the user's: found
    // through the ledger, never protected, closed before the first task.
    let ledger = Ledger::new(opts.log_dir.join("owned-windows.jsonl"));
    let left = if opts.protect_windows {
        crate::ledger::leftovers(&ledger.load(), &lh_act::guard::window_facts())
    } else {
        Vec::new()
    };
    let left_set: HashSet<isize> = left.iter().map(|f| f.hwnd).collect();

    // Every other window open now is off limits to the run: the app refuses
    // input into them, and any that is gone at the end fails the run.
    let protected: Vec<_> = if opts.protect_windows {
        lh_act::guard::snapshot().into_iter().filter(|w| !left_set.contains(&w.hwnd)).collect()
    } else {
        Vec::new()
    };
    let protected_env = protected.iter().map(|w| w.hwnd.to_string()).collect::<Vec<_>>().join(",");
    let start_set: HashSet<isize> = protected.iter().map(|w| w.hwnd).collect();
    let prior_leftovers = close_windows(&left, &start_set);
    if opts.protect_windows {
        let _ = ledger.prune(&lh_act::guard::window_facts());
    }

    for _rep in 1..=opts.repeat.max(1) {
        for (file, task) in &tasks {
            let mut obs = Observed::default();
            let before_task: HashSet<isize> = if opts.protect_windows {
                lh_act::guard::snapshot().iter().map(|w| w.hwnd).collect()
            } else {
                HashSet::new()
            };
            let end = run_task(opts, &run_id, &log_file, file, task, &mut obs, &anchor, &protected_env);
            raw_lines.append(&mut obs.raw);

            let verdict = verdict_for(task, &obs, &anchor, end);
            let halt = if opts.break_panic {
                let report = break_report(&obs);
                if !report.ok {
                    break_violation = true;
                }
                Some(report)
            } else {
                None
            };
            let latency_ms = obs.first_action_ms.zip(obs.speech_end_ms).map(|(a, s)| a - s);
            // After the verdict: close what this task opened, so a task that
            // timed out with a dialog up does not hand it to the next one.
            let cleanup = if opts.protect_windows {
                cleanup_task_windows(&ledger, &run_id, &start_set, &before_task)
            } else {
                Vec::new()
            };
            task_reports.push(TaskReport {
                id: task.id.clone(),
                file: file.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                app_outcome: obs
                    .task_end
                    .as_ref()
                    .and_then(|e| e.data.get("outcome"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                verdict: verdict.0.into(),
                reason: verdict.1,
                checks: verdict.2,
                t_speech_end_ms: obs.speech_end_ms,
                t_first_action_ms: obs.first_action_ms,
                latency_ms,
                halt,
                cleanup,
                screen_checks: screen_checks(&obs.entries),
                turns: turn_receipts(&obs.entries),
                skipped_steps: obs
                    .entries
                    .iter()
                    .filter(|e| e.event == "guard_refused" && e.data["reason"].as_str().is_some_and(|r| r.starts_with("skipped")))
                    .count(),
                human_pauses: obs.entries.iter().filter(|e| e.event == "human_pause").count(),
                live: obs.live.clone(),
            });
        }
    }

    // The sweep: anything the run opened that is still up (a task's cleanup
    // that did not take, a window that appeared after its task ended).
    let swept = if opts.protect_windows {
        cleanup_task_windows(&ledger, &run_id, &start_set, &HashSet::new())
    } else {
        Vec::new()
    };
    let windows_left: Vec<String> = prior_leftovers
        .iter()
        .chain(&swept)
        .filter(|l| l.starts_with("still open"))
        .cloned()
        .collect();

    let latencies: Vec<i64> = task_reports.iter().filter_map(|t| t.latency_ms).collect();
    let protected_closed = protected
        .iter()
        .filter(|w| !w.title.is_empty() && !lh_act::guard::still_open(w.hwnd))
        .map(|w| w.title.clone())
        .collect();
    Ok(RunOutcome {
        run_id,
        p50_latency_ms: median(&latencies),
        tasks: task_reports,
        raw_lines,
        break_violation,
        protected_count: protected.len(),
        protected_list: protected.iter().map(|w| format!("{} {}", w.hwnd, w.title)).collect(),
        protected_closed,
        prior_leftovers,
        swept,
        windows_left,
    })
}

/// Close the windows a task opened (see `lh_act::guard::cleanup_targets`),
/// writing each to the ledger first so a window that survives is known to
/// the next run. An empty `before_task` makes this the end-of-run sweep.
fn cleanup_task_windows(
    ledger: &Ledger,
    run_id: &str,
    start: &HashSet<isize>,
    before_task: &HashSet<isize>,
) -> Vec<String> {
    let targets = lh_act::guard::cleanup_targets(start, before_task, &lh_act::guard::window_facts());
    let owned: Vec<OwnedWindow> = targets.iter().map(|t| OwnedWindow::of(t, run_id)).collect();
    let mut lines = Vec::new();
    if let Err(e) = ledger.record(&owned) {
        lines.push(format!("ledger not written ({e})"));
    }
    lines.extend(close_windows(&targets, start));
    lines
}

/// WM_CLOSE each window (dialogs first), then end the process of any that is
/// still up when every window of that process is the run's (Notepad holds
/// WM_CLOSE behind its in-window "cannot find file" and "save?" prompts).
/// One line per window: "closed|killed|still open <exe> <hwnd> <title>".
fn close_windows(targets: &[lh_act::guard::WindowFacts], start: &HashSet<isize>) -> Vec<String> {
    let mut ordered: Vec<_> = targets.to_vec();
    ordered.sort_by_key(|t| t.class != "#32770");
    for t in &ordered {
        lh_act::guard::close_window(t.hwnd);
        thread::sleep(Duration::from_millis(150));
    }
    if !ordered.is_empty() {
        thread::sleep(Duration::from_millis(1000));
    }
    let mut killed: HashSet<u32> = HashSet::new();
    let now = lh_act::guard::window_facts();
    for t in ordered.iter().filter(|t| lh_act::guard::still_open(t.hwnd)) {
        if !killed.contains(&t.pid) && lh_act::guard::killable(t.pid, start, &now) && lh_act::guard::terminate(t.pid) {
            killed.insert(t.pid);
        }
    }
    if !killed.is_empty() {
        thread::sleep(Duration::from_millis(500));
    }
    ordered
        .iter()
        .map(|t| {
            let state = if !lh_act::guard::still_open(t.hwnd) {
                if killed.contains(&t.pid) { "killed" } else { "closed" }
            } else {
                "still open"
            };
            format!("{state} {} {} {:?}", t.process, t.hwnd, t.title)
        })
        .collect()
}

/// How one task's observation loop ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunEnd {
    /// `task_end` was logged.
    Completed,
    /// Deadline passed; the app was killed.
    TimedOut,
    /// The app exited on its own before `task_end`.
    ExitedEarly,
}

/// Apply the task's `[setup]`: make folders, copy seed files onto
/// destinations, delete leftovers, then touch files newest-last. Paths are
/// root-relative and `{var}`-substituted. Any failure fails the task before
/// the app even spawns.
fn apply_setup(root: &Path, task: &TaskDef) -> Result<(), String> {
    for dir in &task.setup.mkdir {
        let dir = crate::task::subst(dir, &task.vars)?;
        std::fs::create_dir_all(root.join(&dir)).map_err(|e| format!("mkdir {dir}: {e}"))?;
    }
    if let Some(bp) = &task.setup.browser_profile {
        make_browser_profile(&root.join(crate::task::subst(&bp.dir, &task.vars)?), &root.join(crate::task::subst(&bp.downloads, &task.vars)?))?;
    }
    for (dest, src) in &task.setup.copy {
        let dest = crate::task::subst(dest, &task.vars)?;
        let src = crate::task::subst(src, &task.vars)?;
        let src_full = root.join(&src);
        let dest_full = root.join(&dest);
        if !src_full.is_file() {
            return Err(format!("copy source missing: {src}"));
        }
        if let Some(parent) = dest_full.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        std::fs::copy(&src_full, &dest_full).map_err(|e| format!("copy {src} -> {dest}: {e}"))?;
    }
    for p in &task.setup.remove {
        let p = crate::task::subst(p, &task.vars)?;
        let full = root.join(&p);
        if full.exists() {
            std::fs::remove_file(&full).map_err(|e| format!("remove {p}: {e}"))?;
        }
    }
    for p in &task.setup.touch {
        let p = crate::task::subst(p, &task.vars)?;
        // A tick between touches, so each later file is strictly newer.
        thread::sleep(Duration::from_millis(20));
        std::fs::OpenOptions::new()
            .write(true)
            .open(root.join(&p))
            .and_then(|f| f.set_modified(std::time::SystemTime::now()))
            .map_err(|e| format!("touch {p}: {e}"))?;
    }
    for cmd in &task.setup.launch {
        let cmd = crate::task::subst(cmd, &task.vars)?;
        launch_detached(root, &cmd)?;
    }
    if !task.setup.launch.is_empty() {
        // Let the windows come up before the app's first look.
        thread::sleep(Duration::from_millis(3000));
    }
    Ok(())
}

/// Run one PowerShell command line, detached and without a console window.
fn launch_detached(root: &Path, cmd: &str) -> Result<(), String> {
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    let mut c = Command::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
    c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", cmd])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    c.spawn().map(|_| ()).map_err(|e| format!("launch {cmd:?}: {e}"))
}

/// Wipe and re-make a Chromium profile (Edge and Chrome share the format)
/// whose downloads land in `downloads` without asking, and which skips the
/// first-run pages. A profile still held by a running browser cannot be
/// wiped: that fails the task's setup rather than reusing stale state.
fn make_browser_profile(dir: &Path, downloads: &Path) -> Result<(), String> {
    if dir.exists() {
        std::fs::remove_dir_all(dir).map_err(|e| format!("browser profile {} is still in use: {e}", dir.display()))?;
    }
    std::fs::create_dir_all(dir.join("Default")).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    std::fs::create_dir_all(downloads).map_err(|e| format!("mkdir {}: {e}", downloads.display()))?;
    let target = std::path::absolute(downloads).map_err(|e| e.to_string())?.display().to_string();
    let prefs = serde_json::json!({
        "download": { "default_directory": target, "prompt_for_download": false, "directory_upgrade": true },
        "savefile": { "default_directory": target },
        "browser": { "has_seen_welcome_page": true },
        // No account in a throwaway profile (the Edge probe signed one in).
        "signin": { "allowed": false },
    });
    std::fs::write(dir.join("Default").join("Preferences"), prefs.to_string())
        .map_err(|e| format!("write Preferences: {e}"))?;
    std::fs::write(dir.join("First Run"), "").map_err(|e| format!("write First Run: {e}"))
}

/// Spawn the app for one task and observe its log until `task_end`, timeout,
/// or early exit.
fn run_task(
    opts: &Options,
    run_id: &str,
    log_file: &Path,
    task_file: &Path,
    task: &TaskDef,
    obs: &mut Observed,
    anchor: &Path,
    protected_env: &str,
) -> RunEnd {
    let timeout_s = opts.timeout_override.unwrap_or(task.timeout_s);
    obs.effective_timeout_s = timeout_s;

    // Fresh state before every spawn: copies restore seeded files, removes
    // delete leftovers from previous runs (idempotent --repeat runs).
    if let Err(e) = apply_setup(anchor, task) {
        obs.note_fatal(format!("setup: {e}"));
        return RunEnd::ExitedEarly;
    }

    // Pre-create the log file and start tailing AT END-OF-FILE *before*
    // spawning, so no app line can be missed.
    let mut tail = match Tail::open_at_end(log_file) {
        Ok(t) => t,
        Err(e) => {
            obs.note_fatal(format!("cannot open log file {}: {e}", log_file.display()));
            return RunEnd::ExitedEarly;
        }
    };

    // The app starts in --root: suite tasks name paths like
    // harness/fixtures/form.html relative to it.
    let mut cmd = Command::new(&opts.app);
    cmd.args(["--headless", "--script", &task_file.display().to_string()])
        .current_dir(&opts.root)
        .env(lh_log::LOG_DIR_ENV, &opts.log_dir)
        .env("LITEHANDS_RUN_ID", run_id)
        .env(lh_act::guard::PROTECTED_ENV, protected_env)
        .stdin(Stdio::piped());
    if let Some(a) = opts.only_area {
        cmd.env(lh_act::lh_perceive::monitors::ONLY_AREA_ENV, format!("{},{},{},{}", a[0], a[1], a[2], a[3]));
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            obs.note_fatal(format!("cannot spawn app {}: {e}", opts.app));
            return RunEnd::ExitedEarly;
        }
    };
    let mut stdin = child.stdin.take();

    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    let end: RunEnd;

    loop {
        obs.absorb_all(tail.drain(run_id));

        if obs.task_end.is_some() {
            end = RunEnd::Completed;
            break;
        }
        if opts.break_panic && obs.panic_sent_ms.is_none() && obs.first_action_ms.is_some() {
            if let Some(si) = stdin.as_mut() {
                // Stamped before the write: time spent in the pipe counts.
                let sent_ms = lh_log::unix_now_millis();
                if si.write_all(b"panic\n").is_ok() && si.flush().is_ok() {
                    obs.panic_sent_ms = Some(sent_ms);
                }
            }
        }
        // A risky step waits for a yes (idea #5): look where its overlay is,
        // then answer as the task says.
        if let Some(answer) = task.answer.as_deref().filter(|_| !obs.answered)
            && obs.entries.iter().any(|e| e.stage == Stage::Act && e.event == events::CONFIRM_WAIT)
            && let Some(si) = stdin.as_mut()
        {
            thread::sleep(Duration::from_millis(400)); // the overlay draws
            let overlays: Vec<_> = lh_act::guard::window_facts().into_iter().filter(|w| w.title == "LiteHands overlay").collect();
            #[cfg(windows)]
            let rects: Vec<Option<[i32; 4]>> = overlays.iter().map(|w| lh_act::guard::live::rect(w.hwnd)).collect();
            #[cfg(not(windows))]
            let rects: Vec<Option<[i32; 4]>> = overlays.iter().map(|_| None).collect();
            let inside = !rects.is_empty()
                && rects.iter().all(|r| {
                    r.is_some_and(|r| opts.only_area.is_none_or(|a| r[0] >= a[0] && r[1] >= a[1] && r[2] <= a[2] && r[3] <= a[3]))
                });
            obs.live.push(format!("confirm overlay windows {rects:?} (area {:?}): inside={inside}", opts.only_area));
            obs.overlay_in_area = Some(inside);
            if si.write_all(format!("{answer}\n").as_bytes()).is_ok() && si.flush().is_ok() {
                obs.live.push(format!("answered {answer:?}"));
            }
            obs.answered = true;
        }
        if Instant::now() >= deadline {
            end = RunEnd::TimedOut;
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        if child.try_wait().ok().flatten().is_some() {
            end = RunEnd::ExitedEarly;
            break;
        }
        thread::sleep(POLL);
    }

    if end != RunEnd::TimedOut {
        // Drain whatever the app wrote around its task_end, then reap.
        thread::sleep(GRACE);
        obs.absorb_all(tail.drain(run_id));
        let _ = child.kill();
        let _ = child.wait();
    }
    end
}

/// Verdict: `(verdict, reason, check reports)`.
///
/// - No `task_end` → fail (timeout, or app exited without one); checks are
///   not evaluated — a task that never completed cannot pass, whatever sits
///   on disk.
/// - `task_end` present → every check decides; the app's claimed outcome is
///   recorded but never trusted (sub-ws1-harness.md outcome rule).
fn verdict_for(task: &TaskDef, obs: &Observed, anchor: &Path, end: RunEnd) -> (String, String, Vec<CheckReport>) {
    if let Some(fatal) = &obs.fatal {
        return ("fail".to_string(), fatal.clone(), Vec::new());
    }
    match &obs.task_end {
        None => {
            let reason = match end {
                RunEnd::TimedOut => format!("timeout after {}s without task_end", obs.effective_timeout_s),
                RunEnd::ExitedEarly => "app exited without task_end".to_string(),
                RunEnd::Completed => unreachable!("task_end is set"),
            };
            ("fail".to_string(), reason, Vec::new())
        }
        Some(_) => {
            let mut reports = Vec::new();
            let mut failure: Option<String> = None;
            for check in &task.check {
                let report = checks::evaluate(check, anchor, &task.vars, &obs.entries);
                if !report.ok && failure.is_none() {
                    failure = Some(format!("{}: {}", report.kind, report.detail));
                }
                reports.push(report);
            }
            if failure.is_none()
                && let Some(cmd) = checks::shell_solved(&task.check, &task.vars, &obs.entries)
            {
                failure = Some(format!("solved by shell, not on screen: {cmd}"));
            }
            if failure.is_none() && task.answer.is_some() && obs.overlay_in_area != Some(true) {
                failure = Some(match obs.overlay_in_area {
                    None => "no action waited for a yes".to_string(),
                    Some(_) => "the confirm overlay was not on the run's monitor".to_string(),
                });
            }
            match failure {
                Some(detail) => ("fail".to_string(), detail, reports),
                None => (
                    "pass".to_string(),
                    format!("all {} checks ok", reports.len()),
                    reports,
                ),
            }
        }
    }
}

fn break_report(obs: &Observed) -> HaltReport {
    let halted_ms = obs.halt.as_ref().and_then(|h| h.millis().ok());
    // File order, not timestamps: an act in the halt's own millisecond is
    // still an act after the halt.
    let is_halt = |e: &Entry| e.stage == Stage::Act && e.event == events::HALT;
    let acts_after = obs.entries.iter().position(is_halt).map(|at| {
        obs.entries[at..].iter().filter(|e| e.stage == Stage::Act && !is_halt(e)).count()
    });
    let latency_ms = halted_ms.zip(obs.panic_sent_ms).map(|(h, s)| h - s);
    let ok = latency_ms.is_some_and(|ms| ms <= HALT_LIMIT_MS) && acts_after == Some(0);
    HaltReport { sent_ms: obs.panic_sent_ms, halted_ms, latency_ms, acts_after, ok }
}

fn median(values: &[i64]) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    Some(if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2
    })
}

/// Everything observed for one task, in arrival (file) order.
#[derive(Default)]
struct Observed {
    entries: Vec<Entry>,
    raw: Vec<String>,
    task_end: Option<Entry>,
    halt: Option<Entry>,
    speech_end_ms: Option<i64>,
    first_action_ms: Option<i64>,
    panic_sent_ms: Option<i64>,
    /// Set when the runner itself could not proceed (spawn/tail failure).
    fatal: Option<String>,
    /// The timeout actually in force (task value or CLI override), for the
    /// fail reason.
    effective_timeout_s: u64,
    /// Live runs: notes for the receipt.
    live: Vec<String>,
    /// The waiting action was answered (`TaskDef::answer`).
    answered: bool,
    /// Its overlay was seen inside the run's area when it was answered.
    overlay_in_area: Option<bool>,
}

impl Observed {
    fn absorb_all(&mut self, drained: Vec<(Entry, String)>) {
        for (entry, line) in drained {
            self.raw.push(line);
            self.classify(&entry);
            self.entries.push(entry);
        }
    }

    fn classify(&mut self, e: &Entry) {
        match (e.stage, e.event.as_str()) {
            (Stage::Voice, events::SPEECH_END) => {
                if self.speech_end_ms.is_none() {
                    self.speech_end_ms = e.millis().ok();
                }
            }
            (Stage::Act, ev) if ev != events::HALT => {
                if self.first_action_ms.is_none() {
                    self.first_action_ms = e.millis().ok();
                }
            }
            (Stage::Act, events::HALT) => {
                if self.halt.is_none() {
                    self.halt = Some(e.clone());
                }
            }
            _ => {}
        }
        if e.stage == Stage::Task && e.event == events::TASK_END && self.task_end.is_none() {
            self.task_end = Some(e.clone());
        }
    }

    fn note_fatal(&mut self, msg: String) {
        self.fatal = Some(msg);
    }
}

/// Line-oriented tail of a shared log file, starting at end-of-file.
/// Reads only complete (newline-terminated) lines; partial trailing bytes
/// stay pending for the next drain. JSON is ASCII-safe at line granularity:
/// a line is only decoded once its `\n` has arrived.
struct Tail {
    file: File,
    pending: Vec<u8>,
}

impl Tail {
    fn open_at_end(path: &Path) -> std::io::Result<Self> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true) // create requires write access
            .create(true)
            .open(path)?;
        file.seek(SeekFrom::End(0))?;
        if std::env::var("LH_HARNESS_DEBUG").is_ok() {
            eprintln!("[tail] opened {} at cursor {:?}", path.display(), file.stream_position()?);
        }
        Ok(Self { file, pending: Vec::new() })
    }

    /// Read newly arrived lines; keep only entries whose `run_id` matches.
    /// Foreign-run lines (earlier runs the same day), unparseable junk and
    /// read errors are skipped, never fatal: a missed line surfaces as the
    /// task's timeout verdict, not a harness crash.
    fn drain(&mut self, run_id: &str) -> Vec<(Entry, String)> {
        let mut buf = [0u8; 8192];
        let mut out = Vec::new();
        loop {
            match self.file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if std::env::var("LH_HARNESS_DEBUG").is_ok() {
                        eprintln!("[tail] read {n} bytes");
                    }
                    self.pending.extend_from_slice(&buf[..n]);
                }
                Err(e) => {
                    if std::env::var("LH_HARNESS_DEBUG").is_ok() {
                        eprintln!("[tail] read error: {e}");
                    }
                    break;
                }
            }
        }
        while let Some(pos) = self.pending.iter().position(|b| *b == b'\n') {
            // Slice off the newline BEFORE decoding; do not pop again.
            let line_bytes: Vec<u8> = self.pending.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes[..line_bytes.len() - 1]).into_owned();
            if line.trim().is_empty() {
                continue;
            }
            match lh_log::parse_line(&line) {
                Ok(entry) if entry.run_id == run_id => out.push((entry, line)),
                Ok(entry) => {
                    if std::env::var("LH_HARNESS_DEBUG").is_ok() {
                        eprintln!("[tail] skipping foreign run_id {:?}", entry.run_id);
                    }
                }
                Err(e) => {
                    if std::env::var("LH_HARNESS_DEBUG").is_ok() {
                        eprintln!("[tail] unparseable line: {e}: {line}");
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One task's observation: an act, the halt `halt_after_ms` after the
    /// panic was sent, and optionally an act in the halt's own millisecond.
    fn observed(halt_after_ms: i64, act_after: bool) -> Observed {
        let sent = 1_765_756_700_000;
        let mut obs = Observed { panic_sent_ms: Some(sent), ..Default::default() };
        let mut lines = vec![(sent - 10, "point"), (sent + halt_after_ms, "halt")];
        if act_after {
            lines.push((sent + halt_after_ms, "click"));
        }
        let drained = lines
            .into_iter()
            .map(|(ms, event)| {
                let entry = Entry {
                    ts: lh_log::format_ts(ms),
                    run_id: "r".into(),
                    task_id: None,
                    stage: Stage::Act,
                    event: event.into(),
                    data: serde_json::json!({}),
                };
                (entry, String::new())
            })
            .collect();
        obs.absorb_all(drained);
        obs
    }

    #[test]
    fn break_report_holds_the_200_ms_limit() {
        let on_time = break_report(&observed(200, false));
        assert!(on_time.ok, "{on_time:?}");
        let late = break_report(&observed(201, false));
        assert_eq!(late.latency_ms, Some(201));
        assert!(!late.ok, "a late halt fails");
        assert!(!break_report(&Observed::default()).ok, "no halt fails");
    }

    #[test]
    fn screen_check_lines_are_counted_per_task() {
        let line = |stage: Stage, event: &str, data: serde_json::Value| Entry {
            ts: lh_log::format_ts(1_765_756_700_000),
            run_id: "r".into(),
            task_id: Some("t".into()),
            stage,
            event: event.into(),
            data,
        };
        let entries = vec![
            line(Stage::Perceive, "change_check", serde_json::json!({ "verdict": "near", "total_ms": 150 })),
            line(Stage::Perceive, "change_check", serde_json::json!({ "verdict": "none", "total_ms": 490 })),
            line(Stage::Perceive, "change_check", serde_json::json!({ "verdict": "elsewhere", "total_ms": 160 })),
            line(Stage::Perceive, "stale_target", serde_json::json!({})),
            line(Stage::Task, "repeat_refused", serde_json::json!({})),
            line(Stage::Task, "action_skipped", serde_json::json!({})),
            line(Stage::Act, "click", serde_json::json!({})),
        ];
        let s = screen_checks(&entries);
        assert_eq!((s.near, s.elsewhere, s.none), (1, 1, 1));
        assert_eq!((s.stale_refused, s.repeat_refused, s.skipped), (1, 1, 1));
        assert_eq!(s.check_ms_p50, Some(160));
    }

    #[test]
    fn turn_receipts_pair_each_turns_media_with_its_model_numbers() {
        let line = |stage: Stage, event: &str, data: serde_json::Value| Entry {
            ts: lh_log::format_ts(1_765_756_700_000),
            run_id: "r".into(),
            task_id: Some("t".into()),
            stage,
            event: event.into(),
            data,
        };
        let entries = vec![
            line(Stage::Perceive, "turn_media", serde_json::json!({ "turn": 0, "mode": "image", "source": "stream" })),
            line(Stage::Model, "turn_end", serde_json::json!({ "turn": 0, "first_token_ms": 900, "model_ms": 1200, "prompt_tokens": 6400 })),
            line(Stage::Perceive, "turn_media", serde_json::json!({ "turn": 1, "mode": "video", "source": "stream", "look_ms": 34,
                "clips": [ { "monitor": 0, "seconds": 5.0, "frames": 15, "bytes": 1000, "encode_ms": 100 },
                           { "monitor": 1, "seconds": 5.0, "frames": 15, "bytes": 200, "encode_ms": 80 },
                           { "monitor": 2, "error": "no stream" } ] })),
            line(Stage::Model, "turn_end", serde_json::json!({ "turn": 1, "first_token_ms": 2400, "model_ms": 2900, "prompt_tokens": 18400 })),
            line(Stage::Act, "click", serde_json::json!({})),
        ];
        let rows = turn_receipts(&entries);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].mode.as_deref(), rows[0].prompt_tokens, rows[0].clips), (Some("image"), Some(6400), 0));
        let r = &rows[1];
        assert_eq!((r.mode.as_deref(), r.clips, r.clip_frames, r.clip_bytes, r.clip_encode_ms), (Some("video"), 2, 30, 1200, 180));
        assert_eq!((r.clip_seconds, r.look_ms, r.first_token_ms), (10.0, Some(34), Some(2400)));
    }

    #[test]
    fn break_report_counts_an_act_in_the_halt_millisecond() {
        let report = break_report(&observed(50, true));
        assert_eq!(report.acts_after, Some(1));
        assert!(!report.ok);
    }

    fn task_with_setup(setup_toml: &str) -> TaskDef {
        toml::from_str(&format!("id = \"t\"\nspoken = \"s\"\n{setup_toml}")).unwrap()
    }

    #[test]
    fn apply_setup_copies_and_removes() {
        let dir = std::env::temp_dir().join("lh-harness-setup");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("seed")).unwrap();
        std::fs::write(dir.join("seed/a.txt"), "A").unwrap();
        std::fs::create_dir_all(dir.join("sbx")).unwrap();
        std::fs::write(dir.join("sbx/leftover.txt"), "old").unwrap();

        std::fs::write(dir.join("seed/b.txt"), "B").unwrap();
        let task = task_with_setup(
            r#"
[vars]
sb = "sbx"
[setup]
mkdir = ["fresh/dir"]
copy = [["{sb}/a.txt", "seed/a.txt"], ["{sb}/b.txt", "seed/b.txt"]]
remove = ["{sb}/leftover.txt", "never-existed.txt"]
touch = ["{sb}/a.txt", "{sb}/b.txt"]
"#,
        );
        apply_setup(&dir, &task).unwrap();
        assert!(dir.join("fresh/dir").is_dir(), "mkdir made the folder");
        assert_eq!(std::fs::read_to_string(dir.join("sbx/a.txt")).unwrap(), "A");
        assert!(!dir.join("sbx/leftover.txt").exists(), "leftover removed");
        let mtime = |p: &str| std::fs::metadata(dir.join(p)).unwrap().modified().unwrap();
        assert!(mtime("sbx/b.txt") > mtime("sbx/a.txt"), "the last touched is the newest");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_setup_makes_a_fresh_browser_profile_that_downloads_into_the_harness() {
        let dir = std::env::temp_dir().join("lh-harness-profile");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sb/profile/Default/Cache")).unwrap();
        std::fs::write(dir.join("sb/profile/Default/History"), "old run").unwrap();
        let task = task_with_setup(
            "[setup.browser_profile]\ndir = \"sb/profile\"\ndownloads = \"downloads\"\n",
        );
        apply_setup(&dir, &task).unwrap();
        assert!(!dir.join("sb/profile/Default/History").exists(), "the old profile is wiped");
        assert!(dir.join("sb/profile/First Run").is_file() && dir.join("downloads").is_dir());
        let prefs: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("sb/profile/Default/Preferences")).unwrap()).unwrap();
        let target = std::path::PathBuf::from(prefs["download"]["default_directory"].as_str().unwrap());
        assert!(target.is_absolute() && target.ends_with("downloads"), "{target:?}");
        assert_eq!(prefs["download"]["prompt_for_download"], false);
        assert_eq!(prefs["signin"]["allowed"], false, "a throwaway profile never signs in");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-12-16: every desktop run so far used target\debug, which cost
    /// ~3 s a round in screenshot encoding. The default is release, and a
    /// debug app is named.
    #[test]
    fn the_default_app_is_the_release_build_and_debug_is_named() {
        let root = std::env::temp_dir().join("lh-harness-app");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(default_app(&root), "litehands", "no release build: PATH");
        let exe = root.join("target").join("release").join(format!("litehands-app{}", std::env::consts::EXE_SUFFIX));
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(default_app(&root), exe.display().to_string());
        assert_eq!(app_build(&exe.display().to_string()), "release");
        assert_eq!(app_build("C:\\Projects\\LiteHands\\target\\debug\\litehands-app.exe"), "debug");
        assert_eq!(app_build("litehands"), "unknown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_setup_fails_on_missing_source() {
        let dir = std::env::temp_dir().join("lh-harness-setup-miss");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let task = task_with_setup("[setup]\ncopy = [[\"x.txt\", \"gone.txt\"]]\n");
        let err = apply_setup(&dir, &task).unwrap_err();
        assert!(err.contains("gone.txt"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}