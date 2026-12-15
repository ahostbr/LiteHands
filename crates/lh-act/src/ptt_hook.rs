//! The PTT low-level keyboard hook adapter (WS5, deferred from WS4).
//!
//! WS4's [`lh_voice modes`] match `(vk, extended)` pairs purely; the real
//! hook lives here. A `WH_KEYBOARD_LL` hook OBSERVES only (it never swallows
//! or injects — holding Ctrl must still reach whatever app has focus): a
//! matching keydown sets the held flag, a matching keyup clears it. The app
//! hands the flag to the voice session as its `ptt_held` closure.
//!
//! The hook runs on its OWN thread with a message loop (a LL hook's proc is
//! only called while the installing thread pumps messages). Installing in a
//! test process would watch the user's keyboard while the test runs, so the
//! install smoke is gated behind `LITEACT_PTT_TEST=1` — the same pattern as
//! [`hotkey`]; the default suite exercises the pure transition only.

/// WM_KEYDOWN / WM_SYSKEYDOWN / WM_KEYUP / WM_SYSKEYUP.
const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSKEYUP: u32 = 0x0105;

/// Pure transition: given the current held state and one keystroke, what is
/// held after it? `matches` decides whether this (vk, extended) pair is the
/// configured PTT press (the app wires `VoiceSettings::ptt_matches`).
pub fn held_after(
    current: bool,
    msg: u32,
    vk: u32,
    extended: bool,
    matches: &dyn Fn(u32, bool) -> bool,
) -> bool {
    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if matches(vk, extended) {
                true
            } else {
                current
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            if matches(vk, extended) {
                false
            } else {
                current
            }
        }
        _ => current,
    }
}

#[cfg(windows)]
pub mod hook {
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG,
        PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
        WH_KEYBOARD_LL, WM_QUIT,
    };

    /// LLKHF_EXTENDED: the extended-key flag that tells Right-Ctrl from
    /// Left-Ctrl (same raw-constant style as [`crate::hotkey`]).
    const LLKHF_EXTENDED: u32 = 0x100;

    type Matcher = Arc<dyn Fn(u32, bool) -> bool + Send + Sync>;

    static MATCHER: OnceLock<Mutex<Option<Matcher>>> = OnceLock::new();
    static HELD: OnceLock<Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>> = OnceLock::new();
    static HOOK_THREAD: OnceLock<Mutex<Option<u32>>> = OnceLock::new();
    static READY: OnceLock<Mutex<Option<std::sync::mpsc::Sender<()>>>> = OnceLock::new();

    fn matcher_slot() -> &'static Mutex<Option<Matcher>> {
        MATCHER.get_or_init(|| Mutex::new(None))
    }
    fn held_slot() -> &'static Mutex<Option<Arc<std::sync::atomic::AtomicBool>>> {
        HELD.get_or_init(|| Mutex::new(None))
    }
    fn thread_slot() -> &'static Mutex<Option<u32>> {
        HOOK_THREAD.get_or_init(|| Mutex::new(None))
    }
    fn ready_slot() -> &'static Mutex<Option<std::sync::mpsc::Sender<()>>> {
        READY.get_or_init(|| Mutex::new(None))
    }

    unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: usize, lparam: isize) -> isize {
        if code == HC_ACTION as i32 {
            let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            let vk = kb.vkCode;
            let extended = (kb.flags & LLKHF_EXTENDED) != 0;
            let msg = wparam as u32;
            if let (Some(matcher), Some(held)) = (
                matcher_slot().lock().unwrap().clone(),
                held_slot().lock().unwrap().clone(),
            ) {
                use std::sync::atomic::Ordering;
                let next = crate::ptt_hook::held_after(
                    held.load(Ordering::SeqCst),
                    msg,
                    vk,
                    extended,
                    &*matcher,
                );
                held.store(next, Ordering::SeqCst);
            }
        }
        // Observe only: the keystroke continues down the chain untouched.
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    /// Install the hook on a dedicated message-loop thread. `matches` is the
    /// app's pure PTT matcher (wired from `VoiceSettings::ptt_matches`);
    /// `held` is the flag the voice session reads. Process-wide: one hook at
    /// a time; a second install replaces the first.
    pub fn install(
        held: Arc<std::sync::atomic::AtomicBool>,
        matches: Matcher,
    ) -> Result<(), String> {
        // Replace any previous hook first.
        if thread_slot().lock().unwrap().is_some() {
            uninstall();
        }
        *matcher_slot().lock().unwrap() = Some(matches);
        *held_slot().lock().unwrap() = Some(held);

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        *ready_slot().lock().unwrap() = Some(ready_tx.clone());

        std::thread::Builder::new()
            .name("lh-ptt-hook".into())
            .spawn(move || {
                let hook = unsafe {
                    SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(ll_keyboard_proc),
                        std::ptr::null_mut(),
                        0,
                    )
                };
                if hook.is_null() {
                    return;
                }
                unsafe {
                    *thread_slot().lock().unwrap() = Some(windows_sys::Win32::System::Threading::GetCurrentThreadId());
                }
                let _ = ready_tx.send(());
                let mut msg = MSG {
                    hwnd: std::ptr::null_mut(),
                    message: 0,
                    wParam: 0,
                    lParam: 0,
                    time: 0,
                    pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
                };
                // Pump messages: a LL hook proc is only called while the
                // installing thread retrieves messages.
                while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                unsafe {
                    UnhookWindowsHookEx(hook);
                    *thread_slot().lock().unwrap() = None;
                }
            })
            .map_err(|e| format!("ptt hook thread: {e}"))?;

        // Wait until the hook is really installed (or the thread died).
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(()) => Ok(()),
            Err(_) => Err("ptt hook thread did not install in time".to_string()),
        }
    }

    /// Uninstall: ask the hook thread's message loop to quit and wait for it
    /// to unhook. Safe to call when nothing is installed.
    pub fn uninstall() {
        let tid = *thread_slot().lock().unwrap();
        if let Some(tid) = tid {
            unsafe {
                PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
            // Give the loop a moment to unhook and clear the slot.
            for _ in 0..50 {
                if thread_slot().lock().unwrap().is_none() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        *matcher_slot().lock().unwrap() = None;
        *held_slot().lock().unwrap() = None;
        if let Some(held) = held_slot().lock().unwrap().clone() {
            use std::sync::atomic::Ordering;
            held.store(false, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Right-Ctrl matcher: VK_CONTROL (0x11) + extended flag. Mirrors
    /// `VoiceSettings::ptt_matches` for PttKey::RightCtrl (lh-act cannot
    /// depend on lh-voice — that would be a cycle).
    fn right_ctrl(vk: u32, extended: bool) -> bool {
        vk == 0x11 && extended
    }

    #[test]
    fn held_follows_the_matching_key() {
        assert!(held_after(false, WM_KEYDOWN, 0x11, true, &right_ctrl));
        assert!(!held_after(true, WM_KEYUP, 0x11, true, &right_ctrl));
        // Non-matching keys never change the flag.
        assert!(!held_after(false, WM_KEYDOWN, 0x1B, true, &right_ctrl), "Esc is not PTT");
        assert!(held_after(true, WM_KEYDOWN, 0x41, false, &right_ctrl), "A does not clear");
        // Left-Ctrl is not Right-Ctrl (extended flag is the difference).
        assert!(!held_after(false, WM_KEYDOWN, 0x11, false, &right_ctrl));
        // SYS variants count too (Ctrl combos arrive as WM_SYSKEY*).
        assert!(held_after(false, WM_SYSKEYDOWN, 0x11, true, &right_ctrl));
        assert!(!held_after(true, WM_SYSKEYUP, 0x11, true, &right_ctrl));
        // Anything else is unchanged.
        assert!(held_after(true, 0x0201, 0x11, true, &right_ctrl), "WM_LBUTTONDOWN");
    }

    #[test]
    #[cfg(windows)]
    fn install_smoke_gated() {
        if std::env::var("LITEACT_PTT_TEST").is_ok() {
            let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
            hook::install(
                held.clone(),
                Arc::new(|vk, ext| right_ctrl(vk, ext)),
            )
            .expect("LL hook installs");
            // Installing alone must not set the flag.
            assert!(!held.load(std::sync::atomic::Ordering::SeqCst));
            hook::uninstall();
            assert!(!held.load(std::sync::atomic::Ordering::SeqCst), "uninstall clears");
        } else {
            eprintln!("ptt hook install smoke skipped (set LITEACT_PTT_TEST=1 to run it)");
        }
    }
}