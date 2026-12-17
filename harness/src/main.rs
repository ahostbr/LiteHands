//! `harness` CLI — the headless task-suite runner (T1466 WS1, T1.2/T1.4).
//!
//! ```text
//! harness run --suite <name|dir> [--app <path>] [--break panic] [--repeat <n>]
//!             [--timeout <s>] [--root <dir>] [--log-dir <dir>] [--receipts <dir>]
//! ```
//!
//! `--suite` is a suite name under `<root>/harness/suite/` or a direct path
//! to a directory of `*.toml` tasks. `--app` defaults to the release build
//! `<root>/target/release/litehands-app`, else `litehands` on PATH; tests
//! point it at the stub. A debug build is named as such, with a warning.
//!
//! Exit codes: 3 usage/internal error; 1 if a `--break panic` assertion was
//! violated, a window that was open before the run is gone at its end (the
//! window guard; `--no-window-guard` turns it off, for the runner's own tests),
//! or the baseline ratios fail (speed < 0.8x or accuracy < 0.5x);
//! 2 while `harness/baseline.toml` is empty (BASELINE MISSING, decision D13);
//! 0 otherwise.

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
    let mut app: Option<String> = None;
    let mut root = env::current_dir().map_err(|e| e.to_string())?;
    let mut log_dir: Option<PathBuf> = None;
    let mut receipts: Option<PathBuf> = None;
    let mut repeat = 1u32;
    let mut timeout: Option<u64> = None;
    let mut break_panic = false;
    let mut baseline_path: Option<PathBuf> = None;
    let mut protect_windows = true;
    let mut only_area: Option<[i32; 4]> = None;

    let rest = &args[1..];
    let mut i = 0;
    while i < rest.len() {
        let value = |name: &str| -> Result<String, String> {
            rest.get(i + 1)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match rest[i].as_str() {
            "--no-window-guard" => {
                protect_windows = false;
                i += 1;
                continue;
            }
            "--only-area" => only_area = Some(lh_act::lh_perceive::monitors::parse_area(&value("--only-area")?)?),
            "--suite" => suite = Some(value("--suite")?),
            "--app" => app = Some(value("--app")?),
            "--root" => root = PathBuf::from(value("--root")?),
            "--log-dir" => log_dir = Some(PathBuf::from(value("--log-dir")?)),
            "--receipts" => receipts = Some(PathBuf::from(value("--receipts")?)),
            "--baseline" => baseline_path = Some(PathBuf::from(value("--baseline")?)),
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
    let baseline_default = root.join("harness").join("baseline.toml");
    let app = app.unwrap_or_else(|| runner::default_app(&root));
    let build = runner::app_build(&app);
    println!("app: {app} ({build} build)");
    if build == "debug" {
        println!(
            "  WARNING: a debug build; screenshots cost ~3 s more a round than in release \
             (2026-12-16), so its timings say nothing about LiteHands' speed"
        );
    }

    let opts = Options {
        root,
        suite_dir,
        app,
        log_dir,
        receipts_dir: receipts,
        repeat,
        timeout_override: timeout,
        break_panic,
        protect_windows,
        only_area,
    };
    if only_area.is_some() && !protect_windows {
        return Err("--only-area needs the window guard".into());
    }

    let outcome = runner::run_suite(&opts)?;

    // Print per-task verdicts.
    for task in &outcome.tasks {
        println!("task {}: {} ({})", task.id, task.verdict, task.reason);
        for check in task.checks.iter().filter(|c| !c.ok) {
            println!("  check {} FAILED: {}", check.kind, check.detail);
        }
        for line in &task.cleanup {
            println!("  cleanup: {line}");
        }
        if opts.only_area.is_some() {
            println!("  live: skipped steps={} human pauses={} latency={:?} ms", task.skipped_steps, task.human_pauses, task.latency_ms);
            for line in &task.live {
                println!("  live: {line}");
            }
        }
        let sc = &task.screen_checks;
        if sc.near + sc.elsewhere + sc.none + sc.stale_refused + sc.repeat_refused + sc.skipped > 0 {
            println!(
                "  screen checks: near={} elsewhere={} none={} stale_refused={} repeat_refused={} skipped={} p50={:?} ms",
                sc.near, sc.elsewhere, sc.none, sc.stale_refused, sc.repeat_refused, sc.skipped, sc.check_ms_p50
            );
        }
        for t in &task.turns {
            println!(
                "  turn {}: {} via {} | clips={} {:.1}s {}f {}B enc={}ms | look={:?}ms | first_token={:?}ms model={:?}ms prompt={:?}tok{}",
                t.turn,
                t.mode.as_deref().unwrap_or("-"),
                t.source.as_deref().unwrap_or("-"),
                t.clips,
                t.clip_seconds,
                t.clip_frames,
                t.clip_bytes,
                t.clip_encode_ms,
                t.look_ms,
                t.first_token_ms,
                t.model_ms,
                t.prompt_tokens,
                t.video_off.as_deref().map(|r| format!(" | video OFF: {r}")).unwrap_or_default(),
            );
        }
        if let Some(h) = &task.halt {
            println!(
                "  break: ok={} sent={:?} halted={:?} latency_ms={:?} acts_after={:?}",
                h.ok, h.sent_ms, h.halted_ms, h.latency_ms, h.acts_after
            );
        }
    }
    for line in &outcome.prior_leftovers {
        println!("left by an earlier run: {line}");
    }
    println!("protected windows (open before the run): {}", outcome.protected_count);
    for title in &outcome.protected_closed {
        println!("  PROTECTED WINDOW CLOSED during the run: {title:?}");
    }
    for line in &outcome.swept {
        println!("end sweep: {line}");
    }
    for line in &outcome.windows_left {
        println!("  RUN WINDOW LEFT OPEN: {line}");
    }
    match outcome.p50_latency_ms {
        Some(ms) => println!("p50 latency (t_first_action - t_speech_end): {ms} ms"),
        None => println!("p50 latency: n/a (no task produced an action)"),
    }

    let receipt_path = write_receipt(&opts, &outcome, &suite)?;
    println!("receipt: {}", receipt_path.display());

    // Baseline gate (T1466 D13): empty baseline -> BASELINE MISSING, exit 2.
    // A break violation outranks the gate: acts after halt fail the run no
    // matter what the ratios say.
    if outcome.break_violation || !outcome.protected_closed.is_empty() || !outcome.windows_left.is_empty() {
        return Ok(1);
    }
    let baseline_path = baseline_path.unwrap_or(baseline_default);
    let baseline = harness::baseline::load(&baseline_path)?;
    let total = outcome.tasks.len() as f64;
    let passed = outcome.tasks.iter().filter(|t| t.verdict == "pass").count() as f64;
    let pass_rate = if total > 0.0 { 100.0 * passed / total } else { 0.0 };
    let gate = harness::baseline::evaluate(&baseline, outcome.p50_latency_ms, pass_rate);
    for line in &gate.lines {
        println!("{line}");
    }
    if gate.missing {
        println!(
            "BASELINE MISSING — fill SKYDIVE_SPEED_BASELINE_S and SKYDIVE_ACCURACY_BASELINE in {}",
            baseline_path.display()
        );
        return Ok(2);
    }
    Ok(if gate.ok == Some(true) { 0 } else { 1 })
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
        "only_area": opts.only_area,
        "protected_windows": outcome.protected_count,
        "protected_list": outcome.protected_list,
        "protected_closed": outcome.protected_closed,
        "app": opts.app,
        "app_build": runner::app_build(&opts.app),
        "prior_leftovers": outcome.prior_leftovers,
        "swept": outcome.swept,
        "windows_left": outcome.windows_left,
        "p50_latency_ms": outcome.p50_latency_ms,
        "tasks": outcome.tasks,
    });
    content.push_str(&serde_json::to_string(&summary).map_err(|e| e.to_string())?);
    content.push('\n');
    fs::write(&path, content).map_err(|e| e.to_string())?;
    Ok(path)
}

fn usage() -> String {
    "usage: harness run --suite <name|dir> [--app <path>] [--break panic] [--repeat <n>] [--no-window-guard]\n\
     \x20          [--only-area <left,top,right,bottom>]   (a live run limited to one monitor)\n\
     \x20          [--timeout <s>] [--root <dir>] [--log-dir <dir>] [--receipts <dir>]\n\
     \x20          [--baseline <file>]\n\
     \n\
     Runs the task suite headless: spawns the app per task (--headless --script),\n\
     injects the spoken request as text, waits for task_end, checks outcomes on\n\
     disk/geometry, and writes receipts/<ts>.jsonl. Defaults: --app litehands,\n\
     --root <cwd>, suite <root>/harness/suite/<name>, receipts <root>/harness/receipts,\n\
     baseline <root>/harness/baseline.toml.\n\
     Windows open at the start are protected: the app refuses input into them,\n\
     and one that is gone at the end fails the run.\n\
     Exit: 0 ratios ok; 1 break violation, protected window closed, run window left open,\n\
     \x20     or ratio fail;\n\
     2 baseline missing;\n\
     3 usage/internal error."
        .to_string()
}