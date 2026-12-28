//! # lh-log — the LiteHands event log
//!
//! One JSON line per event, appended to `<log dir>\<YYYY-MM-DD>.jsonl`.
//! Default log dir: `%APPDATA%\LiteHands\logs`, overridable with the
//! `LITEHANDS_LOG_DIR` environment variable (the harness uses that to isolate
//! test runs).
//!
//! Line schema (sub-ws1-harness.md T1.1):
//!
//! ```text
//! ts        RFC3339 UTC with milliseconds, e.g. 2026-12-15T09:30:00.123Z
//! run_id    harness/app run identifier, assigned by the owner of the run
//! task_id   present for task-scoped events, absent otherwise
//! stage     voice | perceive | model | act | task | cloud
//! event     the enumerated vocabulary (see [`events`])
//! data      JSON object with the event's payload
//! ```
//!
//! `cloud` / `call` is written for EVERY non-localhost request; the offline
//! demo proof counts these lines.
//!
//! Durability: every line is flushed before `emit` returns — a halt or crash
//! must not eat the lines that prove what happened. The file is opened in
//! append mode and rolls over to a new date file when the UTC date changes.

use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};

/// Environment variable that overrides the default log dir.
pub const LOG_DIR_ENV: &str = "LITEHANDS_LOG_DIR";

/// Fixed event vocabulary (sub-ws1-harness.md T1.1). Constants, not a sealed
/// enum: `emit` stays open for payloads the schema does not yet name, while
/// these keep the enumerated events typo-free at the call sites that matter.
pub mod events {
    pub const SPEECH_START: &str = "speech_start";
    pub const SPEECH_END: &str = "speech_end";
    pub const BARGE_IN: &str = "barge_in";
    pub const MODE_IDLE: &str = "mode_idle";
    pub const MODE_VIDEO: &str = "mode_video";
    pub const FRAME: &str = "frame";
    /// WS2 addition (sub-ws2-perception.md negative path): a monitor
    /// disappeared mid-run; capture continues on the rest.
    pub const MONITOR_LOST: &str = "monitor_lost";
    pub const REQUEST: &str = "request";
    pub const FIRST_TOKEN: &str = "first_token";
    pub const TURN_END: &str = "turn_end";
    pub const POINT: &str = "point";
    pub const CLICK: &str = "click";
    pub const TYPE: &str = "type";
    pub const COMMAND: &str = "command";
    pub const SCROLL: &str = "scroll";
    pub const KEY: &str = "key";
    pub const DRAG: &str = "drag";
    /// A window brought to the front by the focus_window tool.
    pub const FOCUS: &str = "focus";
    /// A mark drawn on the overlay; touches no input.
    pub const DRAW: &str = "draw";
    pub const CONFIRM_WAIT: &str = "confirm_wait";
    pub const HALT: &str = "halt";
    /// Stage `task`: the user explicitly ended a halt.
    pub const RESUMED: &str = "resumed";
    pub const TASK_START: &str = "task_start";
    pub const TASK_END: &str = "task_end";
    pub const CALL: &str = "call";
}

/// Log stage. Serialize/parse via [`Stage::as_str`] / [`Stage::parse`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Voice,
    Perceive,
    Model,
    Act,
    Task,
    Cloud,
}

impl Stage {
    pub fn as_str(&self) -> &'static str {
        match self {
            Stage::Voice => "voice",
            Stage::Perceive => "perceive",
            Stage::Model => "model",
            Stage::Act => "act",
            Stage::Task => "task",
            Stage::Cloud => "cloud",
        }
    }

    pub fn parse(s: &str) -> Option<Stage> {
        match s {
            "voice" => Some(Stage::Voice),
            "perceive" => Some(Stage::Perceive),
            "model" => Some(Stage::Model),
            "act" => Some(Stage::Act),
            "task" => Some(Stage::Task),
            "cloud" => Some(Stage::Cloud),
            _ => None,
        }
    }
}

/// `task_end` outcome vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    Halted,
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Fail => "fail",
            Outcome::Halted => "halted",
        }
    }

    pub fn parse(s: &str) -> Option<Outcome> {
        match s {
            "pass" => Some(Outcome::Pass),
            "fail" => Some(Outcome::Fail),
            "halted" => Some(Outcome::Halted),
            _ => None,
        }
    }
}

/// A parsed log line. Writer and reader share this shape: it is the schema.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub ts: String,
    pub run_id: String,
    pub task_id: Option<String>,
    pub stage: Stage,
    pub event: String,
    pub data: Value,
}

// ---------------------------------------------------------------------------
// Time: RFC3339 UTC with milliseconds, hand-rolled (no chrono for one format).
// Algorithms: Howard Hinnant's civil-date conversions.
// ---------------------------------------------------------------------------

fn days_to_ymd(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (y + i64::from(m <= 2), m, d)
}

fn ymd_to_days(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64; // [0, 399]
    let mp = if m > 2 {
        u64::from(m) - 3
    } else {
        u64::from(m) + 9
    }; // [0, 11]
    let doy = (153 * mp + 2) / 5 + u64::from(d) - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Milliseconds since the Unix epoch, right now.
pub fn unix_now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Format epoch milliseconds as RFC3339 UTC with millisecond precision.
pub fn format_ts(millis: i64) -> String {
    let days = millis.div_euclid(86_400_000);
    let rem = millis.rem_euclid(86_400_000);
    let (y, m, d) = days_to_ymd(days);
    let (h, mi, s, ms) = (
        rem / 3_600_000,
        rem % 3_600_000 / 60_000,
        rem % 60_000 / 1_000,
        rem % 1_000,
    );
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ms:03}Z")
}

/// Current timestamp in log format.
pub fn ts_now() -> String {
    format_ts(unix_now_millis())
}

/// The `<date>.jsonl` file name for a timestamp: the UTC date.
pub fn date_for_millis(millis: i64) -> String {
    let (y, m, d) = days_to_ymd(millis.div_euclid(86_400_000));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Parse a [`format_ts`] string back to epoch milliseconds. Strict: exactly
/// `YYYY-MM-DDTHH:MM:SS.mmmZ`, ranges validated. Used by the harness for
/// latency math (t_first_action - t_speech_end).
pub fn ts_to_millis(ts: &str) -> Result<i64, String> {
    let b = ts.as_bytes();
    let fail = |what: &str| Err(format!("bad ts {ts:?}: {what}"));
    if b.len() != 24 {
        return fail("length");
    }
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' || b[19] != b'.' || b[23] != b'Z' {
        return fail("layout");
    }
    let num = |range: std::ops::Range<usize>| ts[range].parse::<i64>().map_err(|_| format!("bad ts {ts:?}: digits"));
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, s, ms) = (num(11..13)?, num(14..16)?, num(17..19)?, num(20..23)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 59 || ms > 999 {
        return fail("range");
    }
    // Reject impossible calendar dates (e.g. Feb 30) by round-tripping.
    let days = ymd_to_days(y, mo as u32, d as u32);
    let (ry, rm, rd) = days_to_ymd(days);
    if ry != y || rm != mo as u32 || rd as i64 != d {
        return fail("calendar");
    }
    Ok(days * 86_400_000 + h * 3_600_000 + mi * 60_000 + s * 1_000 + ms)
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

struct State {
    file: File,
    /// UTC date (`YYYY-MM-DD`) the open file covers; rolls over on emit.
    date: String,
}

/// The LiteHands event log. Clone-free by design: share with `Arc<Log>`.
///
/// Every emit locks, rolls the date file over if needed, appends one
/// newline-terminated JSON line and flushes. Multiple threads (voice,
/// perceive, act, agent) may emit concurrently; lines never interleave.
pub struct Log {
    run_id: String,
    dir: PathBuf,
    state: Mutex<State>,
}

impl Log {
    /// Open (creating if needed) the log for `run_id` in the default dir:
    /// `$LITEHANDS_LOG_DIR` if set, else `%APPDATA%\LiteHands\logs`.
    pub fn open(run_id: &str) -> io::Result<Self> {
        Self::open_at(run_id, &log_dir()?)
    }

    /// Open the log for `run_id` in an explicit directory (tests, harness).
    pub fn open_at(run_id: &str, dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let date = date_for_millis(unix_now_millis());
        let file = open_date_file(dir, &date)?;
        Ok(Self {
            run_id: run_id.to_string(),
            dir: dir.to_path_buf(),
            state: Mutex::new(State { file, date }),
        })
    }

    /// Path of the log file currently being written.
    pub fn path(&self) -> PathBuf {
        let state = self.lock_state();
        self.dir.join(format!("{}.jsonl", state.date))
    }

    /// Emit one event without a task id.
    pub fn emit(&self, stage: Stage, event: &str, data: Value) -> io::Result<()> {
        self.write_entry(self.run_id.clone(), None, stage, event, data)
    }

    /// Emit one event scoped to a task.
    pub fn emit_task(&self, task_id: &str, stage: Stage, event: &str, data: Value) -> io::Result<()> {
        self.write_entry(self.run_id.clone(), Some(task_id.to_string()), stage, event, data)
    }

    // -- typed helpers for the events the harness and stubs exercise --------

    pub fn speech_start(&self) -> io::Result<()> {
        self.emit(Stage::Voice, events::SPEECH_START, json!({}))
    }

    pub fn speech_end(&self, text: &str) -> io::Result<()> {
        self.emit(Stage::Voice, events::SPEECH_END, json!({ "text": text }))
    }

    pub fn barge_in(&self) -> io::Result<()> {
        self.emit(Stage::Voice, events::BARGE_IN, json!({}))
    }

    pub fn frame(&self, monitor: u32, w: u32, h: u32, bytes: usize) -> io::Result<()> {
        self.emit(
            Stage::Perceive,
            events::FRAME,
            json!({ "monitor": monitor, "w": w, "h": h, "bytes": bytes }),
        )
    }

    /// Every non-localhost request. `url` is logged as given; callers must
    /// not put credentials in it.
    pub fn cloud_call(&self, method: &str, url: &str) -> io::Result<()> {
        self.emit(Stage::Cloud, events::CALL, json!({ "method": method, "url": url }))
    }

    pub fn act_point(&self, x: i32, y: i32) -> io::Result<()> {
        self.emit(Stage::Act, events::POINT, json!({ "x": x, "y": y }))
    }

    pub fn halt(&self, reason: &str) -> io::Result<()> {
        self.emit(Stage::Act, events::HALT, json!({ "reason": reason }))
    }

    pub fn task_start(&self, task_id: &str, spoken: &str) -> io::Result<()> {
        self.emit_task(
            task_id,
            Stage::Task,
            events::TASK_START,
            json!({ "spoken": spoken }),
        )
    }

    pub fn task_end(&self, task_id: &str, outcome: Outcome, reason: &str) -> io::Result<()> {
        self.emit_task(
            task_id,
            Stage::Task,
            events::TASK_END,
            json!({ "outcome": outcome.as_str(), "reason": reason }),
        )
    }

    // -- internals -----------------------------------------------------------

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        // A poisoned lock means some thread panicked mid-write; the line is
        // lost either way, but the log must stay writable for everyone else.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write_entry(
        &self,
        run_id: String,
        task_id: Option<String>,
        stage: Stage,
        event: &str,
        data: Value,
    ) -> io::Result<()> {
        let mut line = Map::new();
        line.insert("ts".into(), Value::String(ts_now()));
        line.insert("run_id".into(), Value::String(run_id));
        if let Some(task_id) = task_id {
            line.insert("task_id".into(), Value::String(task_id));
        }
        line.insert("stage".into(), Value::String(stage.as_str().to_string()));
        line.insert("event".into(), Value::String(event.to_string()));
        line.insert("data".into(), data);
        let mut bytes = serde_json::to_vec(&Value::Object(line))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        bytes.push(b'\n');

        let mut state = self.lock_state();
        let today = date_for_millis(unix_now_millis());
        if today != state.date {
            state.file = open_date_file(&self.dir, &today)?;
            state.date = today;
        }
        state.file.write_all(&bytes)?;
        state.file.flush()
    }
}

fn open_date_file(dir: &Path, date: &str) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join(format!("{date}.jsonl")))
}

/// Env var that moves everything LiteHands keeps for its user.
pub const DATA_ROOT_ENV: &str = "LITEHANDS_DATA_ROOT";

/// Where LiteHands keeps what belongs to its user: settings, the control
/// API's token, the theme, the agent's memory, the logs.
/// `$LITEHANDS_DATA_ROOT`, else `%APPDATA%\LiteHands`.
///
/// Never the folder the program is installed in. Up to 2.0.1 that was the
/// same folder (`%LOCALAPPDATA%\LiteHands`, where the installer puts the
/// program), so the program wrote into its own folder; see
/// [`take_over_old_data`].
pub fn data_root() -> Option<PathBuf> {
    data_root_from(std::env::var_os(DATA_ROOT_ENV), std::env::var_os("APPDATA"))
}

fn data_root_from(override_dir: Option<std::ffi::OsString>, appdata: Option<std::ffi::OsString>) -> Option<PathBuf> {
    override_dir.filter(|p| !p.is_empty()).map(PathBuf::from).or_else(|| appdata.map(|a| PathBuf::from(a).join("LiteHands")))
}

/// Where 2.0.0 and 2.0.1 kept the user's files: beside the program.
pub fn old_data_root() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("LiteHands"))
}

/// What is taken over from the old place: the settings, the token, the
/// user's theme pictures and the agent's memory. Not the logs: they stay
/// where they were written.
pub const TAKEN_OVER: [&str; 4] = ["settings.json", "token", "theme", ".agents"];

/// The first start after 2.0.1: copy the user's files from the old place
/// (beside the program) into the data root. A file that is already in the
/// data root is never written over, so this runs at every start and does
/// its work once; nothing in the old place is changed or deleted, so an
/// older version started again still finds its files. Returns what was
/// copied, for the log.
pub fn take_over_old_data(old: &Path, new: &Path) -> Vec<String> {
    let mut copied = Vec::new();
    if old == new || !old.is_dir() {
        return copied;
    }
    for name in TAKEN_OVER {
        copy_missing(&old.join(name), &new.join(name), name, &mut copied);
    }
    copied
}

fn copy_missing(from: &Path, to: &Path, shown: &str, copied: &mut Vec<String>) {
    if from.is_dir() {
        let Ok(entries) = std::fs::read_dir(from) else { return };
        for e in entries.flatten() {
            let name = e.file_name();
            copy_missing(&e.path(), &to.join(&name), &format!("{shown}/{}", name.to_string_lossy()), copied);
        }
    } else if from.is_file() && !to.exists() {
        if let Some(parent) = to.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::copy(from, to).is_ok() {
            copied.push(shown.to_string());
        }
    }
}

/// The default log dir, created if missing: `$LITEHANDS_LOG_DIR`, else
/// `logs` in the [`data_root`].
pub fn log_dir() -> io::Result<PathBuf> {
    log_dir_from(std::env::var_os(LOG_DIR_ENV), data_root())
}

/// Pure core of [`log_dir`], testable without touching process env: the
/// override wins when set, else `<data root>\logs`.
fn log_dir_from(override_dir: Option<std::ffi::OsString>, data_root: Option<PathBuf>) -> io::Result<PathBuf> {
    if let Some(p) = override_dir {
        let p = PathBuf::from(p);
        std::fs::create_dir_all(&p)?;
        return Ok(p);
    }
    let base = data_root.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "APPDATA is not set; set LITEHANDS_DATA_ROOT or LITEHANDS_LOG_DIR",
        )
    })?;
    let dir = base.join("logs");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

/// Parse one log line into an [`Entry`]. Rejects bad JSON, missing/unknown
/// fields, unparseable timestamps and unknown stages — a receipt or audit
/// must not silently accept schema violations.
pub fn parse_line(line: &str) -> Result<Entry, String> {
    let v: Value = serde_json::from_str(line).map_err(|e| format!("not json: {e}"))?;
    let obj = v.as_object().ok_or_else(|| "line is not a JSON object".to_string())?;
    let str_field = |name: &str| -> Result<String, String> {
        obj.get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("missing or non-string field {name:?}"))
    };
    let ts = str_field("ts")?;
    ts_to_millis(&ts)?;
    let run_id = str_field("run_id")?;
    let task_id = match obj.get("task_id") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str().ok_or_else(|| "task_id is not a string".to_string())?.to_string()),
    };
    let stage = Stage::parse(&str_field("stage")?).ok_or_else(|| "unknown stage".to_string())?;
    let event = str_field("event")?;
    // A missing `data` field parses as an empty object, not an error.
    let data = obj
        .get("data")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    Ok(Entry { ts, run_id, task_id, stage, event, data })
}

impl Entry {
    /// Milliseconds since the epoch for this entry's `ts`.
    pub fn millis(&self) -> Result<i64, String> {
        ts_to_millis(&self.ts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("lh-log-tests").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .filter(|l| !l.trim().is_empty())
            .collect()
    }

    // -- timestamp anchors (known epoch values, leap years included) --------

    #[test]
    fn ts_anchors() {
        assert_eq!(format_ts(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_ts(946_684_800_000), "2000-01-01T00:00:00.000Z");
        assert_eq!(format_ts(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(format_ts(1_709_164_800_000), "2024-02-29T00:00:00.000Z");
        // 2025-01-01 epoch is 1_735_689_600; +347 days and 86_399 s lands on
        // 2025-12-14T23:59:59.999Z.
        assert_eq!(format_ts(1_765_756_799_999), "2025-12-14T23:59:59.999Z");
    }

    #[test]
    fn ts_roundtrip_and_rejects() {
        for millis in [0, 946_684_800_000, 1_709_164_800_000, 1_765_756_799_999] {
            let ts = format_ts(millis);
            assert_eq!(ts_to_millis(&ts).unwrap(), millis, "roundtrip {ts}");
        }
        for bad in [
            "",
            "2026-12-15T09:30:00.123",   // no Z
            "2026-12-15 09:30:00.123Z",  // no T
            "2026-13-15T09:30:00.123Z",  // month 13
            "2026-02-30T09:30:00.123Z",  // Feb 30
            "2026-12-15T24:30:00.123Z",  // hour 24
            "2026-12-15T09:30:00.1234Z", // four millis
            "not-a-timestamp",
        ] {
            assert!(ts_to_millis(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn ts_now_is_parseable() {
        let ts = ts_now();
        let m = ts_to_millis(&ts).unwrap();
        assert!((unix_now_millis() - m).abs() < 5_000);
    }

    #[test]
    fn date_for_millis_is_utc_date() {
        assert_eq!(date_for_millis(0), "1970-01-01");
        assert_eq!(date_for_millis(951_782_400_000), "2000-02-29");
    }

    // -- writer ---------------------------------------------------------------

    #[test]
    fn writes_one_json_line_per_event_to_date_file() {
        let dir = tmp_dir("basic");
        let log = Log::open_at("run-basic", &dir).unwrap();
        log.speech_end("open explorer").unwrap();
        log.task_start("t1", "open explorer").unwrap();
        log.task_end("t1", Outcome::Pass, "done").unwrap();

        let path = log.path();
        assert_eq!(path.parent().unwrap(), dir);
        assert!(path.to_string_lossy().ends_with(".jsonl"));

        let lines = read_lines(&path);
        assert_eq!(lines.len(), 3);

        let e0 = parse_line(&lines[0]).unwrap();
        assert_eq!(e0.run_id, "run-basic");
        assert_eq!(e0.stage, Stage::Voice);
        assert_eq!(e0.event, events::SPEECH_END);
        assert_eq!(e0.task_id, None);
        assert_eq!(e0.data["text"], "open explorer");
        assert!(e0.ts.ends_with('Z'));

        let e2 = parse_line(&lines[2]).unwrap();
        assert_eq!(e2.stage, Stage::Task);
        assert_eq!(e2.event, events::TASK_END);
        assert_eq!(e2.task_id.as_deref(), Some("t1"));
        assert_eq!(e2.data["outcome"], "pass");
        assert_eq!(e2.data["reason"], "done");
    }

    #[test]
    fn appends_across_log_instances_and_keeps_field_order() {
        let dir = tmp_dir("append");
        let a = Log::open_at("run-x", &dir).unwrap();
        a.speech_start().unwrap();
        drop(a);
        let b = Log::open_at("run-x", &dir).unwrap();
        b.barge_in().unwrap();

        let lines = read_lines(&b.path());
        assert_eq!(lines.len(), 2);
        // preserve_order: schema order, ts first. Keys sit at ODD indices of
        // the quote-split (`{`, key, `:`, value, `,`, key, ...).
        assert!(lines[0].starts_with("{\"ts\":"), "{}", lines[0]);
        let order: Vec<&str> = lines[0]
            .split('"')
            .skip(1)
            .step_by(2)
            .filter(|k| matches!(*k, "ts" | "run_id" | "stage" | "event" | "data"))
            .collect();
        assert_eq!(order, vec!["ts", "run_id", "stage", "event", "data"]);
    }

    #[test]
    fn cloud_calls_are_countable_by_stage() {
        let dir = tmp_dir("cloud");
        let log = Log::open_at("run-cloud", &dir).unwrap();
        log.cloud_call("POST", "https://api.example.com/v1/messages").unwrap();
        log.cloud_call("GET", "https://example.com/x").unwrap();
        log.speech_end("local only").unwrap(); // localhost: no cloud line for this

        let entries: Vec<Entry> = read_lines(&log.path())
            .iter()
            .map(|l| parse_line(l).unwrap())
            .collect();
        let cloud = entries.iter().filter(|e| e.stage == Stage::Cloud).count();
        assert_eq!(cloud, 2, "offline-demo proof counts cloud/call lines");
    }

    #[test]
    fn log_dir_override_wins_and_fallback_is_appended() {
        let dir = tmp_dir("logdir");
        // Override branch: pure function, no process env touched (edition 2024
        // tests run in parallel threads; set_var would be unsound here).
        let nested = dir.join("nested");
        assert_eq!(log_dir_from(Some(nested.clone().into_os_string()), None).unwrap(), nested);
        assert!(nested.is_dir(), "override dir is created");
        // Fallback branch.
        let base = tmp_dir("logdir-base");
        let got = log_dir_from(None, Some(base.clone())).unwrap();
        assert_eq!(got, base.join("logs"));
        // Neither set: an explicit error, not a panic or a CWD write.
        assert!(log_dir_from(None, None).is_err());
    }

    #[test]
    fn the_data_root_is_in_appdata_unless_it_is_named() {
        let appdata = std::ffi::OsString::from(r"C:\Users\x\AppData\Roaming");
        assert_eq!(data_root_from(None, Some(appdata.clone())), Some(PathBuf::from(r"C:\Users\x\AppData\Roaming\LiteHands")));
        assert_eq!(data_root_from(Some(r"D:\lh".into()), Some(appdata.clone())), Some(PathBuf::from(r"D:\lh")));
        assert_eq!(data_root_from(Some("".into()), Some(appdata)), Some(PathBuf::from(r"C:\Users\x\AppData\Roaming\LiteHands")));
        assert_eq!(data_root_from(None, None), None);
    }

    /// One install over another: what 2.0.0 kept beside the program is in the
    /// new place after the first start, nothing the user has since changed
    /// there is written over at the next start, and the old place is as it was.
    #[test]
    fn old_data_is_taken_over_once_and_nothing_is_written_over_or_removed() {
        let old = tmp_dir("takeover-old");
        let new = tmp_dir("takeover-new");
        std::fs::write(old.join("settings.json"), r#"{"listen":"always"}"#).unwrap();
        std::fs::write(old.join("token"), "old-token").unwrap();
        std::fs::create_dir_all(old.join("theme")).unwrap();
        std::fs::write(old.join("theme").join("ring.png"), b"png").unwrap();
        std::fs::create_dir_all(old.join(".agents").join("LiteHands").join("memories")).unwrap();
        std::fs::write(old.join(".agents").join("LiteHands").join("memories").join("a.md"), "remembered").unwrap();
        std::fs::create_dir_all(old.join("logs")).unwrap();
        std::fs::write(old.join("logs").join("2026-12-01.jsonl"), "{}").unwrap();
        std::fs::write(old.join("LiteHands.exe"), b"the program").unwrap();

        let mut copied = take_over_old_data(&old, &new);
        copied.sort();
        assert_eq!(copied, vec![".agents/LiteHands/memories/a.md", "settings.json", "theme/ring.png", "token"]);
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), r#"{"listen":"always"}"#);
        assert!(!new.join("logs").exists() && !new.join("LiteHands.exe").exists(), "logs and the program are not taken");

        // The user changes a setting in the new version; an old file must not come back over it.
        std::fs::write(new.join("settings.json"), r#"{"listen":"off"}"#).unwrap();
        std::fs::write(old.join("settings.json"), r#"{"listen":"ptt"}"#).unwrap();
        assert!(take_over_old_data(&old, &new).is_empty(), "the second start copies nothing");
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), r#"{"listen":"off"}"#);

        // The old place is as it was: an older version started again finds its files.
        for kept in ["token", "theme/ring.png", ".agents/LiteHands/memories/a.md", "logs/2026-12-01.jsonl", "LiteHands.exe"] {
            assert!(old.join(kept).is_file(), "still in the old place: {kept}");
        }
        // A new user has no old place.
        assert!(take_over_old_data(&old.join("nothing-here"), &tmp_dir("takeover-new2")).is_empty());
        assert!(take_over_old_data(&new, &new).is_empty());
    }

    // -- reader ---------------------------------------------------------------

    #[test]
    fn parse_line_rejects_violations() {
        assert!(parse_line("").is_err());
        assert!(parse_line("[]").is_err());
        assert!(parse_line(r#"{"run_id":"r","stage":"act","event":"halt","data":{}}"#).is_err()); // no ts
        assert!(parse_line(r#"{"ts":"nope","run_id":"r","stage":"act","event":"halt","data":{}}"#).is_err());
        assert!(parse_line(r#"{"ts":"2026-12-15T09:30:00.000Z","run_id":"r","stage":"nowhere","event":"halt","data":{}}"#).is_err());
        assert!(parse_line(r#"{"ts":"2026-12-15T09:30:00.000Z","stage":"act","event":"halt","data":{}}"#).is_err()); // no run_id
        // Missing data parses as an empty object, not an error.
        let e = parse_line(r#"{"ts":"2026-12-15T09:30:00.000Z","run_id":"r","stage":"act","event":"halt"}"#).unwrap();
        assert_eq!(e.data, json!({}));
    }

    #[test]
    fn outcome_roundtrip() {
        for o in [Outcome::Pass, Outcome::Fail, Outcome::Halted] {
            assert_eq!(Outcome::parse(o.as_str()).unwrap(), o);
        }
        assert!(Outcome::parse("maybe").is_none());
    }
}