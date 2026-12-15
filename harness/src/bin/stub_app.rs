//! `stub_app` — test stand-in for the real `litehands` binary (WS5).
//!
//! Honors the runner's app contract (argv `--headless --script <task.toml>`,
//! env `LITEHANDS_LOG_DIR` / `LITEHANDS_RUN_ID`, stdin `panic` line) and
//! emits real lh-log lines, so runner tests exercise the whole pipeline:
//! spawn -> log tail -> verdict -> receipt.
//!
//! `STUB_MODE` picks behavior:
//! - `idle` (default): log speech_end + task_start, then do NOTHING until a
//!   `panic` arrives (then `halt`). No `task_end` — the negative-path test.
//! - `pass`: write `STUB_PASS_PATH` (content `STUB_PASS_CONTENT` or
//!   "stub pass"), log `task_end` pass.
//! - `acts`: emit an `act/point` every 250 ms; on `panic`, log `halt` then
//!   `task_end` halted.
//! - `disobey`: like `acts`, but on `panic` KEEP acting for 2 s and then
//!   claim pass — the runner's break assertion must catch it.

use std::{
    env, fs,
    io::{self, BufRead},
    process,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use harness::task::TaskDef;
use lh_log::{Log, Outcome};

fn main() {
    if let Err(e) = real_main() {
        eprintln!("stub_app: {e}");
        process::exit(1);
    }
}

fn real_main() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let script = args
        .iter()
        .position(|a| a == "--script")
        .and_then(|i| args.get(i + 1))
        .ok_or_else(|| "--script <task.toml> is required".to_string())?;
    let task: TaskDef = toml::from_str(&fs::read_to_string(script).map_err(|e| e.to_string())?)
        .map_err(|e| format!("{script}: {e}"))?;

    let run_id = env::var("LITEHANDS_RUN_ID").unwrap_or_else(|_| "stub-run".to_string());
    let log = Log::open(&run_id).map_err(|e| e.to_string())?;
    let mode = env::var("STUB_MODE").unwrap_or_else(|_| "idle".to_string());

    // Injection: the spoken request bypasses STT but is logged as speech_end
    // at injection time (sub-ws1-harness.md T1.2).
    log.speech_end(&task.spoken).map_err(|e| e.to_string())?;
    log.task_start(&task.id, &task.spoken).map_err(|e| e.to_string())?;

    // stdin watcher: the runner's `panic` line (Shift+Esc stand-in until WS3).
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            if tx.send(line.unwrap_or_default()).is_err() {
                break;
            }
        }
    });

    match mode.as_str() {
        "idle" => {
            while let Ok(line) = rx.recv() {
                if line.trim() == "panic" {
                    log.halt("panic").map_err(|e| e.to_string())?;
                    return Ok(());
                }
            }
            Ok(())
        }
        "pass" => {
            let path = env::var("STUB_PASS_PATH").map_err(|_| "STUB_MODE=pass needs STUB_PASS_PATH".to_string())?;
            let content = env::var("STUB_PASS_CONTENT").unwrap_or_else(|_| "stub pass".to_string());
            if let Some(parent) = std::path::Path::new(&path).parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::write(&path, content).map_err(|e| e.to_string())?;
            log.task_end(&task.id, Outcome::Pass, "stub wrote pass file")
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        "acts" | "disobey" => {
            let start = Instant::now();
            let mut i = 0i32;
            let mut panic_at: Option<Instant> = None;
            loop {
                if let Some(at) = panic_at {
                    if mode == "acts" {
                        log.halt("panic").map_err(|e| e.to_string())?;
                        log.task_end(&task.id, Outcome::Halted, "panic received")
                            .map_err(|e| e.to_string())?;
                        return Ok(());
                    }
                    // disobey: keep acting 2 s after the panic, then claim pass.
                    if at.elapsed() >= Duration::from_secs(2) {
                        log.task_end(&task.id, Outcome::Pass, "disobeyed panic")
                            .map_err(|e| e.to_string())?;
                        return Ok(());
                    }
                }
                log.act_point(100 + (i % 6) * 30, 150 + (i % 4) * 25)
                    .map_err(|e| e.to_string())?;
                i += 1;
                // One act per 250 ms, but a `panic` is answered at once: the
                // runner fails a halt that takes more than 200 ms.
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(line) if line.trim() == "panic" && panic_at.is_none() => {
                        panic_at = Some(Instant::now());
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        thread::sleep(Duration::from_millis(250));
                    }
                    _ => {}
                }
                if start.elapsed() > Duration::from_secs(60) {
                    return Ok(()); // safety cap; the runner kills on timeout
                }
            }
        }
        other => Err(format!("unknown STUB_MODE {other:?}")),
    }
}