//! A live run beside the user (Ryan 2026-12-17 via Sentinel 7cef5b4e: "If
//! his mouse or keyboard input is detected mid-run, pause the run and resume
//! only after 5 s of no human input").
//!
//! Windows keeps the time of the last input of any kind (`GetLastInputInfo`),
//! LiteHands' own `SendInput` included. A thread reads it every 25 ms; input
//! more than [`OWN_MARGIN_MS`] after LiteHands' own last injection is the
//! user's. No hook is installed and nothing is blocked: the user's input
//! always reaches their windows; LiteHands only waits.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use lh_log::{Log, Stage};
use serde_json::json;

use crate::safety::Safety;

/// Input this soon after LiteHands' own counts as its own.
pub const OWN_MARGIN_MS: u32 = 60;
/// How long the user must be still before the next step (Sentinel 7cef5b4e).
pub const IDLE_NEEDED: Duration = Duration::from_secs(5);

pub struct HumanWatch {
    /// GetTickCount of LiteHands' own last injection.
    own_tick: AtomicU32,
    /// GetTickCount of the user's last input; 0: none seen.
    human_tick: AtomicU32,
    stop: AtomicBool,
}

impl HumanWatch {
    /// RUNTIME ONLY: starts the polling thread.
    #[cfg(windows)]
    pub fn start() -> Arc<Self> {
        let w = Arc::new(Self { own_tick: AtomicU32::new(now_tick()), human_tick: AtomicU32::new(0), stop: AtomicBool::new(false) });
        let t = w.clone();
        let _ = std::thread::Builder::new().name("lh-human".into()).spawn(move || {
            let mut seen = last_input_tick();
            while !t.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(25));
                let last = last_input_tick();
                if last != seen {
                    seen = last;
                    t.observe(last);
                }
            }
        });
        w
    }

    /// A watch fed by hand (tests).
    pub fn manual() -> Arc<Self> {
        Arc::new(Self { own_tick: AtomicU32::new(0), human_tick: AtomicU32::new(0), stop: AtomicBool::new(true) })
    }

    /// A new last-input time: the user's unless it follows LiteHands' own.
    pub fn observe(&self, last_input: u32) {
        let own = self.own_tick.load(Ordering::SeqCst);
        if last_input.wrapping_sub(own) > OWN_MARGIN_MS && last_input.wrapping_sub(own) < u32::MAX / 2 {
            self.human_tick.store(last_input, Ordering::SeqCst);
        }
    }

    /// Called around every injection.
    pub fn note_inject(&self) {
        self.own_tick.store(now_tick(), Ordering::SeqCst);
    }

    /// Since the user's last input, if any was seen.
    pub fn since_human(&self) -> Option<Duration> {
        let h = self.human_tick.load(Ordering::SeqCst);
        (h != 0).then(|| Duration::from_millis(now_tick().wrapping_sub(h) as u64))
    }

    /// Block until the user has been still for [`IDLE_NEEDED`] (or a halt).
    /// Logs `human_pause` and `human_resume` around a wait.
    pub fn wait_idle(&self, safety: &Safety, log: &Log, task_id: Option<&str>) -> Result<(), String> {
        let busy = |s: Option<Duration>| s.is_some_and(|d| d < IDLE_NEEDED);
        if !busy(self.since_human()) {
            return Ok(());
        }
        let emit = |event: &str, data| {
            let _ = match task_id {
                Some(t) => log.emit_task(t, Stage::Task, event, data),
                None => log.emit(Stage::Task, event, data),
            };
        };
        let started = Instant::now();
        emit("human_pause", json!({ "since_input_ms": self.since_human().map(|d| d.as_millis() as u64) }));
        while busy(self.since_human()) {
            safety.check()?;
            std::thread::sleep(Duration::from_millis(50));
        }
        emit("human_resume", json!({ "waited_ms": started.elapsed().as_millis() as u64 }));
        Ok(())
    }
}

impl Drop for HumanWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(windows)]
fn now_tick() -> u32 {
    // SAFETY: plain query.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount() }
}

#[cfg(not(windows))]
fn now_tick() -> u32 {
    0
}

#[cfg(windows)]
fn last_input_tick() -> u32 {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: li is a valid, sized out struct.
    unsafe { GetLastInputInfo(&mut li) };
    li.dwTime
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_right_after_our_own_is_ours_later_input_is_the_users() {
        let w = HumanWatch::manual();
        w.own_tick.store(1_000, Ordering::SeqCst);
        w.observe(1_030);
        assert_eq!(w.human_tick.load(Ordering::SeqCst), 0, "30 ms after our own injection: ours");
        w.observe(1_500);
        assert_eq!(w.human_tick.load(Ordering::SeqCst), 1_500, "later: the user's");
        w.own_tick.store(2_000, Ordering::SeqCst);
        w.observe(1_990);
        assert_eq!(w.human_tick.load(Ordering::SeqCst), 1_500, "before our own (a wrapped difference): not the user's");
    }
}
