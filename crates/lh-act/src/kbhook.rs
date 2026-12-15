//! The one global keyboard hook, shared by the panic key and push-to-talk.
//!
//! A `WH_KEYBOARD_LL` hook is called on the thread that installed it, and
//! only while that thread pumps messages, so it gets a thread of its own. The
//! hook procedure does nothing but decode the keystroke and post it to a
//! channel: Windows silently removes a low-level hook that answers too
//! slowly, and losing the panic key that way would be invisible. A second
//! thread runs the observers, where slow work (a halt, a log write) is safe.
//!
//! The hook OBSERVES only: every keystroke continues to the focused app.
//!
//! Known limit: Windows does not deliver keystrokes aimed at an elevated
//! window to a hook in a process that is not elevated.

/// Marks every event LiteHands injects (`dwExtraInfo`), so its own typing can
/// never press its own panic key or push-to-talk key. Input injected by other
/// software (remote desktop, macro keyboards) still counts as the user.
pub const INJECT_TAG: usize = 0x4C48_4E44;

pub const VK_ESCAPE: u32 = 0x1B;

/// One keystroke as the low-level hook reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    /// Low-level hooks report the SIDED codes: 0xA0/0xA1 for left/right
    /// Shift, 0xA2/0xA3 for left/right Ctrl. Never the generic 0x10/0x11,
    /// except from software that injects those.
    pub vk: u32,
    pub extended: bool,
    pub down: bool,
}

impl KeyEvent {
    /// Decode the raw hook arguments. `None` for a message that is not a key
    /// transition, and for LiteHands' own injected input.
    pub fn decode(msg: u32, vk: u32, flags: u32, extra_info: usize) -> Option<KeyEvent> {
        const WM_KEYDOWN: u32 = 0x0100;
        const WM_KEYUP: u32 = 0x0101;
        const WM_SYSKEYDOWN: u32 = 0x0104;
        const WM_SYSKEYUP: u32 = 0x0105;
        /// Bit 0 of `KBDLLHOOKSTRUCT.flags` (not the 0x100 of `lParam`).
        const LLKHF_EXTENDED: u32 = 0x01;

        if extra_info == INJECT_TAG {
            return None;
        }
        let down = match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return None,
        };
        Some(KeyEvent { vk, extended: flags & LLKHF_EXTENDED != 0, down })
    }

    pub fn is_shift(&self) -> bool {
        matches!(self.vk, 0x10 | 0xA0 | 0xA1)
    }
}

#[cfg(windows)]
pub use imp::{subscribe, unsubscribe};

#[cfg(windows)]
mod imp {
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, PeekMessageW,
        PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_QUIT,
    };

    use super::KeyEvent;

    type Observer = Arc<dyn Fn(&KeyEvent) + Send + Sync>;

    struct Running {
        thread_id: u32,
        hook_thread: JoinHandle<()>,
        worker: JoinHandle<()>,
    }

    /// Guards start/stop. Never held by the hook or worker threads.
    static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
    static OBSERVERS: Mutex<Vec<(&'static str, Observer)>> = Mutex::new(Vec::new());
    static KEYS: OnceLock<Mutex<Option<Sender<KeyEvent>>>> = OnceLock::new();

    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn keys() -> &'static Mutex<Option<Sender<KeyEvent>>> {
        KEYS.get_or_init(|| Mutex::new(None))
    }

    unsafe extern "system" fn hook_proc(code: i32, wparam: usize, lparam: isize) -> isize {
        if code == HC_ACTION as i32 {
            let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            if let Some(key) = KeyEvent::decode(wparam as u32, kb.vkCode, kb.flags, kb.dwExtraInfo) {
                if let Some(tx) = lock(keys()).as_ref() {
                    let _ = tx.send(key);
                }
            }
        }
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    fn run_observers(rx: Receiver<KeyEvent>) {
        while let Ok(key) = rx.recv() {
            let observers: Vec<Observer> = lock(&OBSERVERS).iter().map(|(_, o)| o.clone()).collect();
            for observer in observers {
                observer(&key);
            }
        }
    }

    fn start() -> Result<Running, String> {
        let (key_tx, key_rx) = channel();
        *lock(keys()) = Some(key_tx);
        let worker = std::thread::Builder::new()
            .name("lh-keys".into())
            .spawn(move || run_observers(key_rx))
            .map_err(|e| format!("key worker thread: {e}"))?;

        let (ready_tx, ready_rx) = channel::<Result<u32, String>>();
        let hook_thread = std::thread::Builder::new()
            .name("lh-keyboard-hook".into())
            .spawn(move || {
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // Creates this thread's message queue, so the WM_QUIT that
                // stops it cannot be posted into nothing.
                unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) };
                let hook =
                    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), std::ptr::null_mut(), 0) };
                if hook.is_null() {
                    let err = std::io::Error::last_os_error();
                    let _ = ready_tx.send(Err(format!("SetWindowsHookExW(WH_KEYBOARD_LL): {err}")));
                    return;
                }
                let _ = ready_tx.send(Ok(unsafe { GetCurrentThreadId() }));
                while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {}
                unsafe { UnhookWindowsHookEx(hook) };
            })
            .map_err(|e| format!("keyboard hook thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(thread_id)) => Ok(Running { thread_id, hook_thread, worker }),
            Ok(Err(e)) => {
                *lock(keys()) = None;
                Err(e)
            }
            Err(_) => {
                *lock(keys()) = None;
                Err("keyboard hook thread did not install in time".to_string())
            }
        }
    }

    /// Add (or replace) the observer called `name`, installing the hook if it
    /// is not running yet. Returns once the hook is really installed.
    pub fn subscribe(name: &'static str, observer: Observer) -> Result<(), String> {
        let mut running = lock(&RUNNING);
        {
            let mut observers = lock(&OBSERVERS);
            observers.retain(|(n, _)| *n != name);
            observers.push((name, observer));
        }
        if running.is_none() {
            match start() {
                Ok(r) => *running = Some(r),
                Err(e) => {
                    lock(&OBSERVERS).retain(|(n, _)| *n != name);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Remove an observer; the last one out removes the hook. Must not be
    /// called from inside an observer (it joins the observer thread).
    pub fn unsubscribe(name: &str) {
        let mut running = lock(&RUNNING);
        let empty = {
            let mut observers = lock(&OBSERVERS);
            observers.retain(|(n, _)| *n != name);
            observers.is_empty()
        };
        if !empty {
            return;
        }
        if let Some(r) = running.take() {
            unsafe { PostThreadMessageW(r.thread_id, WM_QUIT, 0, 0) };
            let _ = r.hook_thread.join();
            *lock(keys()) = None; // ends the worker's recv loop
            let _ = r.worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_reads_the_low_level_flag_layout() {
        // Right-Ctrl as the hook reports it: VK_RCONTROL, LLKHF_EXTENDED = 1.
        let key = KeyEvent::decode(0x0100, 0xA3, 0x01, 0).unwrap();
        assert_eq!(key, KeyEvent { vk: 0xA3, extended: true, down: true });
        // LLKHF_UP (0x80) is not the extended bit.
        let key = KeyEvent::decode(0x0101, 0xA2, 0x80, 0).unwrap();
        assert_eq!(key, KeyEvent { vk: 0xA2, extended: false, down: false });
        // WM_SYSKEY* are key transitions too; a mouse message is not.
        assert!(KeyEvent::decode(0x0104, 0x41, 0, 0).unwrap().down);
        assert!(KeyEvent::decode(0x0201, 0x41, 0, 0).is_none());
    }

    #[test]
    fn own_injected_input_is_invisible_but_other_software_is_not() {
        const LLKHF_INJECTED: u32 = 0x10;
        assert!(KeyEvent::decode(0x0100, VK_ESCAPE, LLKHF_INJECTED, INJECT_TAG).is_none());
        assert!(KeyEvent::decode(0x0100, VK_ESCAPE, LLKHF_INJECTED, 0).is_some());
    }

    /// Installs the real hook, so it only runs when asked for: a hook in a
    /// test process sees the user's keystrokes while it is up.
    #[test]
    #[cfg(windows)]
    fn install_and_remove_gated() {
        if std::env::var("LITEACT_HOTKEY_TEST").is_err() {
            eprintln!("keyboard hook install skipped (set LITEACT_HOTKEY_TEST=1 to run it)");
            return;
        }
        use std::sync::Arc;
        subscribe("test-a", Arc::new(|_| {})).expect("hook installs");
        subscribe("test-b", Arc::new(|_| {})).expect("second observer shares it");
        unsubscribe("test-a");
        unsubscribe("test-b");
        // It can come back after the last observer left.
        subscribe("test-a", Arc::new(|_| {})).expect("hook reinstalls");
        unsubscribe("test-a");
    }
}
