//! `harness` CLI — the headless task-suite runner (T1466 WS1, T1.2/T1.4).
//!
//! ```text
//! harness run --suite <name|dir> [--app <path>] [--break panic] [--repeat <n>]
//!             [--timeout <s>] [--root <dir>] [--log-dir <dir>] [--receipts <dir>]
//! ```
//!
//! `--suite` is a suite name under `<root>/harness/suite/` or a direct path
//! to a directory of `*.toml` tasks. `--app` defaults to `litehands` on PATH
//! (the real binary lands with WS5); tests point it at the stub.
//!
//! Exit codes: 3 usage/internal error; then (WS1 interim, before the T1.4
//! baseline gate) 1 if any task failed or a `--break panic` assertion was
//! violated, 0 otherwise. T1.4 inserts the baseline gate: `BASELINE MISSING`
//! exit 2 while `harness/baseline.toml` is empty.

use std::{env, fs, path::PathBuf, process};

use harness::runner::{self, Options};
use serde_json::json;

fn main() {
    let code = match real_main() {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("harness: {msg}");
            3
        }
    };
    process::exit(code);
}

fn real_main() -> Result<i32, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(command) = args.first() else {
        return Err(usage());
    };
    if command != "run" {
        return Err(usage());
    }

    let mut suite: Option<String> = None;
    let mut app = "litehands".to_string();
    let mut root = env::current_dir().map_err(|e| e.to_string())?;
    let mut log_dir: Option<PathBuf> = None;
    let mut receipts: Option<PathBuf> = None;
    let mut repeat = 1u32;
    let mut timeout: Option<u64> = None;
    let mut break_panic = false;

    let rest = &args[1..];
    let mut i = 0;
    while i < rest.len() {
        let value = |name: &str| -> Result<String, String> {
            rest.get(i + 1)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match rest[i].as_str() {
            "--suite" => suite = Some(value("--suite")?),
            "--app" => app = value("--app")?,
            "--root" => root = PathBuf::from(value("--root")?),
            "--log-dir" => log_dir = Some(PathBuf::from(value("--log-dir")?)),
            "--receipts" => receipts = Some(PathBuf::from(value("--receipts")?)),
            "--repeat" => repeat = value("--repeat")?.parse().map_err(|e| format!("--repeat: {e}"))?,
            "--timeout" => timeout = Some(value("--timeout")?.parse().map_err(|e| format!("--timeout: {e}"))?),
            "--break" => {
                let v = value("--break")?;
                if v != "panic" {
                    return Err(format!("--break supports only 'panic', got {v:?}"));
                }
                break_panic = true;
            }
            other => return Err(format!("unknown argument {other:?}\n{}", usage())),
        }
        i += 2;
    }

    let suite = suite.ok_or_else(|| format!("--suite is required\n{}", usage()))?;
    let suite_dir = {
        let direct = PathBuf::from(&suite);
        if direct.is_dir() {
            direct
        } else {
            root.join("harness").join("suite").join(&suite)
        }
    };
    if !suite_dir.is_dir() {
        return Err(format!("suite directory not found: {}", suite_dir.display()));
    }
    let log_dir = match log_dir {
        Some(d) => d,
        None => lh_log::log_dir().map_err(|e| format!("no --log-dir and no default: {e}"))?,
    };
    let receipts = receipts.unwrap_or_else(|| root.join("harness").join("receipts"));

    let opts = Options {
        root,
        suite_dir,
        app,
        log_dir,
        receipts_dir: receipts,
        repeat,
        timeout_override: timeout,
        break_panic,
    };

    let outcome = runner::run_suite(&opts)?;

    // Print per-task verdicts.
    for task in &outcome.tasks {
        println!("task {}: {} ({})", task.id, task.verdict, task.reason);
        for check in task.checks.iter().filter(|c| !c.ok) {
            println!("  check {} FAILED: {}", check.kind, check.detail);
        }
        if let Some(h) = &task.halt {
            println!(
                "  break: ok={} sent={:?} halted={:?} latency_ms={:?} acts_after={:?}",
                h.ok, h.sent_ms, h.halted_ms, h.latency_ms, h.acts_after
            );
        }
    }
    match outcome.p50_latency_ms {
        Some(ms) => println!("p50 latency (t_first_action - t_speech_end): {ms} ms"),
        None => println!("p50 latency: n/a (no task produced an action)"),
    }

    let receipt_path = write_receipt(&opts, &outcome, &suite)?;
    println!("receipt: {}", receipt_path.display());

    // WS1 interim exit rule (T1.4 replaces the tail of this with the
    // baseline gate: BASELINE MISSING -> 2, ratio checks -> 1/0).
    if outcome.break_violation {
        return Ok(1);
    }
    if outcome.tasks.iter().any(|t| t.verdict == "fail") {
        return Ok(1);
    }
    Ok(0)
}

fn write_receipt(opts: &Options, outcome: &runner::RunOutcome, suite: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(&opts.receipts_dir).map_err(|e| e.to_string())?;
    let ts = lh_log::ts_now();
    let file_name = ts.replace(':', "-");
    let path = opts.receipts_dir.join(format!("{file_name}.jsonl"));

    let mut content = String::new();
    for line in &outcome.raw_lines {
        content.push_str(line);
        content.push('\n');
    }
    let summary = json!({
        "summary": true,
        "ts": ts,
        "run_id": outcome.run_id,
        "suite": suite,
        "repeat": opts.repeat,
        "break_panic": opts.break_panic,
        "break_violation": outcome.break_violation,
        "p50_latency_ms": outcome.p50_latency_ms,
        "tasks": outcome.tasks,
    });
    content.push_str(&serde_json::to_string(&summary).map_err(|e| e.to_string())?);
    content.push('\n');
    fs::write(&path, content).map_err(|e| e.to_string())?;
    Ok(path)
}

fn usage() -> String {
    "usage: harness run --suite <name|dir> [--app <path>] [--break panic] [--repeat <n>]\n\
     \x20          [--timeout <s>] [--root <dir>] [--log-dir <dir>] [--receipts <dir>]\n\
     \n\
     Runs the task suite headless: spawns the app per task (--headless --script),\n\
     injects the spoken request as text, waits for task_end, checks outcomes on\n\
     disk/geometry, and writes receipts/<ts>.jsonl. Defaults: --app litehands,\n\
     --root <cwd>, suite <root>/harness/suite/<name>, receipts <root>/harness/receipts."
        .to_string()
}