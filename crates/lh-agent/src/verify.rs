//! Screen checks around every input action (ideas #2 and #3 in
//! docs/ideas-from-skydive-clones.md; Ryan picked both, 2026-12-16).
//!
//! Before a click, drag or pointed scroll: the patch around the target in the
//! screenshot the model saw is compared with the screen now. When it changed
//! (a menu opened over it, a dialog moved it), the action is refused and the
//! rest of that reply's input actions are skipped: the model looks again.
//!
//! After any input action: the screen before and after is compared, noise
//! ignored (a blinking caret, a clock ticking, see `lh_perceive::change`). The
//! tool result tells the model whether anything changed where it acted, only
//! elsewhere, or nowhere. An action repeated exactly after it changed nothing
//! is refused, and three actions in a row that change nothing end the task.
//!
//! Reference read on GitHub only, not copied: saadkamal/opensky
//! `app/controls/guard.js` (`before`, `after`, `repeats`),
//! BOT-HARI-01/opendive `src/core/streamPlanner.ts` (`isMajorPlanChange`) and
//! `src/core/targeting.ts` (`checkPointerTargetsStale`),
//! EschatiaLabs/localdive `src/localdive/agent/decision.py` (`_unchanged`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use lh_act::lh_perceive::change::{self, Gray, Mask, Rect, Verdict};
use lh_act::lh_perceive::monitors::Monitor;
use lh_act::lh_perceive::targets::Controls;
use lh_act::safety::Safety;
use lh_log::{Log, Stage};
use litetui_backends::request::ToolCall;
use serde_json::{Value, json};

use crate::agent::Shot;

/// A rectangle in virtual-desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// What the checks read from the live desktop. The app passes the real one
/// (BitBlt, GetGUIThreadInfo); tests pass fakes.
pub trait Probe: Send + Sync {
    /// `monitor` now, on the grid of a `w`x`h` screenshot of it.
    fn gray(&self, monitor: &Monitor, w: u32, h: u32) -> Result<Gray, String>;
    /// The text caret, when the focused app has a system caret.
    fn caret(&self) -> Option<Area>;
    /// The foreground window.
    fn foreground(&self) -> Option<Area>;
    /// The foreground window's controls (idea #1). `None` when this desktop
    /// has no reader for them.
    fn controls(&self) -> Option<Result<Controls, String>> {
        None
    }
    /// Where `monitor`'s picture changed after `t`, on the grid of a `w`x`h`
    /// screenshot, as the OS reported it (Desktop Duplication's dirty and
    /// move rectangles). `None` when there are no such reports: then every
    /// look compares pixels.
    fn changes_since(&self, _monitor: &Monitor, _w: u32, _h: u32, _t: Instant) -> Option<Vec<Rect>> {
        None
    }
}

/// Half-size of the region around a click that counts as "where it acted".
const NEAR_CLICK: i32 = 40;
/// A scroll moves a lot of the window around its point.
const NEAR_SCROLL: i32 = 160;
/// Typed text appears to the right of the caret.
const NEAR_CARET: i32 = 48;
/// After an action, look every LOOK_EVERY until something changed, for at
/// most LOOK_FOR after the action (the loop's 400 ms SETTLE, which then
/// counts as already waited). Two fixed looks at 120 + 280 ms cost a p50
/// of 489-490 ms per no-change sample and ~150 ms per change (2026-12-17,
/// `--probe change`, commit 011595c).
const LOOK_EVERY: Duration = Duration::from_millis(50);
const LOOK_FOR: Duration = Duration::from_millis(400);
/// Actions in a row with no visible effect that end the task.
pub const NO_EFFECT_LIMIT: u32 = 3;

/// The input tools these checks wrap.
fn is_input(name: &str) -> bool {
    matches!(name, "click" | "double_click" | "drag" | "scroll" | "type" | "key")
}

/// An action's place: the monitor it acts on and its region there, in gray
/// (= screenshot) pixels, plus the points a stale check looks at.
struct Target {
    shot: usize,
    region: Rect,
    points: Vec<(i32, i32)>,
}

pub struct Verifier {
    probe: Arc<dyn Probe>,
    log: Arc<Log>,
    safety: Arc<Safety>,
    task_id: String,
    /// The screenshots the model is looking at.
    seen: Vec<Shot>,
    /// An action of ours ran since `seen` was taken: the frames between are
    /// no longer a measure of what changes on its own.
    acted: bool,
    /// Why the rest of this reply's input actions are skipped.
    blocked: Option<String>,
    /// The last action that changed nothing, so its exact repeat is refused.
    last_no_effect: Option<String>,
    no_effect_streak: u32,
    /// When the last checked action ran: the loop's settle before new
    /// screenshots counts from it.
    last_check: Option<Instant>,
    /// The last check's own time, and the part of it the loop did not
    /// already wait (its settle): (total_ms, added_ms).
    last_cost: Option<(u64, u64)>,
}

impl Verifier {
    pub fn new(probe: Arc<dyn Probe>, log: Arc<Log>, safety: Arc<Safety>, task_id: &str, shots: &[Shot]) -> Self {
        Self {
            probe,
            log,
            safety,
            task_id: task_id.to_string(),
            seen: shots.to_vec(),
            acted: false,
            blocked: None,
            last_no_effect: None,
            no_effect_streak: 0,
            last_check: None,
            last_cost: None,
        }
    }

    /// (total_ms, added_ms) of the last check: see `last_cost`.
    pub fn last_cost(&self) -> Option<(u64, u64)> {
        self.last_cost
    }

    /// How long ago the last checked action ran, when `name` (the round's
    /// last tool) was one: the loop waits only the rest of its settle time.
    pub fn since_checked(&self, name: &str) -> Option<Duration> {
        if !is_input(name) {
            return None;
        }
        self.last_check.map(|at| at.elapsed())
    }

    /// New screenshots went to the model.
    pub fn seen(&mut self, shots: &[Shot]) {
        self.seen = shots.to_vec();
        self.acted = false;
    }

    /// A new model reply: its actions are judged afresh.
    pub fn new_turn(&mut self) {
        self.blocked = None;
    }

    /// A tool that can change the screen ran outside these checks.
    pub fn acted(&mut self) {
        self.acted = true;
    }

    /// Why the task must stop, once [`NO_EFFECT_LIMIT`] actions in a row
    /// changed nothing.
    pub fn stop_reason(&self) -> Option<String> {
        (self.no_effect_streak >= NO_EFFECT_LIMIT)
            .then(|| format!("stopped: {NO_EFFECT_LIMIT} actions in a row had no visible effect"))
    }

    fn emit(&self, stage: Stage, event: &str, data: Value) {
        let _ = self.log.emit_task(&self.task_id, stage, event, data);
    }

    /// Run `act` (one tool call) inside the checks. Returns the tool result
    /// the model gets.
    pub fn around(&mut self, call: &ToolCall, act: impl FnOnce() -> String) -> String {
        if !is_input(&call.name) {
            return act();
        }
        if let Some(why) = &self.blocked {
            self.emit(Stage::Task, "action_skipped", json!({ "tool": call.name, "why": why }));
            return format!("error: not done: {why}");
        }
        if let Some(why) = self.stop_reason() {
            return format!("error: not done: {why}");
        }
        let args: Value = serde_json::from_str(&call.arguments).unwrap_or_default();
        let sig = signature(&call.name, &args);
        if self.last_no_effect.as_deref() == Some(sig.as_str()) {
            let why = format!("this {} is the same as the last one, which had no visible effect; look at the screenshot and try something else", call.name);
            self.emit(Stage::Task, "repeat_refused", json!({ "tool": call.name, "signature": sig }));
            self.blocked = Some("an earlier action in this reply was refused; look at the new screenshot".to_string());
            return format!("error: not done: {why}");
        }
        let Some(target) = self.target(&call.name, &args) else {
            self.acted = true;
            return act();
        };
        let started = Instant::now();
        let shot = self.seen[target.shot].clone();
        let pre = match self.probe.gray(&shot.monitor, shot.w, shot.h) {
            Ok(g) => g,
            Err(e) => {
                self.emit(Stage::Perceive, "capture_error", json!({ "error": e, "for": "change_check" }));
                self.acted = true;
                return act();
            }
        };
        let pre_ms = started.elapsed().as_millis() as u64;
        // Idea #3: the spot the model chose must still look as it saw it.
        if let Some(seen) = shot.gray.as_deref() {
            for &(x, y) in &target.points {
                let patch = change::patch_stale(seen, &pre, x, y);
                if patch.stale {
                    let why = format!(
                        "the screen around ({x}, {y}) on monitor {} changed since the screenshot you saw",
                        shot.monitor.id
                    );
                    self.emit(
                        Stage::Perceive,
                        "stale_target",
                        json!({ "tool": call.name, "monitor": shot.monitor.id, "x": x, "y": y,
                                "mean": round2(patch.mean), "fraction": round2(patch.fraction), "ms": pre_ms }),
                    );
                    self.blocked = Some("an earlier action in this reply was refused because the screen changed; look at the new screenshot".to_string());
                    return format!("error: not done: {why}. Look at the new screenshot first.");
                }
            }
        }
        // Pixels that changed with no action of ours since the screenshot
        // are the screen's own motion (a clock): not counted after the action.
        let mask: Option<Mask> = match (self.acted, shot.gray.as_deref()) {
            (false, Some(seen)) => change::volatile(seen, &pre),
            _ => None,
        };
        let result = act();
        self.acted = true;
        let acted = Instant::now();
        if result.starts_with("error:") || self.safety.is_halted() {
            return result; // it did not happen, or a halt ended the task
        }
        let acted_at = started.elapsed().as_millis() as u64;
        let mut looks = 0;
        // Looks the OS change reports answered alone: nothing changed on
        // the monitor since the action, so there was nothing to compare.
        let mut quiet_looks = 0;
        let mut change = change::Change::default();
        while looks == 0 || acted.elapsed() < LOOK_FOR {
            let wait = LOOK_EVERY.min(LOOK_FOR.saturating_sub(acted.elapsed()));
            if !self.pause(wait) {
                return result;
            }
            looks += 1;
            // Since `started`, not `acted`: a change between the "before"
            // picture and the action must still be compared.
            if self.probe.changes_since(&shot.monitor, shot.w, shot.h, started).is_some_and(|r| r.is_empty()) {
                quiet_looks += 1;
                continue;
            }
            let post = match self.probe.gray(&shot.monitor, shot.w, shot.h) {
                Ok(g) => g,
                Err(e) => {
                    self.emit(Stage::Perceive, "capture_error", json!({ "error": e, "for": "change_check" }));
                    return result;
                }
            };
            change = change::compare(&pre, &post, Some(target.region), mask.as_ref());
            if change.verdict() != Verdict::None {
                break;
            }
        }
        let verdict = change.verdict();
        self.last_check = Some(acted);
        // The looks overlap the settle the loop waits after an action anyway
        // (it now counts from `acted`); what the check adds on top is its
        // "before" capture and any look past LOOK_FOR.
        let total_ms = started.elapsed().as_millis() as u64;
        let added_ms = acted_at + acted.elapsed().saturating_sub(LOOK_FOR).as_millis() as u64;
        self.last_cost = Some((total_ms, added_ms));
        self.emit(
            Stage::Perceive,
            "change_check",
            json!({
                "tool": call.name, "monitor": shot.monitor.id, "verdict": verdict.as_str(),
                "near_px": change.near_px, "elsewhere_px": change.elsewhere_px, "largest_px": change.largest_px,
                "thin_px": change.thin_px, "volatile_px": change.volatile_px, "raw_px": change.raw_px,
                "masked": mask.is_some(), "looks": looks, "quiet_looks": quiet_looks,
                "pre_ms": pre_ms, "act_ms": acted_at - pre_ms, "total_ms": total_ms, "added_ms": added_ms,
            }),
        );
        let note = match verdict {
            Verdict::Near => {
                self.last_no_effect = None;
                self.no_effect_streak = 0;
                "[screen check] the screen changed where you acted."
            }
            Verdict::Elsewhere => {
                self.last_no_effect = None;
                self.no_effect_streak = 0;
                "[screen check] nothing changed where you acted, but the screen changed elsewhere; look at the new screenshot."
            }
            Verdict::None => {
                self.last_no_effect = Some(sig);
                self.no_effect_streak += 1;
                "[screen check] no visible change after this action. Do not repeat it unchanged; look at the new screenshot and try something else."
            }
        };
        format!("{result}\n{note}")
    }

    /// Sleep, watching for a halt; false when one came.
    fn pause(&self, d: Duration) -> bool {
        let until = Instant::now() + d;
        while Instant::now() < until {
            if self.safety.is_halted() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10).min(until - Instant::now()));
        }
        !self.safety.is_halted()
    }

    fn target(&self, name: &str, args: &Value) -> Option<Target> {
        let int = |k: &str| args.get(k).and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok());
        let on_monitor = || {
            let id = args.get("monitor").and_then(Value::as_u64)?;
            self.seen.iter().position(|s| u64::from(s.monitor.id) == id)
        };
        match name {
            "click" | "double_click" => {
                let (x, y) = (int("x")?, int("y")?);
                Some(Target { shot: on_monitor()?, region: Rect::around(x, y, NEAR_CLICK), points: vec![(x, y)] })
            }
            "drag" => {
                let (x, y, tx, ty) = (int("x")?, int("y")?, int("to_x")?, int("to_y")?);
                let region = Rect::around(x, y, NEAR_CLICK).union(Rect::around(tx, ty, NEAR_CLICK));
                Some(Target { shot: on_monitor()?, region, points: vec![(x, y)] })
            }
            "scroll" if args.get("monitor").is_some() => {
                let (x, y) = (int("x")?, int("y")?);
                Some(Target { shot: on_monitor()?, region: Rect::around(x, y, NEAR_SCROLL), points: vec![] })
            }
            // Keys, typing and a scroll at the cursor act where the keyboard
            // focus is: the caret when there is one, else the window.
            _ => {
                let caret = if name == "type" { self.probe.caret() } else { None };
                let area = caret.or_else(|| self.probe.foreground())?;
                let (cx, cy) = ((area.left + area.right) / 2, (area.top + area.bottom) / 2);
                let shot = self.seen.iter().position(|s| s.monitor.contains(cx, cy))?;
                let s = &self.seen[shot];
                let region = to_gray(&s.monitor, s.w, s.h, area);
                let region = if caret.is_some() { region.grow(NEAR_CARET) } else { region };
                Some(Target { shot, region, points: vec![] })
            }
        }
    }
}

/// A desktop rectangle on a screenshot's grid.
fn to_gray(m: &Monitor, w: u32, h: u32, a: Area) -> Rect {
    let gx = |x: i32| ((x - m.left) as i64 * w as i64 / m.width.max(1) as i64) as i32;
    let gy = |y: i32| ((y - m.top) as i64 * h as i64 / m.height.max(1) as i64) as i32;
    Rect { x0: gx(a.left), y0: gy(a.top), x1: gx(a.right).max(gx(a.left) + 1), y1: gy(a.bottom).max(gy(a.top) + 1) }
}

/// What makes two actions "the same": the tool and its arguments, with
/// points rounded to 5 px so a nudge of a pixel or two is still a repeat.
fn signature(name: &str, args: &Value) -> String {
    let mut parts = vec![name.to_string()];
    if let Some(obj) = args.as_object() {
        let mut keys: Vec<&String> = obj.keys().collect();
        keys.sort();
        for k in keys {
            let v = &obj[k];
            let shown = match (k.as_str(), v.as_i64()) {
                ("x" | "y" | "to_x" | "to_y", Some(n)) => (n / 5).to_string(),
                _ => v.to_string(),
            };
            parts.push(format!("{k}={shown}"));
        }
    }
    parts.join(" ")
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Hands out scripted frames in order; the last one repeats.
    struct Frames {
        frames: Mutex<VecDeque<Gray>>,
        caret: Option<Area>,
    }

    impl Probe for Frames {
        fn gray(&self, _m: &Monitor, _w: u32, _h: u32) -> Result<Gray, String> {
            let mut f = self.frames.lock().unwrap();
            if f.len() > 1 { Ok(f.pop_front().unwrap()) } else { f.front().cloned().ok_or("no frame".into()) }
        }
        fn caret(&self) -> Option<Area> {
            self.caret
        }
        fn foreground(&self) -> Option<Area> {
            Some(Area { left: 0, top: 0, right: 100, bottom: 100 })
        }
    }

    fn flat(v: u8) -> Gray {
        Gray { w: 100, h: 100, px: vec![v; 10_000] }
    }

    fn with_box(base: u8, x0: usize, y0: usize, x1: usize, y1: usize, v: u8) -> Gray {
        let mut g = flat(base);
        for y in y0..y1 {
            for x in x0..x1 {
                g.px[y * 100 + x] = v;
            }
        }
        g
    }

    fn shot(gray: Gray) -> Shot {
        let monitor = Monitor { id: 0, left: 0, top: 0, width: 100, height: 100, primary: true, scale: 1.0 };
        Shot { monitor, w: 100, h: 100, jpeg: vec![], gray: Some(Arc::new(gray)) }
    }

    fn verifier(tag: &str, seen: Gray, frames: Vec<Gray>, caret: Option<Area>) -> (Verifier, std::path::PathBuf, Arc<Log>) {
        let dir = std::env::temp_dir().join(format!("lh-agent-verify-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("verify-test", &dir).unwrap());
        let safety = Safety::new(log.clone(), None);
        let probe = Arc::new(Frames { frames: Mutex::new(frames.into()), caret });
        (Verifier::new(probe, log.clone(), safety, "t", &[shot(seen)]), dir, log)
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall { id: "c".into(), name: name.into(), arguments: args.to_string() }
    }

    #[test]
    fn a_click_that_changed_its_spot_says_so() {
        // pre = the seen frame; post has a pressed button at the click.
        let (mut v, dir, log) = verifier("near", flat(200), vec![flat(200), with_box(200, 45, 45, 60, 55, 40)], None);
        let out = v.around(&call("click", json!({"monitor": 0, "x": 50, "y": 50})), || "ok".into());
        assert!(out.starts_with("ok\n") && out.contains("changed where you acted"), "{out}");
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("\"change_check\"") && text.contains("\"verdict\":\"near\""), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stale_target_is_refused_and_the_rest_of_the_reply_skipped() {
        // A menu opened over the point after the screenshot was taken.
        let (mut v, dir, _log) = verifier("stale", flat(200), vec![with_box(200, 30, 30, 80, 80, 20)], None);
        let mut ran = false;
        let out = v.around(&call("click", json!({"monitor": 0, "x": 50, "y": 50})), || {
            ran = true;
            "ok".into()
        });
        assert!(!ran, "the click never ran");
        assert!(out.starts_with("error: not done:") && out.contains("changed since the screenshot"), "{out}");
        let typed = v.around(&call("type", json!({"text": "x"})), || "ok".into());
        assert!(typed.starts_with("error: not done:") && typed.contains("refused"), "{typed}");
        v.new_turn();
        assert!(v.blocked.is_none(), "a new reply starts unblocked");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn no_effect_is_reported_its_repeat_refused_and_three_stop_the_task() {
        let (mut v, dir, _log) = verifier("none", flat(200), vec![flat(200)], None);
        let click = |x: i64| call("click", json!({"monitor": 0, "x": x, "y": 50}));
        let out = v.around(&click(50), || "ok".into());
        assert!(out.contains("no visible change"), "{out}");
        let again = v.around(&click(51), || panic!("an exact repeat must not run"));
        assert!(again.contains("same as the last one"), "{again}");
        v.new_turn();
        assert!(v.around(&click(20), || "ok".into()).contains("no visible change"));
        assert!(v.stop_reason().is_none());
        assert!(v.around(&click(80), || "ok".into()).contains("no visible change"));
        assert!(v.stop_reason().unwrap().contains("3 actions"), "three in a row stop it");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_caret_blink_and_a_ticking_clock_are_not_effects() {
        // Seen: clock shows "1". Pre: it ticked to "2" (no action of ours).
        // Post: caret blinked on, clock ticked to "3". Typing went nowhere.
        let seen = with_box(255, 80, 5, 86, 12, 0);
        let pre = with_box(255, 80, 5, 86, 12, 60);
        let mut post = with_box(255, 80, 5, 86, 12, 120);
        for y in 40..54 {
            post.px[y * 100 + 30] = 0; // the caret
        }
        let caret = Some(Area { left: 30, top: 40, right: 31, bottom: 54 });
        let (mut v, dir, _log) = verifier("noise", seen, vec![pre, post], caret);
        let out = v.around(&call("type", json!({"text": "x"})), || "ok".into());
        assert!(out.contains("no visible change"), "{out}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The OS reports no change on the monitor: no look reads a picture.
    struct Still {
        grays: Mutex<u32>,
    }

    impl Probe for Still {
        fn gray(&self, _m: &Monitor, _w: u32, _h: u32) -> Result<Gray, String> {
            *self.grays.lock().unwrap() += 1;
            Ok(flat(200))
        }
        fn caret(&self) -> Option<Area> {
            None
        }
        fn foreground(&self) -> Option<Area> {
            None
        }
        fn changes_since(&self, _m: &Monitor, _w: u32, _h: u32, _t: Instant) -> Option<Vec<Rect>> {
            Some(vec![])
        }
    }

    #[test]
    fn with_os_change_reports_a_still_screen_is_never_compared() {
        let dir = std::env::temp_dir().join("lh-agent-verify-still");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("verify-test", &dir).unwrap());
        let safety = Safety::new(log.clone(), None);
        let probe = Arc::new(Still { grays: Mutex::new(0) });
        let mut v = Verifier::new(probe.clone(), log.clone(), safety, "t", &[shot(flat(200))]);
        let out = v.around(&call("click", json!({"monitor": 0, "x": 50, "y": 50})), || "ok".into());
        assert!(out.contains("no visible change"), "{out}");
        assert_eq!(*probe.grays.lock().unwrap(), 1, "only the 'before' picture was read");
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("\"quiet_looks\":"), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tools_that_are_not_input_pass_straight_through() {
        let (mut v, dir, _log) = verifier("other", flat(200), vec![], None);
        assert_eq!(v.around(&call("read_file", json!({"path": "x"})), || "text".into()), "text");
        assert_eq!(v.around(&call("draw", json!({"shape": "ring"})), || "ok".into()), "ok");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn signatures_round_points_and_ignore_key_order() {
        let a = signature("click", &json!({"monitor": 0, "x": 50, "y": 51}));
        let b = signature("click", &json!({"y": 53, "x": 52, "monitor": 0}));
        assert_eq!(a, b);
        assert_ne!(a, signature("click", &json!({"monitor": 0, "x": 60, "y": 51})));
        assert_ne!(signature("type", &json!({"text": "a"})), signature("type", &json!({"text": "b"})));
    }
}
