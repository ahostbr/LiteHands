//! Actions (T3.3) + the ONE Auto/Confirm toggle (T3.5).
//!
//! Every action logs its `act` line BEFORE touching the backend, checks the
//! [`Safety`](crate::safety::Safety) halt flag, and — in Confirm mode — draws
//! the action on the overlay, logs `act/confirm_wait`, and blocks until a
//! "yes" arrives (voice or chat) or a halt drops it.

use std::{
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use lh_log::{Log, Stage, events};
use serde_json::json;

use crate::{
    input::{Button, InputBackend, InputEvent, MouseEvent},
    safety::Safety,
};

/// The one toggle (D6): Auto injects immediately; Confirm draws, waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Confirm,
}

pub struct ActionRunner {
    backend: Arc<dyn InputBackend>,
    safety: Arc<Safety>,
    log: Arc<Log>,
    task_id: Option<String>,
    mode: Mutex<Mode>,
    confirm_tx: mpsc::SyncSender<bool>,
    confirm_rx: Mutex<mpsc::Receiver<bool>>,
}

impl ActionRunner {
    pub fn new(
        backend: Arc<dyn InputBackend>,
        safety: Arc<Safety>,
        log: Arc<Log>,
        task_id: Option<String>,
        mode: Mode,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::sync_channel::<bool>(1);
        Arc::new(Self {
            backend,
            safety,
            log,
            task_id,
            mode: Mutex::new(mode),
            confirm_tx: tx,
            confirm_rx: Mutex::new(rx),
        })
    }

    pub fn mode(&self) -> Mode {
        *self.mode.lock().unwrap()
    }

    pub fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    /// The "yes" side of Confirm: voice (WS4) or Enter in chat (WS5) calls
    /// this; a queued Confirm action proceeds.
    pub fn confirm(&self) {
        let _ = self.confirm_tx.try_send(true);
    }

    /// The "wait" side, public for the agent loop (T5.1): tools that are not
    /// input actions (run_command, open_app, open_url, write_file) gate on
    /// Confirm through this — log confirm_wait, block until yes or halt.
    pub fn wait_for_confirm(&self) -> Result<(), String> {
        if self.mode() == Mode::Confirm {
            self.confirm_wait()
        } else {
            self.safety.check()?;
            Ok(())
        }
    }

    fn log_act(&self, event: &str, data: serde_json::Value) -> Result<(), String> {
        let result = match &self.task_id {
            Some(task_id) => self.log.emit_task(task_id, Stage::Act, event, data),
            None => self.log.emit(Stage::Act, event, data),
        };
        result.map_err(|e| format!("log {event}: {e}"))
    }

    /// Confirm gate: log confirm_wait, then block until confirm or halt.
    fn confirm_wait(&self) -> Result<(), String> {
        self.log_act(events::CONFIRM_WAIT, json!({}))?;
        loop {
            self.safety.check()?;
            let rx = self.confirm_rx.lock().unwrap();
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(true) => return Ok(()),
                Ok(false) => return Err("confirm declined".to_string()),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("confirm channel closed".to_string()),
            }
        }
    }

    fn inject(&self, ev: InputEvent) -> Result<(), String> {
        self.backend.send(&ev)
    }

    /// Confirm mode waits for a yes; Auto passes straight through.
    fn approve(&self) -> Result<(), String> {
        if self.mode() == Mode::Confirm { self.confirm_wait() } else { Ok(()) }
    }

    pub fn point(&self, x: i32, y: i32) -> Result<(), String> {
        // Every action logs FIRST, then injects (T3.3), both inside
        // `Safety::act` so a halt cannot land between the two.
        self.safety.act(|| {
            self.log_act(events::POINT, json!({ "x": x, "y": y }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Move { x, y }))
        })
    }

    pub fn click(&self, x: i32, y: i32, button: Button) -> Result<(), String> {
        self.approve()?;
        self.safety.act(|| {
            self.log_act(events::CLICK, json!({ "x": x, "y": y, "button": format!("{button:?}") }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Move { x, y }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Down { button }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Up { button }))
        })
    }

    pub fn type_text(&self, text: &str) -> Result<(), String> {
        self.approve()?;
        self.safety.act(|| self.log_act(events::TYPE, json!({ "text": text })))?;
        // One gate per character: a halt stops the rest of a long text.
        for c in text.chars() {
            self.safety.act(|| self.inject(InputEvent::Char(c)))?;
        }
        Ok(())
    }

    pub fn scroll(&self, amount: i32) -> Result<(), String> {
        self.approve()?;
        self.safety.act(|| {
            self.log_act(events::SCROLL, json!({ "amount": amount }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Scroll { amount }))
        })
    }

    /// Key chord: pressed together in order, released in reverse.
    pub fn chord(&self, vks: &[u16]) -> Result<(), String> {
        self.approve()?;
        self.safety.act(|| {
            self.log_act(events::KEY, json!({ "vks": vks }))?;
            let pressed: Result<(), String> =
                vks.iter().try_for_each(|vk| self.inject(InputEvent::Key { vk: *vk, down: true }));
            if let Err(e) = pressed {
                // Never leave Ctrl or Alt stuck down after a half chord.
                let _ = self.backend.release_held();
                return Err(e);
            }
            vks.iter().rev().try_for_each(|vk| self.inject(InputEvent::Key { vk: *vk, down: false }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::RecordingBackend;

    fn runner(tag: &str, mode: Mode) -> (Arc<ActionRunner>, Arc<RecordingBackend>, Arc<Log>) {
        let dir = std::env::temp_dir().join(format!("lh-act-actions-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("actions-test", &dir).unwrap());
        let backend = Arc::new(RecordingBackend::new());
        let safety = Safety::new(log.clone(), Some("t1".into()));
        let runner = ActionRunner::new(backend.clone(), safety, log.clone(), Some("t1".into()), mode);
        (runner, backend, log)
    }

    #[test]
    fn auto_mode_injects_and_logs_in_order() {
        let (runner, backend, log) = runner("auto", Mode::Auto);
        runner.point(100, 200).unwrap();
        runner.click(100, 200, Button::Left).unwrap();
        runner.type_text("hi").unwrap();
        assert_eq!(
            backend.names(),
            vec!["mouse_move", "mouse_move", "mouse_down", "mouse_up", "char", "char"]
        );
        let text = std::fs::read_to_string(log.path()).unwrap();
        for event in ["point", "click", "type"] {
            assert!(text.contains(&format!("\"{event}\"")), "missing {event} line");
        }
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-auto"));
    }

    #[test]
    fn confirm_mode_waits_then_proceeds_after_yes() {
        let (runner, backend, log) = runner("confirm", Mode::Confirm);
        let runner2 = runner.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            runner2.confirm();
        });
        runner.click(10, 20, Button::Left).unwrap();
        assert_eq!(backend.names(), vec!["mouse_move", "mouse_down", "mouse_up"]);
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("confirm_wait"), "confirm_wait logged");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-confirm"));
    }

    #[test]
    fn halt_drops_a_queued_confirm_wait() {
        let dir = std::env::temp_dir().join("lh-act-actions3");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("actions-test3", &dir).unwrap());
        let backend = Arc::new(RecordingBackend::new());
        let safety = Safety::new(log.clone(), None);
        let runner = ActionRunner::new(backend.clone(), safety.clone(), log, None, Mode::Confirm);
        // Confirm mode with no "yes" coming: the wait blocks...
        let runner2 = runner.clone();
        let handle = std::thread::spawn(move || runner2.click(1, 2, Button::Left));
        std::thread::sleep(Duration::from_millis(100));
        // ...until halt drops it: the queued action dies, nothing injected.
        safety.halt("shift+esc").unwrap();
        let err = handle.join().unwrap().unwrap_err();
        assert!(err.contains("halted"), "{err}");
        assert!(backend.recorded().is_empty(), "halt dropped the queued click");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn halted_safety_refuses_every_action() {
        let dir = std::env::temp_dir().join("lh-act-actions2");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("actions-test2", &dir).unwrap());
        let backend = Arc::new(RecordingBackend::new());
        let safety = Safety::new(log.clone(), None);
        let runner = ActionRunner::new(backend.clone(), safety.clone(), log, None, Mode::Auto);
        safety.halt("shift+esc").unwrap();
        assert!(runner.point(1, 1).is_err());
        assert!(runner.click(1, 1, Button::Left).is_err());
        assert!(runner.type_text("x").is_err());
        assert!(backend.recorded().is_empty(), "no injection after halt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A backend that halts while the third character is being typed.
    struct HaltOnThird {
        inner: RecordingBackend,
        safety: std::sync::OnceLock<Arc<Safety>>,
    }

    impl InputBackend for HaltOnThird {
        fn name(&self) -> &'static str {
            "halt-on-third"
        }
        fn send(&self, ev: &InputEvent) -> Result<(), String> {
            self.inner.send(ev)?;
            if self.inner.recorded().len() == 3 {
                // Another thread, as the panic key would be: it has to wait
                // for the gate this action holds.
                let safety = self.safety.get().unwrap().clone();
                std::thread::spawn(move || safety.halt("mid-typing"));
                let safety = self.safety.get().unwrap();
                while !safety.is_halted() {
                    std::thread::yield_now();
                }
            }
            Ok(())
        }
        fn release_held(&self) -> Result<(), String> {
            self.inner.release_held()
        }
        fn held(&self) -> Vec<String> {
            self.inner.held()
        }
    }

    #[test]
    fn halt_stops_the_rest_of_a_long_text() {
        let dir = std::env::temp_dir().join("lh-act-actions-midtype");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("midtype", &dir).unwrap());
        let safety = Safety::new(log.clone(), None);
        let backend = Arc::new(HaltOnThird {
            inner: RecordingBackend::new(),
            safety: std::sync::OnceLock::new(),
        });
        let _ = backend.safety.set(safety.clone());
        let runner = ActionRunner::new(backend.clone(), safety, log, None, Mode::Auto);
        let err = runner.type_text("a long sentence").unwrap_err();
        assert!(err.contains("halted"), "{err}");
        assert_eq!(backend.inner.recorded().len(), 3, "nothing typed after the halt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chord_holds_its_keys_together_and_scroll_and_key_are_logged() {
        let (runner, backend, log) = runner("chord", Mode::Auto);
        runner.chord(&[0x11, 0x53]).unwrap(); // Ctrl+S
        runner.scroll(-3).unwrap();
        assert_eq!(
            backend.recorded(),
            vec![
                InputEvent::Key { vk: 0x11, down: true },
                InputEvent::Key { vk: 0x53, down: true },
                InputEvent::Key { vk: 0x53, down: false },
                InputEvent::Key { vk: 0x11, down: false },
                InputEvent::Mouse(MouseEvent::Scroll { amount: -3 }),
            ]
        );
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("\"key\"") && text.contains("\"scroll\""), "{text}");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-chord"));
    }
}