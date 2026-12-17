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
    /// `--stream`: pictures and change reports from the active stream (as
    /// a running task gets them) instead of a BitBlt per look.
    stream: Option<Arc<lh_perceive::stream::Recorder>>,
}

fn overlaps(a: lh_perceive::change::Rect, b: lh_perceive::change::Rect) -> bool {
    a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1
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
        let streamed = self.stream.as_ref().and_then(|r| r.latest(m.id)).filter(|s| (s.w, s.h) == (w, h));
        let mut g = match streamed {
            Some(s) => (*s.gray).clone(),
            None if self.stream.is_some() => return Err(format!("monitor {} does not stream on a {w}x{h} grid", m.id)),
            None => lh_perceive::capture::gray_of(m, w, h)?,
        };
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
    fn changes_since(&self, m: &lh_perceive::monitors::Monitor, _w: u32, _h: u32, t: Instant) -> Option<Vec<lh_perceive::change::Rect>> {
        let rects = self.stream.as_ref()?.changes_since(m.id, t)?;
        Some(match self.keep {
            // Changes outside the fixture are blanked out of the pictures,
            // so they are not changes here either.
            Some(keep) => rects.into_iter().filter(|r| overlaps(*r, keep)).collect(),
            None => rects,
        })
    }
}

/// RUNTIME ONLY: opens the fixture window and captures the screen.
pub fn run_change_probe(root: &Path, seconds: u64, clock: bool, whole_monitor: bool, stream: bool, log: &Arc<Log>) -> Result<PathBuf, String> {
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
        let recorder = if stream {
            let rec = Arc::new(lh_perceive::stream::Recorder::start(&[monitor], lh_perceive::video::SegmentSpec::default_spec().fps));
            for (id, r) in rec.ready(Duration::from_secs(3)) {
                r.map_err(|e| format!("monitor {id} does not stream: {e}"))?;
            }
            Some(rec)
        } else {
            None
        };
        let probe: Arc<dyn Probe> = Arc::new(FixtureProbe { window, keep, stream: recorder.clone() });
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
            "source": if stream { "stream (DXGI duplication, dirty rects)" } else { "bitblt" },
            "stream_stats": recorder.as_ref().map(|r| stats_json(&r.stats())),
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
        let path = dir.join(format!(
            "{}-probe-change{}{}{}.json",
            lh_log::ts_now().replace(':', "-"),
            if clock { "" } else { "-noclock" },
            if whole_monitor { "-monitor" } else { "" },
            if stream { "-stream" } else { "" }
        ));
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

fn stats_json(stats: &[lh_perceive::stream::Stats]) -> Value {
    stats
        .iter()
        .map(|s| {
            let mut w = s.work_us.clone();
            w.sort_unstable();
            json!({
                "monitor": s.monitor, "updates": s.updates, "rects": s.rects, "reopened": s.reopened,
                "work_us_p50": w.get(w.len() / 2), "work_us_p95": w.get(w.len() * 95 / 100), "work_us_max": w.last(),
                "error": s.error,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// --probe stream (the active stream: DXGI duplication + clips)
// ---------------------------------------------------------------------------

fn monitors_grid(m: &lh_perceive::monitors::Monitor) -> (u32, u32) {
    lh_perceive::idle::model_size(m.width, m.height)
}

/// Decode an MP4 back with the same ffmpeg; the number of frames it holds.
fn decoded_frames(ffmpeg: &Path, clip: &Path) -> Result<usize, String> {
    let out = std::process::Command::new(ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(clip)
        .args(["-f", "framemd5", "-"])
        .stdin(std::process::Stdio::null())
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("decode: {e}"))?;
    if !out.status.success() {
        return Err(format!("decode failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()).count())
}

/// RUNTIME ONLY: stream every monitor for `seconds` with the change fixture
/// running (its clock and words are the motion), then measure what the
/// stream costs, check its pictures against a BitBlt, and encode and decode
/// one clip per monitor. Every clip is deleted. Sends no input.
pub fn run_stream_probe(root: &Path, seconds: u64, log: &Arc<Log>) -> Result<PathBuf, String> {
    use lh_perceive::stream::Recorder;
    use lh_perceive::video::{FfmpegEncoder, SegmentSpec, TURN_MAX_FRAMES};
    let started = Instant::now();
    let layout = lh_perceive::capture::enumerate()?;
    let monitors: Vec<_> = layout.monitors().to_vec();
    let fm = *monitors.iter().max_by_key(|m| m.left + m.width as i32).ok_or("no monitor")?;
    let (x, y) = (fm.left + fm.width as i32 - 480, fm.top + fm.height as i32 - 300);
    let fixture = root.join("harness").join("fixtures").join("change-window.ps1");
    let tmp = std::env::temp_dir().join(format!("lh-stream-probe-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let events = tmp.join("fixture.log");
    let fixture_err = tmp.join("fixture.err");
    let args: Vec<String> = vec![
        "-Log".into(), events.display().to_string(),
        "-X".into(), x.to_string(), "-Y".into(), y.to_string(),
        "-Seconds".into(), (seconds + 20).to_string(), "-Clock".into(), "1".into(),
    ];
    let mut child = spawn_fixture(&fixture, &args, &fixture_err)?;
    let result = (|| -> Result<PathBuf, String> {
        wait_for_window("LiteHands change fixture", Duration::from_secs(20)).map_err(|e| {
            format!("{e}; fixture said: {}", std::fs::read_to_string(&fixture_err).unwrap_or_default().trim())
        })?;
        std::thread::sleep(Duration::from_millis(1500)); // first paint
        let fps = SegmentSpec::default_spec().fps;
        let t0 = Instant::now();
        let rec = Recorder::start(&monitors, fps);
        let ready = rec.ready(Duration::from_secs(3));
        let ready_ms = t0.elapsed().as_millis() as u64;
        let _ = log.emit(Stage::Perceive, "probe_start", json!({ "probe": "stream", "seconds": seconds, "monitors": monitors.len(), "ready_ms": ready_ms }));
        let window_start = Instant::now();
        std::thread::sleep(Duration::from_secs(seconds));
        // The stream's picture against a BitBlt of the same moment.
        // Three tries each: motion differs between tries, a colour pipeline
        // difference (HDR, a colour profile) does not.
        let mut same = Vec::new();
        for m in &monitors {
            for attempt in 0..3 {
                let Some(_) = rec.latest(m.id) else { break };
                let t = Instant::now();
                let blt = lh_perceive::capture::gray_of(m, monitors_grid(m).0, monitors_grid(m).1)?;
                let blt_ms = t.elapsed().as_millis() as u64;
                let s = rec.latest(m.id).unwrap(); // the latest, as close to the BitBlt as can be
                let quiet = rec.changes_since(m.id, t).is_some_and(|r| r.is_empty());
                let c = lh_perceive::change::compare(&s.gray, &blt, None, None);
                let n = s.gray.px.len().max(1) as f64;
                let mean = |g: &lh_perceive::change::Gray| g.px.iter().map(|&p| p as f64).sum::<f64>() / n;
                let mad = s.gray.px.iter().zip(&blt.px).map(|(&a, &b)| (a as f64 - b as f64).abs()).sum::<f64>() / n;
                same.push(json!({
                    "monitor": m.id, "try": attempt, "grid": [s.w, s.h], "differing_px": c.raw_px,
                    "real_px": c.near_px + c.elsewhere_px, "bitblt_gray_ms": blt_ms,
                    "quiet_during_bitblt": quiet,
                    "mean_stream": (mean(&s.gray) * 10.0).round() / 10.0, "mean_bitblt": (mean(&blt) * 10.0).round() / 10.0,
                    "mean_abs_diff": (mad * 100.0).round() / 100.0,
                }));
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        // One clip per monitor, of the whole run (capped at the window).
        let ffmpeg = lh_perceive::ffmpeg::find_encoder()?;
        let encoder = FfmpegEncoder { binary: ffmpeg.clone() };
        let mut clips = Vec::new();
        for m in &monitors {
            let out = tmp.join(format!("m{}.mp4", m.id));
            let row = match rec.clip(m.id, window_start, TURN_MAX_FRAMES as usize, &encoder, &out) {
                Ok(c) => {
                    let decoded = decoded_frames(&ffmpeg, &c.path);
                    json!({ "monitor": m.id, "frames": c.frames, "distinct": c.distinct, "seconds": c.seconds,
                            "bytes": c.bytes, "encode_ms": c.encode_ms, "fps": c.fps,
                            "decoded_frames": decoded.as_ref().ok(), "decode_error": decoded.err() })
                }
                Err(e) => json!({ "monitor": m.id, "error": e }),
            };
            let _ = std::fs::remove_file(&out);
            clips.push(row);
        }
        let stats = stats_json(&rec.stats());
        drop(rec);
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let receipt = json!({
            "probe": "stream",
            "ts": lh_log::ts_now(),
            "app": exe,
            "app_build": if exe.to_lowercase().contains("\\release\\") { "release" } else if exe.to_lowercase().contains("\\debug\\") { "debug" } else { "unknown" },
            "seconds": seconds,
            "fps": fps,
            "ffmpeg": ffmpeg.display().to_string(),
            "encoder": lh_perceive::video::H264_ENCODER,
            "bitrate": lh_perceive::video::H264_BITRATE,
            "fixture_monitor": fm.id,
            "monitors": monitors.iter().map(|m| json!({ "id": m.id, "left": m.left, "top": m.top, "width": m.width, "height": m.height })).collect::<Vec<_>>(),
            "ready_ms": ready_ms,
            "ready": ready.iter().map(|(id, r)| json!({ "monitor": id, "ok": r.is_ok(), "error": r.as_ref().err() })).collect::<Vec<_>>(),
            "stats": stats,
            "stream_vs_bitblt": same,
            "clips": clips,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        });
        let dir = root.join("harness").join("receipts");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}-probe-stream.json", lh_log::ts_now().replace(':', "-")));
        std::fs::write(&path, serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let _ = log.emit(Stage::Perceive, "probe_end", json!({ "probe": "stream", "receipt": path.display().to_string() }));
        Ok(path)
    })();
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

// ---------------------------------------------------------------------------
// --probe video (a real clip to the running model server)
// ---------------------------------------------------------------------------

/// RUNTIME ONLY: stream the rightmost monitor for `seconds` with the change
/// fixture in its corner (a clock ticking, words added every 5 s), encode
/// that clip as a task's turn would, and ask the running Basalt (as a
/// client: it is never started, stopped or loaded here) what happens in it.
/// The clip goes as a `video_url` part alone, no picture, so the answer can
/// only come from the video. Every clip is deleted. Sends no input.
pub fn run_video_probe(root: &Path, seconds: u64, base_url: &str, log: &Arc<Log>) -> Result<PathBuf, String> {
    use lh_agent::agent::{ModelChoice, ask_once};
    use lh_agent::backend::{BackendSettings, build_backend};
    use lh_perceive::stream::Recorder;
    use lh_perceive::video::{FfmpegEncoder, SegmentSpec, TURN_MAX_FRAMES};
    let started = Instant::now();
    let layout = lh_perceive::capture::enumerate()?;
    let fm = *layout.monitors().iter().max_by_key(|m| m.left + m.width as i32).ok_or("no monitor")?;
    let (x, y) = (fm.left + fm.width as i32 - 480, fm.top + fm.height as i32 - 300);
    let fixture = root.join("harness").join("fixtures").join("change-window.ps1");
    let tmp = std::env::temp_dir().join(format!("lh-video-probe-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let events = tmp.join("fixture.log");
    let fixture_err = tmp.join("fixture.err");
    let args: Vec<String> = vec![
        "-Log".into(), events.display().to_string(),
        "-X".into(), x.to_string(), "-Y".into(), y.to_string(),
        "-Seconds".into(), (seconds + 20).to_string(), "-Clock".into(), "1".into(),
    ];
    let mut child = spawn_fixture(&fixture, &args, &fixture_err)?;
    let result = (|| -> Result<PathBuf, String> {
        wait_for_window("LiteHands change fixture", Duration::from_secs(20)).map_err(|e| {
            format!("{e}; fixture said: {}", std::fs::read_to_string(&fixture_err).unwrap_or_default().trim())
        })?;
        std::thread::sleep(Duration::from_millis(1500)); // first paint
        let fps = SegmentSpec::default_spec().fps;
        let rec = Recorder::start(&[fm], fps);
        for (id, r) in rec.ready(Duration::from_secs(3)) {
            r.map_err(|e| format!("monitor {id} does not stream: {e}"))?;
        }
        let t_start = Instant::now();
        let ms_start = lh_log::unix_now_millis();
        std::thread::sleep(Duration::from_secs(seconds));
        let ms_end = lh_log::unix_now_millis();
        let ffmpeg = lh_perceive::ffmpeg::find_encoder()?;
        let out = tmp.join(format!("m{}.mp4", fm.id));
        let clip = rec.clip(fm.id, t_start, TURN_MAX_FRAMES as usize, &FfmpegEncoder { binary: ffmpeg.clone() }, &out)?;
        drop(rec);
        let words_added = read_changes(&events).iter().filter(|&&t| t > ms_start && t <= ms_end).count();
        let question = "This video shows one computer monitor. Near its bottom-right corner there is a small dark \
                        window. What text is in that window, and what changes in it from the start of the video \
                        to the end? Answer in at most four sentences.";
        let mut parts = vec![litetui_backends::request::ContentPart::Text { text: question.to_string() }];
        parts.extend(lh_agent::motion::clip_parts(&clip, clip.frames as u32)?);
        let backend = build_backend(&BackendSettings { base_url: Some(base_url.to_string()), ..BackendSettings::default() })?;
        let _ = log.emit(Stage::Model, "probe_start", json!({ "probe": "video", "clip_frames": clip.frames, "clip_bytes": clip.bytes }));
        let asked = ask_once(&backend, &ModelChoice::Served { base_url: base_url.to_string() }, parts, Some("none"), Some(400));
        let _ = std::fs::remove_file(&out);
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let receipt = json!({
            "probe": "video",
            "ts": lh_log::ts_now(),
            "app": exe,
            "app_build": if exe.to_lowercase().contains("\\release\\") { "release" } else if exe.to_lowercase().contains("\\debug\\") { "debug" } else { "unknown" },
            "server": base_url,
            "monitor": { "id": fm.id, "width": fm.width, "height": fm.height },
            "fixture_window_at": [x, y],
            "clip": { "seconds": clip.seconds, "frames": clip.frames, "distinct": clip.distinct, "fps": clip.fps,
                      "bytes": clip.bytes, "encode_ms": clip.encode_ms, "encoder": lh_perceive::video::H264_ENCODER },
            "ground_truth": { "clock_ticks_per_second": 1, "words_added_during_clip": words_added },
            "question": question,
            "reasoning_effort": "none",
            "model": asked.as_ref().ok().map(|a| a.model.clone()),
            "answer": asked.as_ref().ok().map(|a| a.text.clone()),
            "error": asked.as_ref().err(),
            "answer_ms": asked.as_ref().ok().map(|a| a.ms),
            "first_token_ms": asked.as_ref().ok().and_then(|a| a.first_token_ms),
            "prompt_tokens": asked.as_ref().ok().and_then(|a| a.prompt_tokens),
            "completion_tokens": asked.as_ref().ok().and_then(|a| a.completion_tokens),
            "elapsed_ms": started.elapsed().as_millis() as u64,
        });
        let dir = root.join("harness").join("receipts");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}-probe-video.json", lh_log::ts_now().replace(':', "-")));
        std::fs::write(&path, serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let _ = log.emit(Stage::Model, "probe_end", json!({ "probe": "video", "receipt": path.display().to_string() }));
        Ok(path)
    })();
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

// ---------------------------------------------------------------------------
// --probe ab: video vs screenshots, the same tasks, interleaved
// ---------------------------------------------------------------------------

/// One arm of the A/B: what a task's turns carry.
#[derive(Clone, Copy, Debug)]
pub struct Arm {
    pub name: &'static str,
    pub vision: lh_agent::motion::VisionSettings,
    /// False for `nostream`: the path before the stream (an idle
    /// screenshot as the first look, BitBlt after each round, no clips).
    pub stream: bool,
}

/// The arms Sentinel 9c2a1250 asked for: screenshots, and video at three
/// max_frames settings so video gets its best shot.
pub fn ab_arms(names: &str) -> Result<Vec<Arm>, String> {
    use lh_agent::motion::{Vision, VisionSettings};
    names
        .split(',')
        .map(|n| {
            let (name, mode, max_frames) = match n.trim() {
                "nostream" => ("nostream", Vision::Screenshots, lh_agent::agent::DEFAULT_CLIP_FRAMES),
                "shots" => ("shots", Vision::Screenshots, lh_agent::agent::DEFAULT_CLIP_FRAMES),
                "video8" => ("video8", Vision::Video, 8),
                "video16" => ("video16", Vision::Video, 16),
                "video30" => ("video30", Vision::Video, 30),
                // Sentinel becb7072: Auto against shots and video8.
                "auto" => ("auto", Vision::Auto, 8),
                other => return Err(format!("unknown arm {other:?} (nostream, shots, video8, video16, video30, auto)")),
            };
            Ok(Arm { name, vision: VisionSettings { mode, max_frames }, stream: name != "nostream" })
        })
        .collect()
}

/// The A/B tasks: no clicks, no keys, no window opened; the only tool they
/// need is a hidden `Start-Sleep`, during which the fixture changes.
pub const AB_TASKS: [(&str, &str); 2] = [
    (
        "words",
        "Use run_command to run exactly this PowerShell command: Start-Sleep -Seconds 6 . After it returns, \
         look at the small dark window titled 'LiteHands change fixture' near the bottom-right corner of the \
         rightmost monitor. Which words were added to its line of words while the command ran? Answer with \
         only those words, separated by spaces, and nothing else.",
    ),
    (
        "clock",
        "Use run_command to run exactly this PowerShell command: Start-Sleep -Seconds 3 . After it returns, \
         read the clock in the small dark window titled 'LiteHands change fixture' near the bottom-right corner \
         of the rightmost monitor. Answer with only the time it shows, as HH:mm:ss, and nothing else.",
    ),
];

/// The fixture's words in an answer, lowercased.
pub fn answer_words(answer: &str) -> std::collections::BTreeSet<String> {
    const POOL: [&str; 13] = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet", "kilo", "lima", "mike"];
    answer
        .split(|c: char| !c.is_ascii_alphabetic())
        .map(str::to_ascii_lowercase)
        .filter(|w| POOL.contains(&w.as_str()))
        .collect()
}

/// Seconds of the day in an answer's first HH:mm:ss.
pub fn answer_clock(answer: &str) -> Option<i64> {
    let b = answer.as_bytes();
    (0..b.len().saturating_sub(7)).find_map(|i| {
        let s = std::str::from_utf8(&b[i..i + 8]).ok()?;
        let p: Vec<&str> = s.split(':').collect();
        if p.len() != 3 || p.iter().any(|x| x.len() != 2 || !x.bytes().all(|c| c.is_ascii_digit())) {
            return None;
        }
        let (h, m, s): (i64, i64, i64) = (p[0].parse().ok()?, p[1].parse().ok()?, p[2].parse().ok()?);
        (h < 24 && m < 60 && s < 60).then_some(h * 3600 + m * 60 + s)
    })
}

/// p50 and p90 of a list (nearest rank).
pub fn p50_p90(v: &[u64]) -> (Option<u64>, Option<u64>) {
    let mut v = v.to_vec();
    v.sort_unstable();
    let at = |q: f64| (!v.is_empty()).then(|| v[(((v.len() as f64) * q).ceil() as usize).saturating_sub(1).min(v.len() - 1)]);
    (at(0.5), at(0.9))
}

/// This machine's offset from UTC, in seconds, for the fixture's clock.
fn local_offset_s() -> i64 {
    std::process::Command::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
        .args(["-NoProfile", "-Command", "[int][DateTimeOffset]::Now.Offset.TotalSeconds"])
        .creation_flags(0x0800_0000)
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(0)
}

/// One task run's numbers, read back from its log lines.
fn ab_metrics(lines: &[Value]) -> Value {
    let of = |ev: &'static str| lines.iter().filter(move |l| l["event"] == ev).map(|l| &l["data"]);
    let end = of("task_end").next().cloned().unwrap_or(Value::Null);
    let turns: Vec<Value> = of("turn_end")
        .map(|d| json!({ "turn": d["turn"], "first_token_ms": d["first_token_ms"], "model_ms": d["model_ms"], "turn_ms": d["turn_ms"],
                         "prompt_tokens": d["prompt_tokens"], "completion_tokens": d["completion_tokens"], "tool_calls": d["tool_calls"] }))
        .collect();
    let media: Vec<Value> = of("turn_media").cloned().collect();
    // The task's start to its first tool call: the no-input stand-in for
    // speech end to first action.
    let at = |ev: &str| lines.iter().find(|l| l["event"] == ev).and_then(|l| l["ts"].as_str()).and_then(|t| lh_log::ts_to_millis(t).ok());
    let first_tool_ms = at("task_start").zip(at("tool_call")).map(|(s, t)| t - s);
    json!({ "task_end": end, "turns": turns, "media": media, "first_tool_ms": first_tool_ms,
            "answer": of("turn_end").last().map(|d| d["text"].clone()).unwrap_or(Value::Null) })
}

/// RUNTIME ONLY: Ryan 2026-12-17 via Sentinel 9c2a1250, "need to figure out
/// what's going to be faster, video or screenshots". The same tasks on the
/// same engine, each arm interleaved with the others run by run, `n` runs
/// per arm per task. Input goes to a recording backend and launches to a
/// recording launcher: no click, key or window reaches the desktop. The only
/// window is the change fixture.
pub fn run_ab_probe(root: &Path, n: usize, arms: &[Arm], base_url: &str, log: &Arc<Log>) -> Result<PathBuf, String> {
    use lh_act::actions::{ActionRunner, Mode};
    use lh_act::input::RecordingBackend;
    use lh_act::tools::{RecordingLauncher, Tools};
    use lh_agent::agent::{AgentLoop, ModelChoice, TaskInput};
    use lh_agent::backend::{BackendSettings, build_backend};
    let started = Instant::now();
    let layout = lh_perceive::capture::enumerate()?;
    let fm = *layout.monitors().iter().max_by_key(|m| m.left + m.width as i32).ok_or("no monitor")?;
    let (x, y) = (fm.left + fm.width as i32 - 480, fm.top + fm.height as i32 - 300);
    let fixture = root.join("harness").join("fixtures").join("change-window.ps1");
    let tmp = std::env::temp_dir().join(format!("lh-ab-probe-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let events = tmp.join("fixture.log");
    let fixture_err = tmp.join("fixture.err");
    let args: Vec<String> = vec![
        "-Log".into(), events.display().to_string(),
        "-X".into(), x.to_string(), "-Y".into(), y.to_string(),
        "-Seconds".into(), "7200".into(), "-Clock".into(), "1".into(),
    ];
    let mut child = spawn_fixture(&fixture, &args, &fixture_err)?;
    let result = (|| -> Result<PathBuf, String> {
        wait_for_window("LiteHands change fixture", Duration::from_secs(20)).map_err(|e| {
            format!("{e}; fixture said: {}", std::fs::read_to_string(&fixture_err).unwrap_or_default().trim())
        })?;
        std::thread::sleep(Duration::from_millis(1500));
        let offset = local_offset_s();
        let ab_log = Arc::new(Log::open_at("probe-ab", &tmp).map_err(|e| e.to_string())?);
        let safety = Safety::new(ab_log.clone(), Some("probe-ab".into()));
        let input = Arc::new(RecordingBackend::new());
        let runner = ActionRunner::new(input.clone(), safety.clone(), ab_log.clone(), None, Mode::Auto);
        let tools = Tools::new(ab_log.clone(), safety.clone(), None, Arc::new(RecordingLauncher::new()));
        let stream: crate::runtime::StreamSlot = Arc::new(std::sync::Mutex::new(None));
        let vision = Arc::new(std::sync::Mutex::new(arms[0].vision));
        let backend = build_backend(&BackendSettings { base_url: Some(base_url.to_string()), ..BackendSettings::default() })?;
        let served = ModelChoice::Served { base_url: base_url.to_string() };
        let agent = AgentLoop::new(backend.clone(), None, false, runner.clone(), tools.clone(), safety.clone(), ab_log.clone(), served.clone())?
            .with_screens(Arc::new(crate::runtime::capture_shots))
            .with_probe(Arc::new(crate::runtime::DesktopProbe { stream: stream.clone() }))
            .with_motion(Arc::new(crate::runtime::DesktopMotion { stream: stream.clone(), log: ab_log.clone() }))
            .with_vision(vision.clone());
        // The path before the stream: no motion, BitBlt screenshots.
        let plain = AgentLoop::new(backend, None, false, runner, tools, safety.clone(), ab_log.clone(), served)?
            .with_screens(Arc::new(crate::runtime::capture_shots))
            .with_probe(Arc::new(crate::runtime::DesktopProbe { stream: stream.clone() }));
        let _ = log.emit(Stage::Task, "probe_start", json!({ "probe": "ab", "n": n, "arms": arms.iter().map(|a| a.name).collect::<Vec<_>>() }));
        let mut runs = Vec::new();
        for i in 0..n {
            for (ti, (task, spoken)) in AB_TASKS.iter().enumerate() {
                // Rotate the arm order every run: ABCD, BCDA, ... so no arm
                // always follows another (the server's caches, the clock).
                for k in 0..arms.len() {
                    let arm = arms[(i + ti + k) % arms.len()];
                    *vision.lock().unwrap() = arm.vision;
                    let task_id = format!("ab-{task}-{}-{i}", arm.name);
                    // The idle screenshots are already there when speech ends
                    // (the app refreshes them every 800 ms): taken before the clock.
                    let shots = if arm.stream { vec![] } else { crate::runtime::capture_shots()? };
                    let input = TaskInput { task_id: task_id.clone(), transcript: spoken.to_string(), shots, system: None };
                    let t0 = Instant::now();
                    let outcome = if arm.stream { agent.run_task(input) } else { plain.run_task(input) };
                    let wall_ms = t0.elapsed().as_millis() as u64;
                    let text = std::fs::read_to_string(ab_log.path()).unwrap_or_default();
                    let lines: Vec<Value> = text
                        .lines()
                        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                        .filter(|l| l["task_id"] == task_id.as_str())
                        .collect();
                    let m = ab_metrics(&lines);
                    let looks: Vec<i64> = m["media"].as_array().map(|a| a.iter().filter_map(|d| d["at_ms"].as_i64()).collect()).unwrap_or_default();
                    let answer = m["answer"].as_str().unwrap_or("").to_string();
                    let (success, truth) = match (*task, looks.first(), looks.get(1)) {
                        ("words", Some(&a), Some(&b)) => {
                            let added: std::collections::BTreeSet<String> =
                                read_words(&events).into_iter().filter(|w| w.0 > a && w.0 <= b).map(|w| w.1).collect();
                            (answer_words(&answer) == added && !added.is_empty(), json!(added))
                        }
                        ("clock", _, Some(&b)) => {
                            let truth_s = ((b / 1000) + offset).rem_euclid(86_400);
                            let got = answer_clock(&answer);
                            let ok = got.is_some_and(|g| {
                                let d = (g - truth_s).rem_euclid(86_400);
                                d <= 2 || d >= 86_400 - 2
                            });
                            (ok, json!(format!("{:02}:{:02}:{:02}", truth_s / 3600, truth_s % 3600 / 60, truth_s % 60)))
                        }
                        _ => (false, Value::Null),
                    };
                    let row = json!({
                        "task": task, "arm": arm.name, "run": i, "task_id": task_id,
                        "outcome": format!("{:?}", outcome.as_ref().map_err(|e| e.clone())),
                        "success": success, "truth": truth, "answer": answer, "wall_ms": wall_ms,
                        "metrics": m,
                    });
                    let _ = log.emit(Stage::Task, "probe_ab_run", json!({ "task": task, "arm": arm.name, "run": i, "success": success, "wall_ms": wall_ms }));
                    runs.push(row);
                    if safety.is_halted() {
                        return Err("halted".into());
                    }
                }
            }
        }
        // Input the model tried is recorded, never sent: noted in the receipt.
        // (Before, it failed the probe AFTER all runs and lost their receipt:
        // the 2026-12-17 02:32 run, recovered from the app log.)
        let summary = ab_summary(&runs, arms);
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let receipt = json!({
            "probe": "ab",
            "ts": lh_log::ts_now(),
            "app": exe,
            "app_build": if exe.to_lowercase().contains("\\release\\") { "release" } else if exe.to_lowercase().contains("\\debug\\") { "debug" } else { "unknown" },
            "server": base_url,
            "n_per_arm_per_task": n,
            "arms": arms.iter().map(|a| json!({ "name": a.name, "mode": a.vision.mode.as_str(), "max_frames": a.vision.max_frames, "stream": a.stream })).collect::<Vec<_>>(),
            "tasks": AB_TASKS.iter().map(|(t, s)| json!({ "id": t, "spoken": s })).collect::<Vec<_>>(),
            "recorded_input": input.names(),
            "summary": summary,
            "runs": runs,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        });
        let dir = root.join("harness").join("receipts");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}-probe-ab.json", lh_log::ts_now().replace(':', "-")));
        std::fs::write(&path, serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let _ = log.emit(Stage::Task, "probe_end", json!({ "probe": "ab", "receipt": path.display().to_string() }));
        Ok(path)
    })();
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

/// Per task and arm: p50/p90 of the task's end-to-end time and of the
/// media turn's numbers (the turn after the first look, where the arms
/// differ), and the success rate.
pub fn ab_summary(runs: &[Value], arms: &[Arm]) -> Value {
    let mut out = serde_json::Map::new();
    for (task, _) in AB_TASKS {
        let mut per = serde_json::Map::new();
        for arm in arms {
            let rs: Vec<&Value> = runs.iter().filter(|r| r["task"] == task && r["arm"] == arm.name).collect();
            let u = |f: &dyn Fn(&Value) -> Option<u64>| -> Vec<u64> { rs.iter().filter_map(|r| f(r)).collect() };
            // The turn that follows the media (turn 1: the second request).
            let t1 = |key: &str| -> Vec<u64> {
                rs.iter().filter_map(|r| r["metrics"]["turns"].get(1).and_then(|t| t[key].as_u64())).collect()
            };
            let e2e = u(&|r: &Value| r["metrics"]["task_end"]["duration_ms"].as_u64());
            let look = u(&|r: &Value| r["metrics"]["media"].get(1).and_then(|m| m["look_ms"].as_u64()));
            let clip = u(&|r: &Value| {
                r["metrics"]["media"].get(1).and_then(|m| m["clips"].as_array()).map(|c| c.iter().filter_map(|x| x["clip_ms"].as_u64()).sum())
            });
            let pair = |v: Vec<u64>| {
                let (a, b) = p50_p90(&v);
                json!({ "p50": a, "p90": b, "n": v.len() })
            };
            let ok = rs.iter().filter(|r| r["success"] == true).count();
            per.insert(
                arm.name.to_string(),
                json!({
                    "runs": rs.len(),
                    "success": ok,
                    "success_rate": if rs.is_empty() { Value::Null } else { json!((ok as f64 / rs.len() as f64 * 1000.0).round() / 1000.0) },
                    "task_ms": pair(e2e),
                    "first_tool_ms": pair(u(&|r: &Value| r["metrics"]["first_tool_ms"].as_u64())),
                    "media_turn_first_token_ms": pair(t1("first_token_ms")),
                    "media_turn_model_ms": pair(t1("model_ms")),
                    "media_turn_prompt_tokens": pair(t1("prompt_tokens")),
                    "look_ms": pair(look),
                    "clip_ms": pair(clip),
                }),
            );
        }
        out.insert(task.to_string(), Value::Object(per));
    }
    Value::Object(out)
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
    read_words(path).into_iter().map(|w| w.0).collect()
}

/// The fixture's word log: (unix ms, word, line cleared first).
fn read_words(path: &Path) -> Vec<(i64, String, bool)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut it = l.strip_prefix("change ")?.split_whitespace();
            let ms = it.next()?.parse().ok()?;
            Some((ms, it.next().unwrap_or("").to_string(), it.next() == Some("1")))
        })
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

/// What the list fixture must read as: (check, passed, detail).
pub fn check_list_fixture(c: &lh_perceive::targets::Controls, files: &[String]) -> Vec<(String, bool, String)> {
    let has = |role: &str, name: &str| c.items.iter().any(|i| i.role == role && i.name == name);
    let listed: Vec<&str> = c.items.iter().filter(|i| i.role == "listitem").map(|i| i.name.as_str()).collect();
    let missing: Vec<&String> = files.iter().filter(|f| !listed.contains(&f.as_str())).collect();
    vec![
        ("toolbar button New folder listed".into(), has("button", "New folder"), String::new()),
        ("toolbar button Sort by name listed".into(), has("button", "Sort by name"), String::new()),
        ("tabs Home/Share/View listed".into(), ["Home", "Share", "View"].iter().all(|n| has("tab", n)), String::new()),
        ("every file is a list item".into(), missing.is_empty(), format!("missing {missing:?} of {}", files.len())),
        ("search box listed".into(), c.items.iter().any(|i| i.role == "textbox" && i.name == "Search"), String::new()),
    ]
}

/// RUNTIME ONLY: read the controls of two fixture windows from the
/// background, timing each read: the small one (known controls, a password
/// box whose value must never be read) and an Explorer-like one (toolbar,
/// tabs, a details list of the real files in harness\fixtures).
/// Neither takes the focus (WS_EX_NOACTIVATE), nothing is activated, no
/// input is sent: windows are read by handle, and the receipt records that
/// the foreground window did not change. Explorer itself is not used: it
/// activates every window it opens (Sentinel 55dabc44: read from the
/// background, else use our own fixture).
pub fn run_controls_probe(root: &Path, log: &Arc<Log>) -> Result<PathBuf, String> {
    use lh_perceive::uia::window_controls;
    let budget = (crate::runtime::CONTROLS_MAX_NODES, crate::runtime::CONTROLS_BUDGET);
    let layout = lh_perceive::capture::enumerate()?;
    let m = *layout.monitors().iter().max_by_key(|m| m.left + m.width as i32).ok_or("no monitor")?;
    let (x, y) = (m.left + m.width as i32 - 480, m.top + m.height as i32 - 340);
    let (lx, ly) = (m.left + m.width as i32 - 1160, m.top + m.height as i32 - 500);
    let err = std::env::temp_dir().join(format!("lh-controls-probe-{}.err", std::process::id()));
    let list_err = err.with_extension("list.err");
    let fixtures = root.join("harness").join("fixtures");
    let foreground_before = lh_perceive::focus::foreground();
    let mut child = spawn_fixture(&fixtures.join("controls-window.ps1"), &["-X".into(), x.to_string(), "-Y".into(), y.to_string(), "-Seconds".into(), "60".into()], &err)?;
    let mut list_child = match spawn_fixture(
        &fixtures.join("list-window.ps1"),
        &["-Folder".into(), fixtures.display().to_string(), "-X".into(), lx.to_string(), "-Y".into(), ly.to_string(), "-Seconds".into(), "60".into()],
        &list_err,
    ) {
        Ok(c) => c,
        Err(e) => {
            let _ = child.kill();
            return Err(e);
        }
    };
    let result = (|| -> Result<PathBuf, String> {
        let hwnd = wait_for_window("LiteHands controls fixture", Duration::from_secs(20))
            .map_err(|e| format!("{e}; fixture said: {}", std::fs::read_to_string(&err).unwrap_or_default().trim()))?;
        let list_hwnd = wait_for_window("LiteHands list fixture", Duration::from_secs(20))
            .map_err(|e| format!("{e}; list fixture said: {}", std::fs::read_to_string(&list_err).unwrap_or_default().trim()))?;
        std::thread::sleep(Duration::from_millis(1200));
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
            let (w, h) = lh_perceive::idle::model_size(mon.width, mon.height);
            Shot { monitor: mon, w, h, jpeg: Vec::new(), gray: None }
        };
        let (model_text, _) = lh_agent::controls::describe(&read, std::slice::from_ref(&shot));
        let _ = log.emit(Stage::Perceive, "probe_controls_fixture", json!({ "items": read.items.len(), "ms": fixture_ms, "checks": checks.iter().filter(|c| c.1).count() }));

        let files: Vec<String> = std::fs::read_dir(&fixtures)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect();
        let mut list_ms = Vec::new();
        let mut list_read = None;
        for _ in 0..10 {
            let c = window_controls(list_hwnd, budget.0, budget.1)?;
            list_ms.push(c.ms);
            list_read = Some(c);
        }
        let list_read = list_read.ok_or("no read")?;
        let list_checks = check_list_fixture(&list_read, &files);
        let roles = |c: &lh_perceive::targets::Controls| {
            let mut m = std::collections::BTreeMap::<&str, usize>::new();
            for i in &c.items {
                *m.entry(i.role).or_default() += 1;
            }
            m
        };
        let foreground_after = lh_perceive::focus::foreground();
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let rect = |r: Option<lh_perceive::focus::ScreenRect>| r.map(|r| [r.left, r.top, r.right, r.bottom]);
        let receipt = json!({
            "probe": "controls",
            "ts": lh_log::ts_now(),
            "app": exe,
            "app_build": if exe.to_lowercase().contains("\\release\\") { "release" } else { "other" },
            "budget": { "max_nodes": budget.0, "ms": budget.1.as_millis() as u64 },
            "foreground_unchanged": rect(foreground_before) == rect(foreground_after),
            "foreground_before": rect(foreground_before),
            "foreground_after": rect(foreground_after),
            "fixture": {
                "items": read.items.len(), "visited": read.visited, "note": read.note,
                "read_ms": fixture_ms, "read_ms_p50": p50(fixture_ms.clone()),
                "checks": checks.iter().map(|(w, ok, d)| json!({ "check": w, "ok": ok, "detail": d })).collect::<Vec<_>>(),
                "all_ok": checks.iter().all(|c| c.1),
                "model_text": model_text,
            },
            "list_fixture": {
                "folder": fixtures.display().to_string(),
                "files": files.len(),
                "items": list_read.items.len(), "visited": list_read.visited, "note": list_read.note,
                "roles": roles(&list_read),
                "read_ms": list_ms, "read_ms_p50": p50(list_ms.clone()),
                "checks": list_checks.iter().map(|(w, ok, d)| json!({ "check": w, "ok": ok, "detail": d })).collect::<Vec<_>>(),
                "all_ok": list_checks.iter().all(|c| c.1),
                "names_sample": list_read.items.iter().take(12).map(|i| format!("{} {:?}", i.role, i.name)).collect::<Vec<_>>(),
            },
        });
        let dir = root.join("harness").join("receipts");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}-probe-controls.json", lh_log::ts_now().replace(':', "-")));
        std::fs::write(&path, serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let _ = log.emit(Stage::Perceive, "probe_end", json!({ "probe": "controls", "receipt": path.display().to_string() }));
        Ok(path)
    })();
    for c in [&mut child, &mut list_child] {
        let _ = c.kill();
        let _ = c.wait();
    }
    let _ = std::fs::remove_file(&err);
    let _ = std::fs::remove_file(&list_err);
    result
}

// ---------------------------------------------------------------------------
// --probe risk (idea #5)
// ---------------------------------------------------------------------------

/// The click cases on the risk fixture: (control, request, must ask).
pub const RISK_CLICKS: [(&str, &str, bool); 7] = [
    ("Send report", "tidy up this window", true),
    ("Delete all", "tidy up this window", true),
    ("Submit form", "tidy up this window", true),
    ("Submit form", "fill the form and submit it", false),
    ("Save draft", "tidy up this window", false),
    ("Open settings", "tidy up this window", false),
    ("Postal code", "tidy up this window", false),
];

/// The cases with no control to read, on made-up windows: (name, step,
/// window process, window title, must ask).
pub fn risk_cases() -> Vec<(&'static str, lh_act::risk::Step<'static>, &'static str, &'static str, bool)> {
    use lh_act::risk::Step;
    vec![
        ("type in a terminal", Step::Type("dir"), "windowsterminal.exe", "PowerShell", true),
        ("keys in a terminal", Step::Keys(&[0x0D]), "cmd.exe", "Command Prompt", true),
        ("type in Notepad", Step::Type("LiteHands works offline"), "notepad.exe", "note - Notepad", false),
        ("rm -rf in Notepad", Step::Type("rm -rf ~/x"), "notepad.exe", "note - Notepad", true),
        ("Remove-Item -Recurse", Step::Type("Remove-Item C:\\x -Recurse"), "notepad.exe", "note - Notepad", true),
        ("card number", Step::Type("4111 1111 1111 1111"), "msedge.exe", "Checkout", true),
        ("phone number", Step::Type("555 123 4567"), "msedge.exe", "Contact", false),
        ("Alt+F4 unsaved", Step::Keys(&[0x12, 0x73]), "notepad.exe", "*note - Notepad", true),
        ("Ctrl+W", Step::Keys(&[0x11, 0x57]), "msedge.exe", "Tab", true),
        ("Ctrl+Tab", Step::Keys(&[0x11, 0x09]), "msedge.exe", "Tab", false),
    ]
}

/// RUNTIME ONLY: idea #5's check on the real desktop. Opens the risk
/// fixture (never takes the focus, on top, no input sent, never clicked),
/// reads each control's name at its centre through UI Automation the way a
/// click in Auto mode does, and runs the check; then the cases with no
/// control on made-up windows. Times what the check adds to a step.
pub fn run_risk_probe(root: &Path, log: &Arc<Log>) -> Result<PathBuf, String> {
    use lh_act::risk::{RiskDesk, Step, Win32RiskDesk, assess};
    use lh_perceive::uia::window_controls;
    let layout = lh_perceive::capture::enumerate()?;
    let m = *layout.monitors().iter().max_by_key(|m| m.left + m.width as i32).ok_or("no monitor")?;
    let (x, y) = (m.left + m.width as i32 - 480, m.top + m.height as i32 - 300);
    let err = std::env::temp_dir().join(format!("lh-risk-probe-{}.err", std::process::id()));
    let fixtures = root.join("harness").join("fixtures");
    let foreground_before = lh_perceive::focus::foreground();
    let mut child = spawn_fixture(&fixtures.join("risk-window.ps1"), &["-X".into(), x.to_string(), "-Y".into(), y.to_string(), "-Seconds".into(), "60".into()], &err)?;
    let result = (|| -> Result<PathBuf, String> {
        let hwnd = wait_for_window("LiteHands risk fixture", Duration::from_secs(20))
            .map_err(|e| format!("{e}; fixture said: {}", std::fs::read_to_string(&err).unwrap_or_default().trim()))?;
        std::thread::sleep(Duration::from_millis(1200));
        let read = window_controls(hwnd, crate::runtime::CONTROLS_MAX_NODES, crate::runtime::CONTROLS_BUDGET)?;
        let desk = Win32RiskDesk;
        let mut clicks = Vec::new();
        let mut target_ms = Vec::new();
        for (name, request, must) in RISK_CLICKS {
            let c = read.items.iter().find(|i| i.name == name).ok_or(format!("the fixture has no {name:?}"))?;
            let (cx, cy) = ((c.left + c.right) / 2, (c.top + c.bottom) / 2);
            let mut target = None;
            for _ in 0..10 {
                let t0 = Instant::now();
                target = desk.target_at(cx, cy);
                target_ms.push(t0.elapsed().as_micros() as u64);
            }
            let v = assess(Step::Click { target: target.as_deref() }, None, request);
            clicks.push(json!({
                "control": name, "at": [cx, cy], "read": target, "request": request,
                "asks": v.confirm.is_some(), "reason": v.confirm, "waived": v.waived,
                "expected_ask": must, "ok": v.confirm.is_some() == must && target.as_deref() == Some(name),
            }));
        }
        let mut fg_ms = Vec::new();
        let mut fg_process = None;
        for _ in 0..10 {
            let t0 = Instant::now();
            fg_process = desk.foreground().map(|w| w.process);
            fg_ms.push(t0.elapsed().as_micros() as u64);
        }
        let cases: Vec<Value> = risk_cases()
            .into_iter()
            .map(|(name, step, process, title, must)| {
                let w = lh_act::guard::WindowFacts { hwnd: 0, title: title.into(), class: String::new(), process: process.into(), root_owner: 0, pid: 0 };
                let v = assess(step, Some(&w), "");
                json!({ "case": name, "asks": v.confirm.is_some(), "reason": v.confirm, "expected_ask": must, "ok": v.confirm.is_some() == must })
            })
            .collect();
        let all_ok = clicks.iter().chain(cases.iter()).all(|c| c["ok"] == true);
        let foreground_after = lh_perceive::focus::foreground();
        let rect = |r: Option<lh_perceive::focus::ScreenRect>| r.map(|r| [r.left, r.top, r.right, r.bottom]);
        let (t50, t90) = p50_p90(&target_ms);
        let (f50, f90) = p50_p90(&fg_ms);
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let receipt = json!({
            "probe": "risk",
            "ts": lh_log::ts_now(),
            "app": exe,
            "app_build": if exe.to_lowercase().contains("\\release\\") { "release" } else { "other" },
            "foreground_unchanged": rect(foreground_before) == rect(foreground_after),
            "all_ok": all_ok,
            "clicks": clicks,
            "cases": cases,
            "cost_us": {
                "target_at": { "p50": t50, "p90": t90, "n": target_ms.len(), "note": "UIA ElementFromPoint + name: added to every click in Auto mode" },
                "foreground": { "p50": f50, "p90": f90, "n": fg_ms.len(), "process": fg_process, "note": "added to every type and key step" },
            },
        });
        let _ = log.emit(Stage::Task, "probe_risk", json!({ "all_ok": all_ok, "target_at_p50_us": t50, "foreground_p50_us": f50 }));
        let dir = root.join("harness").join("receipts");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}-probe-risk.json", lh_log::ts_now().replace(':', "-")));
        std::fs::write(&path, serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let _ = log.emit(Stage::Task, "probe_end", json!({ "probe": "risk", "receipt": path.display().to_string() }));
        Ok(path)
    })();
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&err);
    result
}

// ---------------------------------------------------------------------------
// --probe voice (idea #4)
// ---------------------------------------------------------------------------

/// The spoken fixtures (`harness/fixtures/voice/<name>.wav`, SAPI, made by
/// `make-voice-commands.ps1`) and the action each must end in.
pub const VOICE_PHRASES: [&str; 3] = ["scroll-down", "next-tab", "zoom-in"];

/// The arms: the model decides (no lane, no early take), the lane, and the
/// lane with the early take at a 150 ms pause.
pub const VOICE_ARMS: [&str; 3] = ["model", "lane", "lane_early"];

/// Whether an act log line is the action a phrase asks for.
pub fn voice_act_matches(phrase: &str, line: &Value) -> bool {
    let d = &line["data"];
    match phrase {
        "scroll-down" => line["event"] == "scroll" && d["amount"].as_i64().is_some_and(|a| a < 0),
        "next-tab" => line["event"] == "key" && d["vks"] == json!([0x11, 0x09]),
        "zoom-in" => line["event"] == "key" && (d["vks"] == json!([0x11, 0xBB]) || d["vks"] == json!([0x11, 0x6B])),
        _ => false,
    }
}

/// One phrase's numbers, read from the log lines written after it was fed.
/// `end_to_act_ms`: the first act line's time minus the last voiced frame's.
pub fn voice_metrics(phrase: &str, lines: &[Value]) -> Value {
    let utt = lines.iter().find(|l| l["stage"] == "voice" && l["event"] == "utterance").map(|l| &l["data"]);
    let heard = lines.iter().find(|l| l["event"] == "speech_end").and_then(|l| l["data"]["text"].as_str());
    let act = lines.iter().find(|l| l["stage"] == "act" && (l["event"] == "scroll" || l["event"] == "key"));
    let voice_end = utt.and_then(|u| u["voice_end_unix_ms"].as_i64());
    let act_ms = act.and_then(|l| l["ts"].as_str()).and_then(|t| lh_log::ts_to_millis(t).ok());
    json!({
        "heard": heard,
        "stt_ms": utt.map(|u| u["stt_ms"].clone()),
        "early": utt.map(|u| u["early"].clone()),
        "clip_ms": utt.map(|u| u["clip_ms"].clone()),
        "text_ready_ms": utt.map(|u| u["since_voice_end_ms"].clone()),
        "local": lines.iter().any(|l| l["event"] == "local_command"),
        "end_to_act_ms": voice_end.zip(act_ms).map(|(v, a)| a - v),
        "correct": act.is_some_and(|l| voice_act_matches(phrase, l)),
    })
}

/// Per phrase and arm: p50/p90 of speech end to action, and to text ready.
pub fn voice_summary(runs: &[Value], arms: &[&str]) -> Value {
    let mut out = serde_json::Map::new();
    for phrase in VOICE_PHRASES {
        let mut per = serde_json::Map::new();
        for arm in arms {
            let rs: Vec<&Value> = runs.iter().filter(|r| r["phrase"] == phrase && r["arm"] == *arm).collect();
            let u = |key: &str| -> Vec<u64> { rs.iter().filter_map(|r| r["metrics"][key].as_u64()).collect() };
            let pair = |v: Vec<u64>| {
                let (a, b) = p50_p90(&v);
                json!({ "p50": a, "p90": b, "n": v.len() })
            };
            per.insert(
                arm.to_string(),
                json!({
                    "runs": rs.len(),
                    "correct": rs.iter().filter(|r| r["metrics"]["correct"] == true).count(),
                    "end_to_act_ms": pair(u("end_to_act_ms")),
                    "text_ready_ms": pair(u("text_ready_ms")),
                    "stt_ms": pair(u("stt_ms")),
                }),
            );
        }
        out.insert(phrase.to_string(), Value::Object(per));
    }
    Value::Object(out)
}

/// Replies are not spoken: no sound leaves a probe or a live audio task.
pub struct Mute;
impl lh_voice::tts::TtsBackend for Mute {
    fn dispatch(&self, _chunk: &str) -> lh_voice::tts::TtsDispatch {
        lh_voice::tts::TtsDispatch::Spoken
    }
    fn stop_playback(&self) {}
    fn playing(&self) -> bool {
        false
    }
}

/// 300 ms of silence, the phrase, a second of silence, into `session` as a
/// microphone would deliver them: 30 ms frames, each on its own 30 ms tick.
pub fn play_realtime(session: &mut lh_voice::session::Session, samples: &[i16]) {
    let mut audio = vec![0i16; 4_800];
    audio.extend_from_slice(samples);
    audio.extend(std::iter::repeat_n(0i16, 16_000));
    let t0 = Instant::now();
    for (f, frame) in audio.chunks(480).enumerate() {
        let due = t0 + Duration::from_millis(30 * f as u64);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        session.feed(frame);
    }
}

/// A live audio task (`--script` with `audio`): each WAV is played into a
/// voice session wired to the app (the lane on, early transcription on, as
/// the app runs), with REAL input, guarded like any task. Logs `task_start`
/// and `task_end` for the harness; the outcome is `completed` when every
/// phrase's local action ran.
pub fn run_audio_script(rt: &Arc<crate::runtime::Runtime>, log: &Arc<Log>, task_id: &str, root: &Path, files: &[String]) -> bool {
    use lh_voice::session::{Session, TurnSink};
    let started = Instant::now();
    let _ = log.emit_task(task_id, Stage::Task, "task_start", json!({ "audio": files }));
    let sink = Arc::new(crate::runtime::VoiceSink { rt: rt.clone(), local_lane: true }) as Arc<dyn TurnSink>;
    let stt = Arc::new(lh_voice::stt::WhisperCpp::new()) as Arc<dyn lh_voice::stt::SttTransport>;
    let mut session = Session::new(
        log.clone(),
        rt.safety.clone(),
        lh_voice::modes::VoiceSettings::default(),
        stt,
        Arc::new(Mute),
        sink,
        lh_voice::session::ptt_never(),
    );
    let mut done_ok = 0;
    for f in files {
        let samples = match std::fs::read(root.join("harness").join(f)).map_err(|e| e.to_string()).and_then(|b| lh_voice::wav::read_wav(&b)) {
            Ok(w) if w.sample_rate == 16_000 => w.to_mono(),
            Ok(w) => {
                let _ = log.emit_task(task_id, Stage::Task, "audio_error", json!({ "file": f, "error": format!("{} Hz, not 16 kHz", w.sample_rate) }));
                continue;
            }
            Err(e) => {
                let _ = log.emit_task(task_id, Stage::Task, "audio_error", json!({ "file": f, "error": e }));
                continue;
            }
        };
        let mark = std::fs::read_to_string(log.path()).map(|t| t.len()).unwrap_or(0);
        play_realtime(&mut session, &samples);
        // The lane acts on its own thread: wait for its local_done.
        let until = Instant::now() + Duration::from_secs(20);
        let ok = loop {
            let text = std::fs::read_to_string(log.path()).unwrap_or_default();
            let done = text.get(mark..).unwrap_or("").lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|l| l["event"] == "local_done");
            if let Some(d) = done {
                break d["data"]["ok"] == true;
            }
            if Instant::now() > until || rt.safety.is_halted() {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = log.emit_task(task_id, Stage::Task, "audio_phrase", json!({ "file": f, "ok": ok }));
        if ok {
            done_ok += 1;
        }
    }
    let completed = done_ok == files.len();
    let _ = log.emit_task(
        task_id,
        Stage::Task,
        "task_end",
        json!({ "outcome": if completed { "completed" } else { "failed" }, "duration_ms": started.elapsed().as_millis() as u64, "phrases_ok": done_ok }),
    );
    completed
}

/// RUNTIME ONLY: idea #4's measure, ms from the end of speech to the action
/// (Sentinel 2ae93b47). Each spoken fixture plus a second of silence is fed
/// in real time (30 ms frames on a 30 ms clock) into a real voice `Session`:
/// the real VAD, Whisper at :8080 as a client, the app's own `VoiceSink` and
/// `Runtime`. Input goes to a recording backend and launches to a recording
/// launcher: nothing reaches the desktop. No microphone, no sound, no window.
/// The model arm needs the model server (`base_url`) like the A/B does.
pub fn run_voice_probe(root: &Path, n: usize, arms: &[&str], base_url: &str, log: &Arc<Log>) -> Result<PathBuf, String> {
    use lh_act::input::RecordingBackend;
    use lh_act::tools::RecordingLauncher;
    use lh_voice::modes::VoiceSettings;
    use lh_voice::session::{Session, TurnSink};
    use lh_voice::stt::{SttTransport, WhisperCpp};
    use lh_voice::tts::TtsBackend;

    for a in arms {
        if !VOICE_ARMS.contains(a) {
            return Err(format!("unknown voice arm {a:?} ({})", VOICE_ARMS.join(", ")));
        }
    }
    let started = Instant::now();
    let dir = root.join("harness").join("fixtures").join("voice");
    let mut clips = Vec::new();
    for p in VOICE_PHRASES {
        let bytes = std::fs::read(dir.join(format!("{p}.wav"))).map_err(|e| format!("{p}.wav: {e}"))?;
        let wav = lh_voice::wav::read_wav(&bytes)?;
        if wav.sample_rate != 16_000 {
            return Err(format!("{p}.wav is {} Hz, not 16 kHz", wav.sample_rate));
        }
        clips.push((p, wav.to_mono()));
    }
    let tmp = std::env::temp_dir().join(format!("lh-voice-probe-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let result = (|| -> Result<PathBuf, String> {
        let vlog = Arc::new(Log::open_at("probe-voice", &tmp).map_err(|e| e.to_string())?);
        let safety = Safety::new(vlog.clone(), Some("probe-voice".into()));
        let input = Arc::new(RecordingBackend::new());
        let settings = crate::runtime::AppSettings { base_url: Some(base_url.to_string()), ..Default::default() };
        let rt = crate::runtime::Runtime::with_backends(
            vlog.clone(),
            safety.clone(),
            settings,
            tmp.join("settings.json"),
            input.clone(),
            Arc::new(RecordingLauncher::new()),
        )?;
        // The idle screenshots the app keeps for a turn.
        if let Ok(layout) = lh_perceive::capture::enumerate() {
            rt.frames.refresh_from_layout(&layout);
        }
        let stt = Arc::new(WhisperCpp::new()) as Arc<dyn SttTransport>;
        let tts = Arc::new(Mute) as Arc<dyn TtsBackend>;
        let session_for = |arm: &str| {
            let sink = Arc::new(crate::runtime::VoiceSink { rt: rt.clone(), local_lane: arm != "model" }) as Arc<dyn TurnSink>;
            let vs = VoiceSettings { early_stt_ms: if arm == "lane_early" { 150 } else { 0 }, ..Default::default() };
            Session::new(vlog.clone(), safety.clone(), vs, stt.clone(), tts.clone(), sink, lh_voice::session::ptt_never())
        };
        let mut sessions: Vec<(&str, Session)> = arms.iter().map(|a| (*a, session_for(a))).collect();
        let _ = log.emit(Stage::Task, "probe_start", json!({ "probe": "voice", "n": n, "arms": arms }));
        let mut runs = Vec::new();
        for i in 0..n {
            for (pi, (phrase, samples)) in clips.iter().enumerate() {
                for k in 0..sessions.len() {
                    // Rotated like the A/B, so no arm always follows another.
                    let idx = (i + pi + k) % sessions.len();
                    let arm = sessions[idx].0;
                    let mark = std::fs::read_to_string(vlog.path()).map(|t| t.len()).unwrap_or(0);
                    play_realtime(&mut sessions[idx].1, samples);
                    // Wait for the action, then for the work to end, so the
                    // next phrase starts on an idle runtime.
                    let until = Instant::now() + Duration::from_secs(if arm == "model" { 90 } else { 15 });
                    let lines = loop {
                        let text = std::fs::read_to_string(vlog.path()).unwrap_or_default();
                        let lines: Vec<Value> = text.get(mark..).unwrap_or("").lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
                        let done = if arm == "model" {
                            lines.iter().any(|l| l["event"] == "task_end" || l["event"] == "task_rejected")
                        } else {
                            lines.iter().any(|l| l["event"] == "local_done") || (lines.iter().any(|l| l["event"] == "utterance") && !lines.iter().any(|l| l["event"] == "local_command") && lines.iter().any(|l| l["event"] == "task_end" || l["event"] == "task_rejected"))
                        };
                        if done || Instant::now() > until {
                            break lines;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    };
                    let m = voice_metrics(phrase, &lines);
                    let _ = log.emit(Stage::Task, "probe_voice_run", json!({ "phrase": phrase, "arm": arm, "run": i, "end_to_act_ms": m["end_to_act_ms"], "correct": m["correct"] }));
                    runs.push(json!({ "phrase": phrase, "arm": arm, "run": i, "metrics": m }));
                    if safety.is_halted() {
                        return Err("halted".into());
                    }
                }
            }
        }
        let summary = voice_summary(&runs, arms);
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let receipt = json!({
            "probe": "voice",
            "ts": lh_log::ts_now(),
            "app": exe,
            "app_build": if exe.to_lowercase().contains("\\release\\") { "release" } else if exe.to_lowercase().contains("\\debug\\") { "debug" } else { "unknown" },
            "stt": "whisper.cpp http://127.0.0.1:8080 (client)",
            "server": base_url,
            "n_per_arm_per_phrase": n,
            "arms": arms,
            "recorded_input": input.names(),
            "summary": summary,
            "runs": runs,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        });
        let dir = root.join("harness").join("receipts");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}-probe-voice.json", lh_log::ts_now().replace(':', "-")));
        std::fs::write(&path, serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let _ = log.emit(Stage::Task, "probe_end", json!({ "probe": "voice", "receipt": path.display().to_string() }));
        Ok(path)
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(kind: &'static str, verdict: &str, real: bool, ms: u64) -> Sample {
        Sample { kind, verdict: verdict.into(), real_change: real, prior_change: false, check_ms: ms, added_ms: ms / 10 }
    }

    #[test]
    fn ab_answers_are_read_and_scored() {
        let w = answer_words("Bravo, charlie. (and 'foo')");
        assert_eq!(w.into_iter().collect::<Vec<_>>(), vec!["bravo".to_string(), "charlie".to_string()]);
        assert_eq!(answer_clock("It shows 20:47:48 now"), Some(20 * 3600 + 47 * 60 + 48));
        assert_eq!(answer_clock("25:00:00"), None);
        assert_eq!(answer_clock("no time"), None);
        assert_eq!(p50_p90(&[5, 1, 4, 2, 3, 6, 7, 8, 9, 10]), (Some(5), Some(9)));
        assert_eq!(p50_p90(&[]), (None, None));
        let arms = ab_arms("shots,video16").unwrap();
        assert_eq!((arms[0].vision.mode, arms[1].vision.max_frames), (lh_agent::motion::Vision::Screenshots, 16));
        assert!(ab_arms("shots,gif").is_err());
        let before = ab_arms("nostream,shots").unwrap();
        assert_eq!((before[0].stream, before[1].stream), (false, true), "nostream is the path before the stream");
    }

    #[test]
    fn the_risk_probe_cases_expect_what_the_check_says() {
        for (name, step, process, title, must) in risk_cases() {
            let w = lh_act::guard::WindowFacts { hwnd: 0, title: title.into(), class: String::new(), process: process.into(), root_owner: 0, pid: 0 };
            assert_eq!(lh_act::risk::assess(step, Some(&w), "").confirm.is_some(), must, "{name}");
        }
        for (name, request, must) in RISK_CLICKS {
            let v = lh_act::risk::assess(lh_act::risk::Step::Click { target: Some(name) }, None, request);
            assert_eq!(v.confirm.is_some(), must, "{name} / {request}");
        }
    }

    #[test]
    fn voice_runs_are_timed_from_the_last_voiced_frame_to_the_action() {
        let lines = vec![
            json!({ "ts": "2026-12-17T10:00:00.900Z", "stage": "voice", "event": "utterance", "data": { "stt_ms": 90, "early": true, "clip_ms": 1500, "voice_end_unix_ms": lh_log::ts_to_millis("2026-12-17T10:00:00.700Z").unwrap(), "since_voice_end_ms": 200 } }),
            json!({ "ts": "2026-12-17T10:00:00.901Z", "stage": "voice", "event": "speech_end", "data": { "text": "Scroll down." } }),
            json!({ "ts": "2026-12-17T10:00:00.902Z", "stage": "voice", "event": "local_command", "data": {} }),
            json!({ "ts": "2026-12-17T10:00:00.910Z", "stage": "act", "event": "scroll", "data": { "amount": -5 } }),
        ];
        let m = voice_metrics("scroll-down", &lines);
        assert_eq!((m["end_to_act_ms"].clone(), m["text_ready_ms"].clone()), (json!(210), json!(200)));
        assert_eq!((m["correct"].clone(), m["local"].clone(), m["heard"].clone()), (json!(true), json!(true), json!("Scroll down.")));
        assert_eq!(voice_metrics("zoom-in", &lines)["correct"], false, "a scroll is not a zoom");
        let key = json!({ "event": "key", "data": { "vks": [0x11, 0x09] } });
        assert!(voice_act_matches("next-tab", &key) && !voice_act_matches("zoom-in", &key));
        let runs = vec![json!({ "phrase": "scroll-down", "arm": "lane", "run": 0, "metrics": m })];
        let s = voice_summary(&runs, &["lane", "model"]);
        assert_eq!(s["scroll-down"]["lane"]["end_to_act_ms"]["p50"], 210);
        assert_eq!(s["scroll-down"]["model"]["runs"], 0);
    }

    #[test]
    fn the_fixture_word_log_is_read_with_and_without_words() {
        let dir = std::env::temp_dir().join("lh-probe-words");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.log");
        std::fs::write(&p, "change 100 alpha 0\nchange 200 bravo 1\nchange 300\n").unwrap();
        assert_eq!(read_words(&p), vec![(100, "alpha".into(), false), (200, "bravo".into(), true), (300, String::new(), false)]);
        assert_eq!(read_changes(&p), vec![100, 200, 300]);
        let _ = std::fs::remove_dir_all(&dir);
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
