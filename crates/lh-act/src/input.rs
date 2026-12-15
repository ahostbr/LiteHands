//! Input (T3.3): one backend trait, two implementations.
//!
//! - [`RecordingBackend`]: pure recording — what the whole default test suite
//!   uses. It NEVER touches the OS input queue.
//! - [`SendInputBackend`]: real injection (mouse move/click/drag/scroll,
//!   Unicode typing, key chords), wrapped in [`ForegroundGuard`]. Sentinel's
//!   hard rule: real input goes only into a window the test creates itself,
//!   and the guard REFUSES when the foreground window is not the expected
//!   one. The default test suite never constructs this backend with a real
//!   guard; the one test that does proves refusal, not injection.

use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseEvent {
    Move { x: i32, y: i32 },
    Down { button: Button },
    Up { button: Button },
    Scroll { amount: i32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Mouse(MouseEvent),
    Char(char),
    /// Virtual-key chord piece: down or up.
    Key { vk: u16, down: bool },
}

impl InputEvent {
    /// Stable name for logs and test assertions.
    pub fn name(&self) -> String {
        match self {
            InputEvent::Mouse(MouseEvent::Move { .. }) => "mouse_move".into(),
            InputEvent::Mouse(MouseEvent::Down { .. }) => "mouse_down".into(),
            InputEvent::Mouse(MouseEvent::Up { .. }) => "mouse_up".into(),
            InputEvent::Mouse(MouseEvent::Scroll { .. }) => "scroll".into(),
            InputEvent::Char(_) => "char".into(),
            InputEvent::Key { down: true, .. } => "key_down".into(),
            InputEvent::Key { down: false, .. } => "key_up".into(),
        }
    }
}

pub trait InputBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn send(&self, ev: &InputEvent) -> Result<(), String>;
    /// key-up / button-up for every press still held (the halt path: a
    /// released-on-halt guarantee the verification test checks).
    fn release_held(&self) -> Result<(), String>;
    /// Human-readable description of what is still held.
    fn held(&self) -> Vec<String>;
}

// ---------------------------------------------------------------------------
// Recording backend (tests)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct RecordingBackend {
    events: Mutex<Vec<InputEvent>>,
    held: Mutex<Vec<InputEvent>>,
}

impl RecordingBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn recorded(&self) -> Vec<InputEvent> {
        self.events.lock().unwrap().clone()
    }

    pub fn names(&self) -> Vec<String> {
        self.events.lock().unwrap().iter().map(|e| e.name()).collect()
    }

    fn track_held(&self, ev: &InputEvent) {
        let mut held = self.held.lock().unwrap();
        match ev {
            InputEvent::Mouse(MouseEvent::Down { button }) => {
                held.retain(|h| h != ev);
                held.push(InputEvent::Mouse(MouseEvent::Down { button: *button }));
            }
            InputEvent::Mouse(MouseEvent::Up { button }) => {
                held.retain(|h| *h != InputEvent::Mouse(MouseEvent::Down { button: *button }));
            }
            InputEvent::Key { vk, down: true } => {
                held.retain(|h| *h != InputEvent::Key { vk: *vk, down: true });
                held.push(InputEvent::Key { vk: *vk, down: true });
            }
            InputEvent::Key { vk, down: false } => {
                held.retain(|h| *h != InputEvent::Key { vk: *vk, down: true });
            }
            _ => {}
        }
    }
}

impl InputBackend for RecordingBackend {
    fn name(&self) -> &'static str {
        "recording"
    }

    fn send(&self, ev: &InputEvent) -> Result<(), String> {
        self.events.lock().unwrap().push(ev.clone());
        self.track_held(ev);
        Ok(())
    }

    fn release_held(&self) -> Result<(), String> {
        let held = self.held.lock().unwrap().clone();
        for ev in held {
            let up = match ev {
                InputEvent::Mouse(MouseEvent::Down { button }) => InputEvent::Mouse(MouseEvent::Up { button }),
                InputEvent::Key { vk, .. } => InputEvent::Key { vk, down: false },
                other => other,
            };
            self.events.lock().unwrap().push(up);
        }
        self.held.lock().unwrap().clear();
        Ok(())
    }

    fn held(&self) -> Vec<String> {
        self.held.lock().unwrap().iter().map(|e| e.name()).collect()
    }
}

// ---------------------------------------------------------------------------
// Foreground guard
// ---------------------------------------------------------------------------

/// Refuse injection unless the foreground window is the expected one. The
/// query is injectable so the refusal logic is testable without touching the
/// desktop; production wiring passes the real GetForegroundWindow query.
pub struct ForegroundGuard {
    pub query: Box<dyn Fn() -> isize + Send + Sync>,
    pub expected: isize,
}

impl ForegroundGuard {
    pub fn new(query: Box<dyn Fn() -> isize + Send + Sync>, expected: isize) -> Self {
        Self { query, expected }
    }

    pub fn check(&self) -> Result<(), String> {
        let foreground = (self.query)();
        if foreground == self.expected {
            Ok(())
        } else {
            Err(format!(
                "foreground window {foreground} is not the expected {}; refusing input",
                self.expected
            ))
        }
    }
}

/// Wraps any backend so every injection first passes [`ForegroundGuard::check`].
pub struct GuardedBackend<B> {
    pub inner: B,
    pub guard: ForegroundGuard,
}

impl<B: InputBackend> InputBackend for GuardedBackend<B> {
    fn name(&self) -> &'static str {
        "guarded"
    }
    fn send(&self, ev: &InputEvent) -> Result<(), String> {
        self.guard.check()?;
        self.inner.send(ev)
    }
    fn release_held(&self) -> Result<(), String> {
        self.inner.release_held()
    }
    fn held(&self) -> Vec<String> {
        self.inner.held()
    }
}

// ---------------------------------------------------------------------------
// Real injection (windows only)
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub struct SendInputBackend {
    guard: Option<ForegroundGuard>,
    held: Mutex<Vec<InputEvent>>,
    /// Virtual-desktop bounds for MOUSEEVENTF_ABSOLUTE normalization.
    bounds: (i32, i32, i32, i32),
}

#[cfg(windows)]
fn desktop_bounds() -> Result<(i32, i32, i32, i32), String> {
    let layout = lh_perceive::capture::enumerate()?;
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for m in layout.monitors() {
        min_x = min_x.min(m.left);
        min_y = min_y.min(m.top);
        max_x = max_x.max(m.left + m.width as i32);
        max_y = max_y.max(m.top + m.height as i32);
    }
    Ok((min_x, min_y, max_x, max_y))
}

#[cfg(windows)]
impl SendInputBackend {
    pub fn new(guard: Option<ForegroundGuard>) -> Result<Self, String> {
        Ok(Self { guard, held: Mutex::new(Vec::new()), bounds: desktop_bounds()? })
    }

    fn normalize(&self, x: i32, y: i32) -> (u32, u32) {
        let (min_x, min_y, max_x, max_y) = self.bounds;
        let nx = ((x - min_x) as u32 * 65_535) / (max_x - min_x) as u32;
        let ny = ((y - min_y) as u32 * 65_535) / (max_y - min_y) as u32;
        (nx.min(65_535), ny.min(65_535))
    }
}


/// Build the INPUT structs and push them through SendInput. No guard, no
/// held tracking: the pure dispatch core both `send` and `release_held` use.
#[cfg(windows)]
impl SendInputBackend {
    fn dispatch(&self, ev: &InputEvent) -> Result<(), String> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, KEYBDINPUT, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
            MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
            MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
        };
        let mut inputs: Vec<INPUT> = Vec::new();
        // Macros, not closures: two closures would each hold &mut inputs.
        macro_rules! push_mouse {
            ($mi:expr) => {{
                let mut inp: INPUT = unsafe { std::mem::zeroed() };
                inp.r#type = 0;
                inp.Anonymous.mi = $mi;
                inputs.push(inp);
            }};
        }
        macro_rules! push_key {
            ($ki:expr) => {{
                let mut inp: INPUT = unsafe { std::mem::zeroed() };
                inp.r#type = 1;
                inp.Anonymous.ki = $ki;
                inputs.push(inp);
            }};
        }
        match ev {
            InputEvent::Mouse(MouseEvent::Move { x, y }) => {
                let (nx, ny) = self.normalize(*x, *y);
                push_mouse!(MOUSEINPUT {
                    dx: nx as i32,
                    dy: ny as i32,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                    time: 0,
                    dwExtraInfo: crate::kbhook::INJECT_TAG,
                });
            }
            InputEvent::Mouse(MouseEvent::Down { button }) => {
                let flag = match button {
                    Button::Left => MOUSEEVENTF_LEFTDOWN,
                    Button::Right => MOUSEEVENTF_RIGHTDOWN,
                    Button::Middle => MOUSEEVENTF_MIDDLEDOWN,
                };
                push_mouse!(MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flag, time: 0, dwExtraInfo: crate::kbhook::INJECT_TAG });
            }
            InputEvent::Mouse(MouseEvent::Up { button }) => {
                let flag = match button {
                    Button::Left => MOUSEEVENTF_LEFTUP,
                    Button::Right => MOUSEEVENTF_RIGHTUP,
                    Button::Middle => MOUSEEVENTF_MIDDLEUP,
                };
                push_mouse!(MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flag, time: 0, dwExtraInfo: crate::kbhook::INJECT_TAG });
            }
            InputEvent::Mouse(MouseEvent::Scroll { amount }) => {
                push_mouse!(MOUSEINPUT {
                    dx: 0, dy: 0, mouseData: *amount as u32, dwFlags: MOUSEEVENTF_WHEEL, time: 0, dwExtraInfo: crate::kbhook::INJECT_TAG,
                });
            }
            InputEvent::Char(c) => {
                // Unicode chord: one down + one up KEYEVENTF_UNICODE event.
                push_key!(KEYBDINPUT { wVk: 0, wScan: *c as u16, dwFlags: 4, time: 0, dwExtraInfo: crate::kbhook::INJECT_TAG });
                push_key!(KEYBDINPUT { wVk: 0, wScan: *c as u16, dwFlags: 4 | 2, time: 0, dwExtraInfo: crate::kbhook::INJECT_TAG });
            }
            InputEvent::Key { vk, down } => {
                push_key!(KEYBDINPUT { wVk: *vk, wScan: 0, dwFlags: if *down { 0 } else { 2 }, time: 0, dwExtraInfo: crate::kbhook::INJECT_TAG });
            }
        }
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent as usize != inputs.len() {
            return Err(format!("SendInput accepted {sent} of {} events", inputs.len()));
        }
        Ok(())
    }

    fn track_held(&self, ev: &InputEvent) {
        let mut held = self.held.lock().unwrap();
        match ev {
            InputEvent::Mouse(MouseEvent::Down { button }) => {
                held.retain(|h| *h != InputEvent::Mouse(MouseEvent::Down { button: *button }));
                held.push(InputEvent::Mouse(MouseEvent::Down { button: *button }));
            }
            InputEvent::Mouse(MouseEvent::Up { button }) => {
                held.retain(|h| *h != InputEvent::Mouse(MouseEvent::Down { button: *button }));
            }
            InputEvent::Key { vk, down: true } => {
                held.retain(|h| *h != InputEvent::Key { vk: *vk, down: true });
                held.push(InputEvent::Key { vk: *vk, down: true });
            }
            InputEvent::Key { vk, down: false } => {
                held.retain(|h| *h != InputEvent::Key { vk: *vk, down: true });
            }
            _ => {}
        }
    }
}

#[cfg(windows)]
impl InputBackend for SendInputBackend {
    fn name(&self) -> &'static str {
        "sendinput"
    }

    fn send(&self, ev: &InputEvent) -> Result<(), String> {
        // The guard is checked BEFORE anything touches the input queue.
        if let Some(guard) = &self.guard {
            guard.check()?;
        }
        self.dispatch(ev)?;
        self.track_held(ev);
        Ok(())
    }

    fn release_held(&self) -> Result<(), String> {
        // Bypasses the guard on purpose: putting input back to neutral is
        // always allowed, even when focus moved away after a halt.
        let held = self.held.lock().unwrap().clone();
        for ev in held {
            let up = match ev {
                InputEvent::Mouse(MouseEvent::Down { button }) => InputEvent::Mouse(MouseEvent::Up { button }),
                InputEvent::Key { vk, .. } => InputEvent::Key { vk, down: false },
                other => other,
            };
            self.dispatch(&up)?;
        }
        self.held.lock().unwrap().clear();
        Ok(())
    }

    fn held(&self) -> Vec<String> {
        self.held.lock().unwrap().iter().map(|e| e.name()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_log::Log;
    use std::sync::Arc;

    fn temp_log(tag: &str) -> (std::path::PathBuf, Arc<Log>) {
        let dir = std::env::temp_dir().join(format!("lh-act-input-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("input-test", &dir).unwrap());
        (dir, log)
    }

    /// The sub-plan verification test: halt() releases a held key — every
    /// key-down / button-down still held gets its key-up / button-up.
    /// RecordingBackend only: nothing here touches the OS input queue.
    #[test]
    fn halt_releases_every_held_press() {
        let (dir, log) = temp_log("halt-release");
        let backend = Arc::new(RecordingBackend::new());
        let safety = crate::safety::Safety::new(log, Some("t-input".into()));

        // Hold: two keys and two buttons, plus a char (not held) and a move.
        backend.send(&InputEvent::Key { vk: 0x41, down: true }).unwrap(); // 'A'
        backend.send(&InputEvent::Mouse(MouseEvent::Down { button: Button::Left })).unwrap();
        backend.send(&InputEvent::Key { vk: 0x10, down: true }).unwrap(); // Shift
        backend.send(&InputEvent::Mouse(MouseEvent::Down { button: Button::Right })).unwrap();
        backend.send(&InputEvent::Char('x')).unwrap();
        backend.send(&InputEvent::Mouse(MouseEvent::Move { x: 10, y: 20 })).unwrap();
        assert_eq!(
            backend.held(),
            vec!["key_down", "mouse_down", "key_down", "mouse_down"],
            "four presses tracked as held"
        );

        // The halt path: release hook wired exactly like panic_probe does.
        let release_backend = backend.clone();
        safety.add_hook(Arc::new(move |_| {
            let _ = release_backend.release_held();
        }));
        safety.halt("shift+esc").unwrap();

        let names = backend.names();
        assert_eq!(
            &names[names.len() - 4..],
            ["key_up", "mouse_up", "key_up", "mouse_up"],
            "halt sent key-up/button-up for every held press, in order"
        );
        assert!(backend.held().is_empty(), "nothing held after halt");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// release_held with nothing held is a no-op: no phantom key-ups.
    #[test]
    fn release_held_noop_when_nothing_held() {
        let backend = RecordingBackend::new();
        backend.send(&InputEvent::Key { vk: 0x41, down: true }).unwrap();
        backend.send(&InputEvent::Key { vk: 0x41, down: false }).unwrap(); // released normally
        let before = backend.recorded().len();
        backend.release_held().unwrap();
        assert_eq!(backend.recorded().len(), before, "no phantom releases");
        assert!(backend.held().is_empty());
    }

    /// The guard proves REFUSAL, not injection: a mismatched foreground
    /// window stops the event before the backend ever sees it. The query is
    /// injected, so this test never reads the real desktop.
    #[test]
    fn guard_refuses_injection_when_foreground_differs() {
        let inner = RecordingBackend::new();
        let guarded = GuardedBackend {
            inner,
            guard: ForegroundGuard::new(Box::new(|| 1234), 9999),
        };
        let err = guarded.send(&InputEvent::Key { vk: 0x41, down: true }).unwrap_err();
        assert!(err.contains("refusing input"), "error says refusal: {err}");
        assert!(guarded.inner.recorded().is_empty(), "backend saw nothing");
        assert!(guarded.held().is_empty());

        // Matching foreground: the event passes through.
        let inner2 = RecordingBackend::new();
        let guarded2 = GuardedBackend {
            inner: inner2,
            guard: ForegroundGuard::new(Box::new(|| 9999), 9999),
        };
        guarded2.send(&InputEvent::Mouse(MouseEvent::Move { x: 1, y: 2 })).unwrap();
        assert_eq!(guarded2.inner.names(), vec!["mouse_move"]);
    }
}
