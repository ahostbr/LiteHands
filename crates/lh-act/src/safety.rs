//! Safety (T3.6): one halt path that everything obeys.
//!
//! Shift+Esc, the spoken "stop", the tray and the control API all call
//! [`Safety::halt`]. Every action goes through [`Safety::act`], which holds
//! one lock across "am I halted? log it, do it". `halt` takes the same lock
//! to write its log line, so an action is either finished before the halt
//! line or refused after it: there is no window in between.
//!
//! A halt lasts until someone explicitly calls [`Safety::resume`].
//! Target: < 200 ms from key to the `halt` log line.

use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};

use lh_log::{Log, Stage, events};
use serde_json::json;

type Hook = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
struct HaltInfo {
    reason: String,
    at_ms: Option<i64>,
}

pub struct Safety {
    halted: AtomicBool,
    /// Held for each action and for the halt line. See the module docs.
    gate: Mutex<()>,
    info: Mutex<HaltInfo>,
    hooks: Mutex<Vec<Hook>>,
    log: Arc<Log>,
    task_id: Option<String>,
}

/// A panicked action must not take the halt path down with it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Safety {
    pub fn new(log: Arc<Log>, task_id: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            halted: AtomicBool::new(false),
            gate: Mutex::new(()),
            info: Mutex::new(HaltInfo::default()),
            hooks: Mutex::new(Vec::new()),
            log,
            task_id,
        })
    }

    /// Register a halt hook (release keys, remove indicator, silence TTS).
    /// Hooks run in registration order after the halt line is written, on
    /// the thread that called `halt`.
    pub fn add_hook(&self, hook: Hook) {
        lock(&self.hooks).push(hook);
    }

    pub fn is_halted(&self) -> bool {
        self.halted.load(Ordering::SeqCst)
    }

    /// Refuse further work once halted.
    pub fn check(&self) -> Result<(), String> {
        if self.is_halted() { Err(format!("halted: {}", lock(&self.info).reason)) } else { Ok(()) }
    }

    /// Run one action (its log line and its effect) unless halted. Keep `f`
    /// short: a halt waits for it. Anything slow belongs outside, with its
    /// own [`Safety::is_halted`] polling.
    pub fn act<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let _gate = lock(&self.gate);
        self.check()?;
        f()
    }

    /// Stop everything. Idempotent: hooks once, one log line. An error means
    /// only that the line could not be written; the halt holds either way.
    pub fn halt(&self, reason: &str) -> Result<(), String> {
        let logged = {
            let mut info = lock(&self.info);
            if self.halted.load(Ordering::SeqCst) {
                return Ok(());
            }
            *info = HaltInfo { reason: reason.to_string(), at_ms: None };
            // From here no new action starts; the gate waits out the one
            // that is running.
            self.halted.store(true, Ordering::SeqCst);
            drop(info);
            let _gate = lock(&self.gate);
            // Again, under the gate: a resume that was already inside must not
            // undo a halt that came after it.
            self.halted.store(true, Ordering::SeqCst);
            let result = self.emit(Stage::Act, events::HALT, json!({ "reason": reason }));
            lock(&self.info).at_ms = Some(lh_log::unix_now_millis());
            result
        };
        let hooks = lock(&self.hooks).clone();
        for hook in hooks {
            // One broken hook must not stop the others from running.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(reason)));
        }
        logged
    }

    /// Allow actions again after a halt. Only ever called for an explicit
    /// request by the user, and only when the halted task has ended.
    pub fn resume(&self, source: &str) -> Result<(), String> {
        let _gate = lock(&self.gate);
        if !self.halted.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        // Stage `task`, not `act`: nothing was done to the PC.
        self.emit(Stage::Task, events::RESUMED, json!({ "source": source }))
    }

    /// Wall-clock ms of the halt log line (for the < 200 ms proof).
    pub fn halted_at_ms(&self) -> Option<i64> {
        lock(&self.info).at_ms
    }

    fn emit(&self, stage: Stage, event: &str, data: serde_json::Value) -> Result<(), String> {
        match &self.task_id {
            Some(task_id) => self.log.emit_task(task_id, stage, event, data),
            None => self.log.emit(stage, event, data),
        }
        .map_err(|e| format!("{event} log: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn safety(tag: &str) -> (Arc<Log>, Arc<Safety>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("lh-act-safety-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("safety-test", &dir).unwrap());
        (log.clone(), Safety::new(log, Some("t1".into())), dir)
    }

    fn events_in(log: &Log) -> Vec<String> {
        std::fs::read_to_string(log.path())
            .unwrap()
            .lines()
            .map(|l| lh_log::parse_line(l).unwrap().event)
            .collect()
    }

    #[test]
    fn halt_runs_hooks_once_logs_once_and_refuses_after() {
        let (log, safety, dir) = safety("hooks");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let seen3 = seen.clone();
        safety.add_hook(Arc::new(move |reason| seen2.lock().unwrap().push(reason.to_string())));
        safety.add_hook(Arc::new(|_| panic!("a broken hook")));
        safety.add_hook(Arc::new(move |reason| seen3.lock().unwrap().push(format!("last:{reason}"))));

        assert!(safety.check().is_ok());
        safety.halt("shift+esc").unwrap();
        safety.halt("spoken stop").unwrap(); // idempotent

        assert_eq!(
            *seen.lock().unwrap(),
            vec!["shift+esc".to_string(), "last:shift+esc".to_string()],
            "hooks run once, in order, past a broken one"
        );
        assert!(safety.check().unwrap_err().contains("shift+esc"));
        assert_eq!(events_in(&log), vec!["halt"], "exactly one halt line");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_halt_line_is_written_before_the_hooks_run() {
        let (log, safety, dir) = safety("order");
        let log2 = log.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        safety.add_hook(Arc::new(move |_| *seen2.lock().unwrap() = events_in(&log2)));
        safety.halt("x").unwrap();
        assert_eq!(*seen.lock().unwrap(), vec!["halt"], "a slow hook cannot delay the halt line");
        let ms = safety.halted_at_ms().unwrap();
        assert!((lh_log::unix_now_millis() - ms).abs() < 5_000);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Four threads act as fast as they can while a fifth halts. Whatever
    /// the interleaving, no action line may follow the halt line.
    #[test]
    fn no_action_is_logged_after_the_halt_line() {
        for round in 0..20 {
            let (log, safety, dir) = safety(&format!("race-{round}"));
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    let (safety, log) = (safety.clone(), log.clone());
                    std::thread::spawn(move || {
                        while safety
                            .act(|| log.act_point(1, 1).map_err(|e| e.to_string()))
                            .is_ok()
                        {}
                    })
                })
                .collect();
            std::thread::sleep(std::time::Duration::from_millis(5));
            safety.halt("race").unwrap();
            for w in workers {
                w.join().unwrap();
            }
            let events = events_in(&log);
            assert_eq!(events.last().map(String::as_str), Some("halt"), "round {round}");
            assert!(events.len() > 1, "the workers were acting");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn resume_allows_actions_again_and_a_new_halt_works() {
        let (log, safety, dir) = safety("resume");
        safety.resume("nothing to resume").unwrap();
        safety.halt("first").unwrap();
        assert!(safety.act(|| Ok(())).is_err());
        safety.resume("button").unwrap();
        assert!(safety.act(|| Ok(())).is_ok());
        safety.halt("second").unwrap();
        assert!(safety.check().unwrap_err().contains("second"));
        assert_eq!(events_in(&log), vec!["halt", "resumed", "halt"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
