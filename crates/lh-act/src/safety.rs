//! Safety (T3.6): one halt path that everything obeys.
//!
//! Shift+Esc (global hook) and WS4's spoken "stop" both call [`Safety::halt`].
//! `halt` is idempotent, runs the registered hooks (cancel the model turn via
//! WS0, release held keys/buttons, drop the indicator, TTS "Stopped"), logs
//! `act/halt`, and makes [`Safety::check`] refuse every further action.
//! Target: < 200 ms from key to the `halt` log line.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use lh_log::{Log, Stage, events};
use serde_json::json;

type Hook = Arc<dyn Fn(&str) + Send + Sync>;

pub struct Safety {
    halted: AtomicBool,
    reason: std::sync::Mutex<Option<String>>,
    halted_at_ms: std::sync::Mutex<Option<i64>>,
    hooks: std::sync::Mutex<Vec<Hook>>,
    log: Arc<Log>,
    task_id: Option<String>,
}

impl Safety {
    pub fn new(log: Arc<Log>, task_id: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            halted: AtomicBool::new(false),
            reason: std::sync::Mutex::new(None),
            halted_at_ms: std::sync::Mutex::new(None),
            hooks: std::sync::Mutex::new(Vec::new()),
            log,
            task_id,
        })
    }

    /// Register a halt hook (cancel turn, release keys, remove indicator,
    /// TTS). Hooks run in registration order; a panicking hook is not our
    /// problem to catch — halt must not silently skip the rest, so hooks are
    /// expected to be infallible.
    pub fn add_hook(&self, hook: Hook) {
        self.hooks.lock().unwrap().push(hook);
    }

    pub fn is_halted(&self) -> bool {
        self.halted.load(Ordering::SeqCst)
    }

    /// Refuse further actions once halted.
    pub fn check(&self) -> Result<(), String> {
        if self.is_halted() {
            let reason = self.reason.lock().unwrap().clone().unwrap_or_default();
            Err(format!("halted: {reason}"))
        } else {
            Ok(())
        }
    }

    /// Idempotent halt: hooks once, log once. Returns Err only if logging
    /// fails (the flag is already set either way — a halt that cannot be
    /// logged must still halt).
    pub fn halt(&self, reason: &str) -> Result<(), String> {
        if self.halted.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let reason = reason.to_string();
        *self.reason.lock().unwrap() = Some(reason.clone());
        *self.halted_at_ms.lock().unwrap() = Some(lh_log::unix_now_millis());
        for hook in self.hooks.lock().unwrap().iter() {
            hook(&reason);
        }
        let data = json!({ "reason": reason });
        let result = match &self.task_id {
            Some(task_id) => self.log.emit_task(task_id, Stage::Act, events::HALT, data),
            None => self.log.emit(Stage::Act, events::HALT, data),
        };
        result.map_err(|e| format!("halt log: {e}"))
    }

    /// Wall-clock ms of the halt log line (for the < 200 ms proof).
    pub fn halted_at_ms(&self) -> Option<i64> {
        *self.halted_at_ms.lock().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn safety(tag: &str) -> (Arc<Log>, Arc<Safety>) {
        let dir = std::env::temp_dir().join(format!("lh-act-safety-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("safety-test", &dir).unwrap());
        (log.clone(), Safety::new(log, Some("t1".into())))
    }

    #[test]
    fn halt_runs_hooks_once_logs_once_and_refuses_after() {
        let (log, safety) = safety("hooks");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let seen3 = seen.clone();
        safety.add_hook(Arc::new(move |reason| seen2.lock().unwrap().push(reason.to_string())));
        safety.add_hook(Arc::new(move |reason| seen3.lock().unwrap().push(format!("second:{reason}"))));

        assert!(safety.check().is_ok());
        safety.halt("shift+esc").unwrap();
        safety.halt("spoken stop").unwrap(); // idempotent

        assert!(safety.is_halted());
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["shift+esc".to_string(), "second:shift+esc".to_string()],
            "hooks run once, in order"
        );
        assert!(safety.check().is_err());

        let text = std::fs::read_to_string(log.path()).unwrap();
        let halts = text.lines().filter(|l| l.contains("\"halt\"")).count();
        assert_eq!(halts, 1, "exactly one halt line");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-safety-hooks"));
    }

    #[test]
    fn halted_at_is_recorded() {
        let (_log, safety) = safety("at");
        assert!(safety.halted_at_ms().is_none());
        safety.halt("x").unwrap();
        let ms = safety.halted_at_ms().unwrap();
        assert!((lh_log::unix_now_millis() - ms).abs() < 5_000);
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-safety-at"));
    }
}