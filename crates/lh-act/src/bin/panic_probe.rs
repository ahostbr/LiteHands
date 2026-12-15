//! `panic_probe` — test stand-in for the WS5 app shell's action loop.
//!
//! Honors the WS1 app contract (`--headless --script <task.toml>`, stdin
//! `panic`) so the harness `--break panic` path — or this crate's own
//! integration test — can prove the D7 rule end to end: halt within 200 ms,
//! and ZERO `act` lines after the halt.
//!
//! The action loop and the halt path serialize on one mutex: an act line can
//! never land between the halt flag going up and the halt log line, which is
//! what makes "zero acts after halt" deterministic instead of hopeful.

use std::{
    env, fs,
    io::{BufRead, Write},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use lh_act::{
    input::{InputBackend, MouseEvent, RecordingBackend},
    safety::Safety,
};
use lh_log::{Log, Stage, events};
use serde_json::json;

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
    let safety = Safety::new(log.clone(), Some(id));
    let backend = Arc::new(RecordingBackend::new());

    // Halt releases held input (T3.6) — the probe holds nothing, but the
    // hook wiring is the shape WS5's loop will copy.
    let release_backend = backend.clone();
    safety.add_hook(Arc::new(move |_reason| {
        let _ = release_backend.release_held();
    }));

    // Serializes the action loop against the halt path.
    let state = Arc::new(Mutex::new(()));

    let halt_safety = safety.clone();
    let halt_state = state.clone();
    thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            if line.map(|l| l.trim() == "panic").unwrap_or(false) {
                let _guard = halt_state.lock().unwrap();
                let _ = halt_safety.halt("panic");
                return;
            }
        }
    });

    let mut i = 0i32;
    loop {
        {
            let _guard = state.lock().unwrap();
            if safety.is_halted() {
                break;
            }
            let _ = log.emit(
                Stage::Act,
                events::POINT,
                json!({ "x": 100 + (i % 10) * 30, "y": 150 }),
            );
            let _ = backend.send(&lh_act::input::InputEvent::Mouse(MouseEvent::Move {
                x: 100 + (i % 10) * 30,
                y: 150,
            }));
        }
        i += 1;
        thread::sleep(Duration::from_millis(100));
    }
    let _ = std::io::stdout().flush();
    Ok(())
}