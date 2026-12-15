//! The D7 proof: halt within 200 ms of the injected panic, and ZERO `act`
//! lines after the halt. Same stdin contract WS1's harness `--break panic`
//! uses, driven directly here so `cargo test -p lh-act` stays self-contained.

use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

#[test]
fn panic_halts_within_200ms_with_zero_acts_after() {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("lh-act-panic-{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir.join("logs")).unwrap();
    let task = dir.join("task.toml");
    fs::write(&task, "id = \"probe\"\nspoken = \"act forever\"\ntimeout_s = 30\n").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_panic_probe"))
        .args(["--headless", "--script", &task.display().to_string()])
        .env("LITEHANDS_LOG_DIR", dir.join("logs"))
        .env("LITEHANDS_RUN_ID", "probe-run")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn panic_probe");

    // Wait for the probe's first act line so the panic lands mid-activity.
    let log_path = dir
        .join("logs")
        .join(format!("{}.jsonl", lh_log::date_for_millis(lh_log::unix_now_millis())));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut acted = 0;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(&log_path) {
            acted = text
                .lines()
                .filter(|l| l.contains("\"act\"") && l.contains("\"point\""))
                .count();
            if acted >= 2 {
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(acted >= 2, "probe only acted {acted} times before the panic");

    let sent_ms = lh_log::unix_now_millis();
    child.stdin.as_mut().expect("probe stdin").write_all(b"panic\n").expect("write panic");
    child.stdin.as_mut().expect("probe stdin").flush().expect("flush panic");
    let status = child.wait().expect("probe exits after halt");
    assert!(status.success(), "probe exit: {status}");

    // Parse the log: halt latency and the zero-acts-after rule.
    let text = fs::read_to_string(&log_path).unwrap();
    let entries: Vec<serde_json::Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let halted = entries
        .iter()
        .find(|v| v["stage"] == "act" && v["event"] == "halt")
        .expect("halt line present");
    let halted_ms = lh_log::ts_to_millis(halted["ts"].as_str().unwrap()).unwrap();
    let latency = halted_ms - sent_ms;
    assert!(latency <= 200, "halt took {latency} ms, target < 200 ms");

    let acts_after = entries
        .iter()
        .filter(|v| v["stage"] == "act" && v["event"] != "halt")
        .filter(|v| lh_log::ts_to_millis(v["ts"].as_str().unwrap()).unwrap() > halted_ms)
        .count();
    assert_eq!(acts_after, 0, "input events after the halt");
    assert!(
        entries.iter().filter(|v| v["stage"] == "act" && v["event"] == "point").count() >= 2,
        "the probe was acting before the panic"
    );

    let _ = fs::remove_dir_all(&dir);
}