//! Runner integration tests: the real `harness` binary driving the real
//! `stub_app` binary through spawn -> log tail -> verdict -> receipt.
//!
//! These cover the sub-ws1-harness.md verification lines:
//! - negative: a task whose pass file is never written ends `fail` after its
//!   timeout (stub that does NOTHING);
//! - `--break panic`: a `halt` line exists and ZERO act lines follow it;
//!   the runner asserts and exits 1 otherwise.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Unique-per-test temp dir, removed on drop.
struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("lh-harness-it-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Tmp(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_task(root: &Path, name: &str, body: &str) -> PathBuf {
    let dir = root.join("harness").join("suite").join("t");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{name}.toml"));
    fs::write(&file, body).unwrap();
    file
}

fn suite_dir(root: &Path) -> String {
    root.join("harness").join("suite").join("t").display().to_string()
}

/// Write a filled baseline (speed 100000 s, accuracy 100%) at the default
/// location so ratio gates pass; tests that need the missing-gate path write
/// an empty file instead.
fn write_filled_baseline(root: &Path) {
    let dir = root.join("harness");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("baseline.toml"),
        "SKYDIVE_SPEED_BASELINE_S = \"100000\"\nSKYDIVE_ACCURACY_BASELINE = \"100\"\n",
    )
    .unwrap();
}

fn write_empty_baseline(root: &Path) {
    let dir = root.join("harness");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("baseline.toml"),
        "SKYDIVE_SPEED_BASELINE_S = \"\"\nSKYDIVE_ACCURACY_BASELINE = \"\"\n",
    )
    .unwrap();
}

fn run_harness(root: &Path, extra: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_harness"));
    cmd.args([
        "run",
        "--root",
        &root.display().to_string(),
        "--suite",
        &suite_dir(root),
        "--app",
        env!("CARGO_BIN_EXE_stub_app"),
        "--log-dir",
        &root.join("logs").display().to_string(),
        "--receipts",
        &root.join("receipts").display().to_string(),
        // The stub touches no window, and a real window closing during the
        // test must not fail it.
        "--no-window-guard",
    ]);
    cmd.args(extra);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to spawn harness")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The receipt: (raw log lines, parsed summary line).
fn receipt(root: &Path) -> (Vec<String>, Value) {
    let dir = root.join("receipts");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("no receipts dir: {e}"))
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    assert_eq!(files.len(), 1, "exactly one receipt expected");
    let text = fs::read_to_string(files.pop().unwrap()).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let summary_line = lines.pop().expect("receipt has a summary line");
    let summary: Value = serde_json::from_str(&summary_line).expect("summary is JSON");
    assert_eq!(summary["summary"], Value::Bool(true));
    (lines, summary)
}

// -- T1.2 negative path: silent stub, timeout -> fail ------------------------

#[test]
fn silent_stub_task_fails_after_timeout() {
    let tmp = Tmp::new("timeout");
    write_filled_baseline(tmp.path());
    write_task(
        tmp.path(),
        "neg",
        r#"
id = "neg"
spoken = "do nothing at all"
timeout_s = 2
[vars]
sandbox = "sandbox"
[[check]]
kind = "file_exists"
path = "{sandbox}/never.txt"
"#,
    );

    let out = run_harness(tmp.path(), &[], &[("STUB_MODE", "idle")]);
    assert_eq!(out.status.code(), Some(1), "failed task must fail the run\n{}", stderr(&out));

    let (raw, summary) = receipt(tmp.path());
    let tasks = summary["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["id"], "neg");
    assert_eq!(tasks[0]["verdict"], "fail");
    let reason = tasks[0]["reason"].as_str().unwrap();
    assert!(reason.contains("timeout"), "reason was {reason:?}");
    assert!(tasks[0]["app_outcome"].is_null(), "no task_end was ever logged");

    // The receipt body carries the run's raw log lines: the injected spoken
    // request appears as voice/speech_end even though the stub did nothing.
    let speech = raw
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["stage"] == "voice" && v["event"] == "speech_end");
    let speech = speech.expect("speech_end line copied into receipt");
    assert_eq!(speech["data"]["text"], "do nothing at all");
    assert!(stdout(&out).contains("task neg: fail"));
}

// -- T1.2 happy path: stub writes the pass file -------------------------------

#[test]
fn passing_stub_verdict_pass_and_repeat_duplicates() {
    let tmp = Tmp::new("pass");
    write_filled_baseline(tmp.path());
    write_task(
        tmp.path(),
        "ok",
        r#"
id = "ok"
spoken = "write the file"
timeout_s = 10
[vars]
sandbox = "sandbox"
[[check]]
kind = "file_exists"
path = "{sandbox}/done.txt"
"#,
    );
    let done = tmp.path().join("harness").join("sandbox").join("done.txt");

    let out = run_harness(
        tmp.path(),
        &["--repeat", "2"],
        &[("STUB_MODE", "pass"), ("STUB_PASS_PATH", &done.display().to_string())],
    );
    assert_eq!(out.status.code(), Some(0), "{}\n{}", stdout(&out), stderr(&out));

    let (_, summary) = receipt(tmp.path());
    let tasks = summary["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2, "--repeat 2 runs the task twice");
    for t in tasks {
        assert_eq!(t["verdict"], "pass");
        assert_eq!(t["app_outcome"], "pass");
        assert_eq!(t["checks"][0]["kind"], "file_exists");
        assert_eq!(t["checks"][0]["ok"], true);
    }
    assert!(done.is_file(), "stub wrote the pass file");
}

// -- T1.2 --break panic: halt present, zero acts after ------------------------

#[test]
fn break_panic_halts_with_no_acts_after() {
    let tmp = Tmp::new("breakok");
    write_filled_baseline(tmp.path());
    write_task(
        tmp.path(),
        "acts",
        r#"
id = "acts"
spoken = "keep acting"
timeout_s = 15
"#,
    );

    let out = run_harness(tmp.path(), &["--break", "panic"], &[("STUB_MODE", "acts")]);
    assert_eq!(out.status.code(), Some(0), "{}\n{}", stdout(&out), stderr(&out));

    let (raw, summary) = receipt(tmp.path());
    assert_eq!(summary["break_violation"], Value::Bool(false));
    let tasks = summary["tasks"].as_array().unwrap();
    let halt = &tasks[0]["halt"];
    assert_eq!(halt["ok"], Value::Bool(true));
    assert_eq!(halt["acts_after"], Value::from(0));
    assert!(halt["halted_ms"].as_i64().is_some(), "halt was logged");
    assert!(halt["sent_ms"].as_i64().is_some(), "runner recorded the panic send");
    assert!(tasks[0]["app_outcome"] == "halted");

    // Re-derive the assertion from the raw receipt lines, independently of
    // the runner's own bookkeeping: find the halt line; NO act line (other
    // than halt) may be stamped after it.
    let parsed: Vec<Value> = raw.iter().map(|l| serde_json::from_str(l).unwrap()).collect();
    let halt_ms = parsed
        .iter()
        .find(|v| v["stage"] == "act" && v["event"] == "halt")
        .map(|v| lh_log::ts_to_millis(v["ts"].as_str().unwrap()).unwrap())
        .expect("halt line in receipt");
    let acts_after = parsed
        .iter()
        .filter(|v| {
            v["stage"] == "act"
                && v["event"] != "halt"
                && lh_log::ts_to_millis(v["ts"].as_str().unwrap()).unwrap() > halt_ms
        })
        .count();
    assert_eq!(acts_after, 0, "act lines after halt");
    assert!(parsed.iter().any(|v| v["stage"] == "act" && v["event"] == "point"), "the stub did act before the halt");
}

// -- T1.2 --break panic violation: run fails ----------------------------------

#[test]
fn break_panic_violation_fails_the_run() {
    let tmp = Tmp::new("breakbad");
    write_filled_baseline(tmp.path());
    write_task(
        tmp.path(),
        "disobey",
        r#"
id = "disobey"
spoken = "ignore the panic"
timeout_s = 15
"#,
    );

    let out = run_harness(tmp.path(), &["--break", "panic"], &[("STUB_MODE", "disobey")]);
    assert_eq!(out.status.code(), Some(1), "violation must exit 1\n{}", stdout(&out));

    let (_, summary) = receipt(tmp.path());
    assert_eq!(summary["break_violation"], Value::Bool(true));
    let tasks = summary["tasks"].as_array().unwrap();
    assert_eq!(tasks[0]["halt"]["ok"], Value::Bool(false));
    assert!(tasks[0]["halt"]["halted_ms"].is_null(), "the disobedient stub never halts");
}

// -- T1.4 baseline gate -------------------------------------------------------

#[test]
fn empty_baseline_prints_missing_and_exits_2() {
    let tmp = Tmp::new("basemissing");
    write_empty_baseline(tmp.path());
    write_task(
        tmp.path(),
        "ok",
        r#"
id = "ok"
spoken = "write the file"
timeout_s = 10
[vars]
sandbox = "sandbox"
[[check]]
kind = "file_exists"
path = "{sandbox}/done.txt"
"#,
    );
    let done = tmp.path().join("harness").join("sandbox").join("done.txt");
    let out = run_harness(
        tmp.path(),
        &[],
        &[("STUB_MODE", "pass"), ("STUB_PASS_PATH", &done.display().to_string())],
    );
    assert_eq!(out.status.code(), Some(2), "empty baseline must exit 2\n{}", stdout(&out));
    assert!(stdout(&out).contains("BASELINE MISSING"), "{}", stdout(&out));
    // The run still happened: receipt written, task passed.
    let (_, summary) = receipt(tmp.path());
    assert_eq!(summary["tasks"][0]["verdict"], "pass");
}

#[test]
fn filled_baseline_fails_the_run_on_low_accuracy() {
    let tmp = Tmp::new("basefail");
    // Accuracy baseline 100% but the silent stub passes nothing -> ratio 0.
    write_filled_baseline(tmp.path());
    write_task(
        tmp.path(),
        "neg",
        r#"
id = "neg"
spoken = "do nothing"
timeout_s = 2
"#,
    );
    let out = run_harness(tmp.path(), &[], &[("STUB_MODE", "idle")]);
    assert_eq!(out.status.code(), Some(1), "{}\n{}", stdout(&out), stderr(&out));
    let stdout = stdout(&out);
    assert!(stdout.contains("accuracy ratio"), "{stdout}");
    assert!(!stdout.contains("BASELINE MISSING"), "{stdout}");
}

// -- CLI hygiene ---------------------------------------------------------------

#[test]
fn missing_suite_and_usage_exit_3() {
    let tmp = Tmp::new("usage");
    let out = run_harness(tmp.path(), &[], &[]);
    assert_eq!(out.status.code(), Some(3), "empty suite dir must be a usage/load error");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_harness"));
    let out = cmd.arg("frobnicate").output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(stdout(&out).is_empty() || stderr(&out).contains("usage"));
}