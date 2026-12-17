//! `litehands-app --probe change`: measure the screen checks (ideas #2 and
//! #3) on the real desktop with the real capture, and write a receipt.
//!
//! It opens `harness/fixtures/change-window.ps1`, a small dark window that
//! never takes the focus: a clock ticking every second and a caret-like bar
//! blinking (noise), and a word added every 5 s (a real change, logged with
//! its time). Then, over and over, it does what the agent does around an
//! action, minus the action: the screenshot the model would see, a pause the
//! length of a model turn, then `Verifier::around` with an action that sends
//! nothing. Each sample is a no-op, so every "changed" verdict on a sample
//! with no word added is a false change, and every "none" on a sample with
//! one is a miss. No input is sent at any point.
//!
//! Two kinds of samples alternate: a click at the window's centre (its region
//! is a small square, the clock is outside it), and a key press whose region
//! is the whole window (the clock and the caret inside it: the hard case).

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lh_act::safety::Safety;
use lh_agent::agent::Shot;
use lh_agent::verify::{Area, Probe, Verifier};
use lh_log::{Log, Stage};
use litetui_backends::request::ToolCall;
use serde_json::{Value, json};

/// What one no-op sample found.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    /// "click" or "key".
    pub kind: &'static str,
    /// near | elsewhere | none | stale
    pub verdict: String,
    /// A word was added after the check's "before" picture: a real change
    /// the check should report.
    pub real_change: bool,
    /// A word was added between the model's screenshot and the "before"
    /// picture: those pixels are masked as moving on their own, so the
    /// sample measures neither noise nor detection and is left out.
    pub prior_change: bool,
    /// The check's own time, before + after (ms).
    pub check_ms: u64,
    /// What the check adds to a round: its "before" capture, the action, and
    /// any look past the 400 ms the loop waits after an action anyway.
    pub added_ms: u64,
}

/// Read the verdict off the tool result `Verifier::around` returned.
pub fn verdict_of(result: &str) -> &'static str {
    if result.contains("changed since the screenshot") {
        "stale"
    } else if result.contains("changed elsewhere") {
        "elsewhere" // its text also says "nothing changed where you acted"
    } else if result.contains("changed where you acted") {
        "near"
    } else if result.contains("no visible change") {
        "none"
    } else {
        "unknown"
    }
}

/// Rates per sample kind. Pure, so the arithmetic is tested.
pub fn summarize(samples: &[Sample]) -> Value {
    let mut out = serde_json::Map::new();
    for kind in ["click", "key"] {
        let of: Vec<&Sample> = samples.iter().filter(|s| s.kind == kind).collect();
        let quiet: Vec<&&Sample> = of.iter().filter(|s| !s.real_change && !s.prior_change).collect();
        let real: Vec<&&Sample> = of.iter().filter(|s| s.real_change).collect();
        let false_change = quiet.iter().filter(|s| s.verdict == "near" || s.verdict == "elsewhere").count();
        let false_stale = quiet.iter().filter(|s| s.verdict == "stale").count();
        let detected = real.iter().filter(|s| s.verdict != "none").count();
        let mut ms: Vec<u64> = of.iter().map(|s| s.check_ms).collect();
        ms.sort_unstable();
        let mut added: Vec<u64> = of.iter().map(|s| s.added_ms).collect();
        added.sort_unstable();
        let rate = |n: usize, d: usize| if d == 0 { Value::Null } else { json!((n as f64 / d as f64 * 1000.0).round() / 1000.0) };
        out.insert(
            kind.to_string(),
            json!({
                "samples": of.len(),
                "left_out_prior_change": of.iter().filter(|s| s.prior_change && !s.real_change).count(),
                "quiet_samples": quiet.len(),
                "false_change": false_change,
                "false_change_rate": rate(false_change, quiet.len()),
                "false_stale": false_stale,
                "real_change_samples": real.len(),
                "detected": detected,
                "detection_rate": rate(detected, real.len()),
                "check_ms_p50": ms.get(ms.len() / 2),
                "check_ms_max": ms.last(),
                "added_ms_p50": added.get(added.len() / 2),
                "added_ms_max": added.last(),
            }),
        );
    }
    Value::Object(out)
}

/// The desktop probe, with the "foreground window" pinned to the fixture so
/// key samples judge the fixture window (the real foreground is untouched).
/// With `keep`, everything outside the fixture window is blanked: the
/// measure is then of the fixture's own noise, not of whatever else the
/// user's monitor is doing (scope "window", the default).
struct FixtureProbe {
    window: Area,
    keep: Option<lh_perceive::change::Rect>,
}

/// Blank every pixel outside `keep`.
pub fn keep_only(g: &mut lh_perceive::change::Gray, keep: lh_perceive::change::Rect) {
    let w = g.w as i32;
    for (i, p) in g.px.iter_mut().enumerate() {
        let (x, y) = (i as i32 % w, i as i32 / w);
        if !keep.contains(x, y) {
            *p = 0;
        }
    }
}

impl Probe for FixtureProbe {
    fn gray(&self, m: &lh_perceive::monitors::Monitor, w: u32, h: u32) -> Result<lh_perceive::change::Gray, String> {
        let mut g = lh_perceive::capture::gray_of(m, w, h)?;
        if let Some(keep) = self.keep {
            keep_only(&mut g, keep);
        }
        Ok(g)
    }
    fn caret(&self) -> Option<Area> {
        None
    }
    fn foreground(&self) -> Option<Area> {
        Some(self.window)
    }
}

/// RUNTIME ONLY: opens the fixture window and captures the screen.
pub fn run_change_probe(root: &Path, seconds: u64, clock: bool, whole_monitor: bool, log: &Arc<Log>) -> Result<PathBuf, String> {
    let started = Instant::now();
    let layout = lh_perceive::capture::enumerate()?;
    // The rightmost monitor's bottom-right corner, above the taskbar.
    let m = *layout.monitors().iter().max_by_key(|m| m.left + m.width as i32).ok_or("no monitor")?;
    let (x, y) = (m.left + m.width as i32 - 480, m.top + m.height as i32 - 300);
    let fixture = root.join("harness").join("fixtures").join("change-window.ps1");
    let events = std::env::temp_dir().join(format!("lh-change-probe-{}.log", std::process::id()));
    let fixture_err = events.with_extension("err");
    let _ = std::fs::remove_file(&events);
    let mut child = std::process::Command::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
        .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&fixture)
        .args(["-Log"])
        .arg(&events)
        .args(["-X", &x.to_string(), "-Y", &y.to_string(), "-Seconds", &(seconds + 15).to_string()])
        .args(["-Clock", if clock { "1" } else { "0" }])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(&fixture_err).map_err(|e| format!("fixture stderr: {e}"))?)
        // No console window for PowerShell: only the fixture's own window.
        .creation_flags(0x0800_0000)
        .spawn()
        .map_err(|e| format!("fixture: {e}"))?;
    let result = (|| -> Result<PathBuf, String> {
        let hwnd = wait_for_window("LiteHands change fixture", Duration::from_secs(20)).map_err(|e| {
            let err = std::fs::read_to_string(&fixture_err).unwrap_or_default();
            format!("{e}; fixture said: {}", err.trim())
        })?;
        let r = lh_perceive::focus::window_rect(hwnd).ok_or("fixture window has no rectangle")?;
        let window = Area { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
        let monitor = *layout.monitors().iter().find(|mm| mm.contains(r.center().0, r.center().1)).ok_or("fixture is off every monitor")?;
        let _ = log.emit(Stage::Perceive, "probe_start", json!({ "probe": "change", "seconds": seconds, "clock": clock, "window": [r.left, r.top, r.right, r.bottom], "monitor": monitor.id }));
        std::thread::sleep(Duration::from_millis(1500)); // first paint
        let (w, h) = {
            let rgba = lh_perceive::capture::capture_monitor(&monitor)?;
            let (w, h, _) = lh_perceive::idle::downscale_jpeg(&monitor, &rgba)?;
            (w, h)
        };
        let to_gray = |sx: i32, sy: i32| {
            (
                ((sx - monitor.left) as i64 * w as i64 / monitor.width as i64) as i32,
                ((sy - monitor.top) as i64 * h as i64 / monitor.height as i64) as i32,
            )
        };
        let (x0, y0) = to_gray(r.left, r.top);
        let (x1, y1) = to_gray(r.right, r.bottom);
        let keep = (!whole_monitor).then_some(lh_perceive::change::Rect { x0, y0, x1, y1 });
        let probe: Arc<dyn Probe> = Arc::new(FixtureProbe { window, keep });
        let safety = Safety::new(log.clone(), Some("probe-change".into()));
        let mut samples = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut n = 0usize;
        while Instant::now() < deadline {
            // What the model would see (on the same grid the checks use).
            let gray = probe.gray(&monitor, w, h)?;
            let t_seen = lh_log::unix_now_millis();
            let shot = Shot { monitor, w, h, jpeg: Vec::new(), gray: Some(Arc::new(gray)) };
            // A model turn, measured 2026-12-16: median 1105 ms.
            std::thread::sleep(Duration::from_millis(1000));
            // Alternate, flipping the pattern every 5 samples so neither kind
            // locks onto the fixture's 5 s word rhythm.
            let kind = if (n % 2 == 0) != ((n / 5) % 2 == 1) { "click" } else { "key" };
            let (gx, gy) = to_gray(r.center().0, r.center().1);
            let call = match kind {
                "click" => ToolCall { id: format!("p{n}"), name: "click".into(), arguments: json!({ "monitor": monitor.id, "x": gx, "y": gy }).to_string() },
                _ => ToolCall { id: format!("p{n}"), name: "key".into(), arguments: json!({ "keys": "shift" }).to_string() },
            };
            let mut v = Verifier::new(probe.clone(), log.clone(), safety.clone(), "probe-change", std::slice::from_ref(&shot));
            let t_pre = lh_log::unix_now_millis();
            let t0 = Instant::now();
            let out = v.around(&call, || "ok".to_string()); // sends nothing
            let check_ms = t0.elapsed().as_millis() as u64;
            let t_end = lh_log::unix_now_millis();
            let changes = read_changes(&events);
            let prior_change = changes.iter().any(|&t| t > t_seen - 40 && t <= t_pre);
            let real_change = changes.iter().any(|&t| t > t_pre && t <= t_end);
            let added_ms = v.last_cost().map(|c| c.1).unwrap_or(check_ms);
            samples.push(Sample { kind, verdict: verdict_of(&out).to_string(), real_change, prior_change, check_ms, added_ms });
            n += 1;
        }
        let summary = summarize(&samples);
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let receipt = json!({
            "probe": "change",
            "ts": lh_log::ts_now(),
            "app": exe,
            "app_build": if exe.to_lowercase().contains("\\release\\") { "release" } else if exe.to_lowercase().contains("\\debug\\") { "debug" } else { "unknown" },
            "seconds": seconds,
            "clock": clock,
            "scope": if whole_monitor { "monitor" } else { "window" },
            "fixture": fixture.display().to_string(),
            "window": [r.left, r.top, r.right, r.bottom],
            "monitor": { "id": monitor.id, "width": monitor.width, "height": monitor.height },
            "thresholds": {
                "pixel_delta": lh_perceive::change::PIXEL_DELTA, "near_px": lh_perceive::change::NEAR_PX,
                "elsewhere_px": lh_perceive::change::ELSEWHERE_PX, "blob_px": lh_perceive::change::BLOB_PX,
                "thin_px": lh_perceive::change::THIN_PX, "any_px": lh_perceive::change::ANY_PX,
            },
            "summary": summary,
            "samples": samples.iter().map(|s| json!({ "kind": s.kind, "verdict": s.verdict, "real_change": s.real_change, "prior_change": s.prior_change, "check_ms": s.check_ms, "added_ms": s.added_ms })).collect::<Vec<_>>(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
        });
        let dir = root.join("harness").join("receipts");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}-probe-change{}{}.json", lh_log::ts_now().replace(':', "-"), if clock { "" } else { "-noclock" }, if whole_monitor { "-monitor" } else { "" }));
        std::fs::write(&path, serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let _ = log.emit(Stage::Perceive, "probe_end", json!({ "probe": "change", "receipt": path.display().to_string(), "summary": receipt["summary"] }));
        Ok(path)
    })();
    // The window is ours: close it whatever happened.
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&events);
    let _ = std::fs::remove_file(&fixture_err);
    result
}

fn wait_for_window(title: &str, within: Duration) -> Result<isize, String> {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if let Some(w) = lh_act::guard::window_facts().into_iter().find(|w| w.title == title) {
            return Ok(w.hwnd);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("no window titled {title:?} appeared"))
}

fn read_changes(path: &Path) -> Vec<i64> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("change ").and_then(|t| t.trim().parse().ok()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(kind: &'static str, verdict: &str, real: bool, ms: u64) -> Sample {
        Sample { kind, verdict: verdict.into(), real_change: real, prior_change: false, check_ms: ms, added_ms: ms / 10 }
    }

    #[test]
    fn verdicts_are_read_off_the_tool_result() {
        assert_eq!(verdict_of("ok\n[screen check] the screen changed where you acted."), "near");
        assert_eq!(verdict_of("ok\n[screen check] nothing changed where you acted, but the screen changed elsewhere; look"), "elsewhere");
        assert_eq!(verdict_of("ok\n[screen check] no visible change after this action."), "none");
        assert_eq!(verdict_of("error: not done: the screen around (1, 2) on monitor 0 changed since the screenshot you saw."), "stale");
    }

    #[test]
    fn rates_count_quiet_and_real_samples_apart() {
        let samples = vec![
            s("key", "none", false, 400),
            s("key", "near", false, 150),
            s("key", "near", true, 140),
            s("key", "none", true, 420),
            s("click", "stale", false, 30),
            s("click", "none", false, 410),
            Sample { prior_change: true, ..s("click", "near", false, 160) },
        ];
        let v = summarize(&samples);
        assert_eq!(v["key"]["false_change"], 1);
        assert_eq!(v["key"]["false_change_rate"], 0.5);
        assert_eq!(v["key"]["detection_rate"], 0.5);
        assert_eq!(v["key"]["check_ms_p50"], 400);
        assert_eq!(v["key"]["added_ms_p50"], 40);
        assert_eq!(v["click"]["false_stale"], 1);
        assert_eq!(v["click"]["false_change"], 0, "the prior-change sample is left out");
        assert_eq!(v["click"]["left_out_prior_change"], 1);
        assert_eq!(v["click"]["detection_rate"], Value::Null, "no real change sampled");
    }
}
