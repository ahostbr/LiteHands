//! `panic_probe` — test stand-in for the WS5 app shell's action loop.
//!
//! Honors the WS1 app contract (`--headless --script <task.toml>`, stdin
//! `panic`) so the harness `--break panic` path — or this crate's own
//! integration test — can prove the D7 rule end to end: halt within 200 ms,
//! and ZERO `act` lines after the halt.
//!
//! It acts through the same `ActionRunner` and `Safety` as the real app, so
//! this proves the shipped halt path, not a copy of it.

use std::{
    env, fs,
    io::{BufRead, Write},
    sync::Arc,
    thread,
    time::Duration,
};

use lh_act::{
    actions::{ActionRunner, Mode},
    input::{InputBackend, RecordingBackend},
    safety::Safety,
};
use lh_log::Log;

fn main() {
    if let Err(e) = real_main() {
        eprintln!("panic_probe: {e}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let script = args
        .iter()
        .position(|a| a == "--script")
        .and_then(|i| args.get(i + 1))
        .ok_or_else(|| "--script <task.toml> is required".to_string())?;
    let text = fs::read_to_string(script).map_err(|e| format!("{script}: {e}"))?;
    let id = text
        .lines()
        .find_map(|l| l.strip_prefix("id ="))
        .and_then(|v| v.trim().trim_matches('"').split('"').next().map(str::to_string))
        .unwrap_or_else(|| "probe".to_string());

    let run_id = env::var("LITEHANDS_RUN_ID").unwrap_or_else(|_| "panic-probe".to_string());
    let log = Arc::new(Log::open(&run_id).map_err(|e| e.to_string())?);
    let safety = Safety::new(log.clone(), Some(id.clone()));
    let backend = Arc::new(RecordingBackend::new());
    let runner = ActionRunner::new(backend.clone(), safety.clone(), log, Some(id), Mode::Auto);
    let release_backend = backend.clone();
    safety.add_hook(Arc::new(move |_reason| {
        let _ = release_backend.release_held();
    }));

    thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            if line.map(|l| l.trim() == "panic").unwrap_or(false) {
                let _ = safety.halt("panic");
                return;
            }
        }
    });

    let mut i = 0i32;
    while runner.point(100 + (i % 10) * 30, 150).is_ok() {
        i += 1;
        thread::sleep(Duration::from_millis(5));
    }
    let _ = std::io::stdout().flush();
    Ok(())
}