//! `grab_all` — live verification artifact (sub-ws2-perception.md):
//! writes one PNG per monitor and logs one `perceive/frame` line each.
//!
//! Sentinel ruling 2026-12-15: every capture a test or example makes is
//! DELETED at its end, no exceptions. So this example prints the paths,
//! waits for Enter (a human can look during the run), then deletes.
//!
//! cargo run -p lh-perceive --example grab_all -- --out <dir>

use std::path::PathBuf;

use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |name: &str| -> Option<String> {
        args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
    };
    let out = arg("--out").map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("lh-perceive-grab"));
    let run_id = arg("--run-id").unwrap_or_else(|| format!("grab-all-{}", lh_log::unix_now_millis() / 1000));

    if !lh_perceive::capture::set_dpi_awareness() {
        eprintln!("warning: DPI awareness context not set; capture may be virtualized on scaled monitors");
    }
    let layout = lh_perceive::capture::enumerate()?;
    std::fs::create_dir_all(&out)?;

    let log = lh_log::Log::open(&run_id)?;
    log.emit(lh_log::Stage::Perceive, lh_log::events::MODE_IDLE, json!({}))?;
    for m in &layout {
        let rgba = lh_perceive::capture::capture_monitor(m)?;
        let mut tracker = lh_perceive::idle::IdleTracker::new();
        let frame = tracker.observe(m, &rgba, 0)?.expect("first observe emits");
        let path = out.join(format!("monitor-{}.png", m.id));
        std::fs::write(&path, &frame.png)?;
        log.emit(
            lh_log::Stage::Perceive,
            lh_log::events::FRAME,
            json!({ "monitor": m.id, "w": frame.w, "h": frame.h, "bytes": frame.bytes() }),
        )?;
        println!(
            "monitor {}: {}x{} at ({},{}) primary={} -> {} ({}x{} sent)",
            m.id, m.width, m.height, m.left, m.top, m.primary, path.display(), frame.w, frame.h
        );
    }
    println!("run_id {run_id}; log {}", log.path().display());
    println!("captures in {} — press Enter to DELETE them (Sentinel ruling: no capture outlives its run)", out.display());
    let mut sink = String::new();
    let _ = std::io::stdin().read_line(&mut sink);
    std::fs::remove_dir_all(&out)?;
    println!("captures deleted");
    Ok(())
}