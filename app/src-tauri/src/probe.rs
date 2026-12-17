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

// ---------------------------------------------------------------------------
// --probe controls (idea #1)
// ---------------------------------------------------------------------------

/// What the controls fixture must read as: (check, passed, detail).
pub fn check_fixture(c: &lh_perceive::targets::Controls) -> Vec<(String, bool, String)> {
    let find = |role: &str, name: &str| c.items.iter().find(|i| i.role == role && i.name == name);
    let mut out = Vec::new();
    let mut push = |what: &str, ok: bool, detail: String| out.push((what.to_string(), ok, detail));
    push("button Save draft listed", find("button", "Save draft").is_some(), String::new());
    push("disabled Cancel not listed", find("button", "Cancel").is_none(), String::new());
    let remember = find("checkbox", "Remember me");
    push("Remember me is checked", remember.is_some_and(|r| r.checked == Some(true)), format!("{:?}", remember.map(|r| r.checked)));
    let title = find("textbox", "Title");
    push("Title holds hello world", title.is_some_and(|t| t.value.as_deref() == Some("hello world")), format!("{:?}", title.map(|t| t.value.clone())));
    let leaked = c.items.iter().any(|i| i.value.as_deref().is_some_and(|v| v.contains("secret123")) || i.name.contains("secret123"));
    push("the PIN's value is never read", !leaked, String::new());
    out
}

fn spawn_fixture(script: &Path, args: &[String], err: &Path) -> Result<std::process::Child, String> {
    std::process::Command::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
        .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(err).map_err(|e| format!("fixture stderr: {e}"))?)
        .creation_flags(0x0800_0000)
        .spawn()
        .map_err(|e| format!("fixture: {e}"))
}

fn p50(mut v: Vec<u64>) -> Option<u64> {
    v.sort_unstable();
    v.get(v.len() / 2).copied()
}

/// RUNTIME ONLY: read the controls of the fixture window and of an Explorer
/// window this probe opens on harness\ (then closes), timing each read.
/// Sends no input and takes no focus: windows are read by handle.
pub fn run_controls_probe(root: &Path, log: &Arc<Log>) -> Result<PathBuf, String> {
    use lh_perceive::uia::window_controls;
    let budget = (crate::runtime::CONTROLS_MAX_NODES, crate::runtime::CONTROLS_BUDGET);
    let layout = lh_perceive::capture::enumerate()?;
    let m = *layout.monitors().iter().max_by_key(|m| m.left + m.width as i32).ok_or("no monitor")?;
    let (x, y) = (m.left + m.width as i32 - 480, m.top + m.height as i32 - 340);
    let err = std::env::temp_dir().join(format!("lh-controls-probe-{}.err", std::process::id()));
    let fixture = root.join("harness").join("fixtures").join("controls-window.ps1");
    let mut child = spawn_fixture(&fixture, &["-X".into(), x.to_string(), "-Y".into(), y.to_string(), "-Seconds".into(), "60".into()], &err)?;
    let before: std::collections::HashSet<isize> = lh_act::guard::window_facts().iter().map(|w| w.hwnd).collect();
    let mut explorer: Option<isize> = None;
    let result = (|| -> Result<PathBuf, String> {
        let hwnd = wait_for_window("LiteHands controls fixture", Duration::from_secs(20))
            .map_err(|e| format!("{e}; fixture said: {}", std::fs::read_to_string(&err).unwrap_or_default().trim()))?;
        std::thread::sleep(Duration::from_millis(800));
        let mut fixture_ms = Vec::new();
        let mut read = None;
        for _ in 0..10 {
            let c = window_controls(hwnd, budget.0, budget.1)?;
            fixture_ms.push(c.ms);
            read = Some(c);
        }
        let read = read.ok_or("no read")?;
        let checks = check_fixture(&read);
        let shot = {
            let r = lh_perceive::focus::window_rect(hwnd).ok_or("no rect")?;
            let mon = *layout.monitors().iter().find(|mm| mm.contains(r.center().0, r.center().1)).ok_or("off screen")?;
            let rgba = lh_perceive::capture::capture_monitor(&mon)?;
            let (w, h, _) = lh_perceive::idle::downscale_jpeg(&mon, &rgba)?;
            Shot { monitor: mon, w, h, jpeg: Vec::new(), gray: None }
        };
        let (model_text, _) = lh_agent::controls::describe(&read, std::slice::from_ref(&shot));
        let _ = log.emit(Stage::Perceive, "probe_controls_fixture", json!({ "items": read.items.len(), "ms": fixture_ms, "checks": checks.iter().filter(|c| c.1).count() }));

        // A real app: an Explorer window on harness\, opened and closed here.
        let folder = root.join("harness");
        std::process::Command::new(r"C:\Windows\explorer.exe").arg(format!("/n,{}", folder.display())).spawn().map_err(|e| format!("explorer: {e}"))?;
        let until = Instant::now() + Duration::from_secs(20);
        while explorer.is_none() && Instant::now() < until {
            explorer = lh_act::guard::window_facts()
                .into_iter()
                .find(|w| !before.contains(&w.hwnd) && w.class == "CabinetWClass" && w.process == "explorer.exe")
                .map(|w| w.hwnd);
            std::thread::sleep(Duration::from_millis(150));
        }
        let ex = explorer.ok_or("the Explorer window did not open")?;
        std::thread::sleep(Duration::from_millis(1500));
        let mut explorer_ms = Vec::new();
        let mut ex_read = None;
        for _ in 0..5 {
            let c = window_controls(ex, budget.0, budget.1)?;
            explorer_ms.push(c.ms);
            ex_read = Some(c);
        }
        let ex_read = ex_read.ok_or("no read")?;
        let roles = |c: &lh_perceive::targets::Controls| {
            let mut m = std::collections::BTreeMap::<&str, usize>::new();
            for i in &c.items {
                *m.entry(i.role).or_default() += 1;
            }
            m
        };
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let receipt = json!({
            "probe": "controls",
            "ts": lh_log::ts_now(),
            "app": exe,
            "app_build": if exe.to_lowercase().contains("\\release\\") { "release" } else { "other" },
            "budget": { "max_nodes": budget.0, "ms": budget.1.as_millis() as u64 },
            "fixture": {
                "items": read.items.len(), "visited": read.visited, "note": read.note,
                "read_ms": fixture_ms, "read_ms_p50": p50(fixture_ms.clone()),
                "checks": checks.iter().map(|(w, ok, d)| json!({ "check": w, "ok": ok, "detail": d })).collect::<Vec<_>>(),
                "all_ok": checks.iter().all(|c| c.1),
                "model_text": model_text,
            },
            "explorer": {
                "folder": folder.display().to_string(),
                "items": ex_read.items.len(), "visited": ex_read.visited, "note": ex_read.note,
                "roles": roles(&ex_read),
                "read_ms": explorer_ms, "read_ms_p50": p50(explorer_ms.clone()),
                "names_sample": ex_read.items.iter().take(12).map(|i| format!("{} {:?}", i.role, i.name)).collect::<Vec<_>>(),
            },
        });
        let dir = root.join("harness").join("receipts");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}-probe-controls.json", lh_log::ts_now().replace(':', "-")));
        std::fs::write(&path, serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let _ = log.emit(Stage::Perceive, "probe_end", json!({ "probe": "controls", "receipt": path.display().to_string() }));
        Ok(path)
    })();
    if let Some(ex) = explorer {
        lh_act::guard::close_window(ex);
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&err);
    result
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

    #[test]
    fn the_controls_fixture_checks_catch_each_mistake() {
        use lh_perceive::targets::{Control, Controls};
        let c = |role: &'static str, name: &str| Control { role, name: name.into(), value: None, checked: None, focused: false, left: 0, top: 0, right: 9, bottom: 9 };
        let good = Controls {
            items: vec![
                Control { value: Some("hello world".into()), ..c("textbox", "Title") },
                c("textbox", "PIN"),
                Control { checked: Some(true), ..c("checkbox", "Remember me") },
                c("button", "Save draft"),
            ],
            ..Default::default()
        };
        assert!(check_fixture(&good).iter().all(|r| r.1), "{:?}", check_fixture(&good));
        let mut bad = good.clone();
        bad.items[1].value = Some("secret123".into());
        bad.items.push(c("button", "Cancel"));
        let failed: Vec<String> = check_fixture(&bad).into_iter().filter(|r| !r.1).map(|r| r.0).collect();
        assert_eq!(failed, vec!["disabled Cancel not listed", "the PIN's value is never read"]);
    }
}
