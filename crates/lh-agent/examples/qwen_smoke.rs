//! Model-only smoke: the real AgentLoop and Basalt backend, with NOTHING
//! touching the desktop. Input is recorded (never sent to the OS), apps and
//! URLs are recorded (never opened), and the "screen" is the explain-1
//! fixture image, so the run checks vision, tool calls and point mapping on
//! whatever model Basalt has loaded.
//!
//! Uses the server as a client only; never starts or loads a model.
//!
//! ```text
//! cargo run -p lh-agent --example qwen_smoke [-- <basalt url>]
//! ```
//!
//! Prints the model's turns, its tool calls and where its points landed,
//! then deletes its temp log.

use std::sync::Arc;
use std::time::Instant;

use lh_act::actions::{ActionRunner, Mode};
use lh_act::input::{InputEvent, MouseEvent, RecordingBackend};
use lh_act::lh_perceive::monitors::Monitor;
use lh_act::safety::Safety;
use lh_act::tools::{RecordingLauncher, Tools};
use lh_agent::agent::{AgentLoop, ModelChoice, Shot, TaskInput, TaskOutcome};
use lh_agent::backend::{BackendSettings, build_backend};
use lh_log::Log;

fn main() -> Result<(), String> {
    let base = std::env::args().nth(1).unwrap_or_else(|| "http://127.0.0.1:8091".to_string());
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../harness/fixtures/error.png");
    let png = std::fs::read(fixture).map_err(|e| format!("{fixture}: {e}"))?;

    let dir = std::env::temp_dir().join(format!("lh-qwen-smoke-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let result = run(&base, png, &dir);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn run(base: &str, png: Vec<u8>, dir: &std::path::Path) -> Result<(), String> {
    let log = Arc::new(Log::open_at("qwen-smoke", dir).map_err(|e| e.to_string())?);
    let safety = Safety::new(log.clone(), None);
    let input = Arc::new(RecordingBackend::new());
    let launcher = Arc::new(RecordingLauncher::new());
    let runner = ActionRunner::new(input.clone(), safety.clone(), log.clone(), None, Mode::Auto);
    let tools = Tools::new(log.clone(), safety.clone(), None, launcher.clone());
    let settings = BackendSettings { base_url: Some(base.to_string()), video: false, ..BackendSettings::default() };
    let backend = build_backend(&settings)?;
    let agent = AgentLoop::new(
        backend,
        None,
        false,
        runner,
        tools,
        safety,
        log.clone(),
        ModelChoice::Served { base_url: base.to_string() },
    )?;

    // The fixture stands in for a 1280x800 monitor, sent at full size.
    let monitor = Monitor { id: 0, left: 0, top: 0, width: 1280, height: 800, primary: true, scale: 1.0 };
    let started = Instant::now();
    let outcome = agent.run_task(TaskInput {
        task_id: "qwen-smoke".into(),
        transcript: "Why is this erroring? Point at what is wrong, then answer in one or two sentences.".into(),
        shots: vec![Shot { monitor, w: 1280, h: 800, jpeg: to_jpeg(&png)?, gray: None }],
        system: None,
    })?;
    let secs = started.elapsed().as_secs_f64();

    println!("outcome after {secs:.1}s: {outcome:?}");
    for line in std::fs::read_to_string(log.path()).map_err(|e| e.to_string())?.lines() {
        let entry = lh_log::parse_line(line).map_err(|e| e.to_string())?;
        match entry.event.as_str() {
            "turn_end" | "tool_call" | "point" | "click" | "draw" | "task_end" | "request" => {
                println!("{} {}/{} {}", entry.ts, entry.stage.as_str(), entry.event, entry.data);
            }
            _ => {}
        }
    }
    let points: Vec<(i32, i32)> = input
        .recorded()
        .into_iter()
        .filter_map(|e| match e {
            InputEvent::Mouse(MouseEvent::Move { x, y }) => Some((x, y)),
            _ => None,
        })
        .collect();
    // error.meta.toml: the error box in image pixels, and its key phrase.
    println!("pointer moves: {points:?}");
    if let TaskOutcome::Completed { text } = &outcome {
        println!("answer has the key phrase 0x80040154: {}", text.contains("0x80040154"));
    }
    // Pointing is judged from the act lines above (point, click, or a drawn
    // mark: ring centre, arrow tip, box centre) against 440,300 400x200.
    println!("apps/urls the model asked for (recorded, not opened): {:?}", launcher.targets.lock().unwrap());
    Ok(())
}

/// The agent sends JPEG (Sentinel 3f500b60); the fixture is a PNG.
fn to_jpeg(png: &[u8]) -> Result<Vec<u8>, String> {
    let rgb = image::load_from_memory(png).map_err(|e| format!("fixture: {e}"))?.to_rgb8();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&rgb).map_err(|e| e.to_string())?;
    Ok(out)
}
