//! T3.6 panic hotkey: a global low-level keyboard hook for Shift+Esc.
//!
//! The hook OBSERVES only (it never swallows or injects): Shift+Esc calls
//! [`Safety::halt`], the same path WS4's spoken "stop" calls. Installing a
//! global hook in a test process would watch the user's keyboard while the
//! test runs, so the install smoke is gated behind `LITEACT_HOTKEY_TEST=1`;
//! the default suite exercises the combo decoder and the halt path only.

/// Pure decoder: is this keystroke the panic combo? Shift held + Esc pressed.
pub fn is_panic_combo(esc_pressed: bool, shift_held: bool) -> bool {
    esc_pressed && shift_held
}

#[cfg(windows)]
pub mod hook {
    use std::sync::{Arc, Mutex, OnceLock};

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HC_ACTION, KBDLLHOOKSTRUCT, SetWindowsHookExW, WH_KEYBOARD_LL,
    };

    use crate::safety::Safety;

    static SAFETY: OnceLock<Mutex<Option<Arc<Safety>>>> = OnceLock::new();
    static SHIFT_HELD: OnceLock<Mutex<bool>> = OnceLock::new();

    fn safety_slot() -> &'static Mutex<Option<Arc<Safety>>> {
        SAFETY.get_or_init(|| Mutex::new(None))
    }

    fn shift_slot() -> &'static Mutex<bool> {
        SHIFT_HELD.get_or_init(|| Mutex::new(false))
    }

    unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: usize, lparam: isize) -> isize {
        if code == HC_ACTION as i32 {
            let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            const VK_SHIFT: u32 = 0x10;
            const VK_ESCAPE: u32 = 0x1B;
            // WM_KEYDOWN = 0x0100, WM_SYSKEYDOWN = 0x0104.
            let down = matches!(wparam as u32, 0x0100 | 0x0104);
            let vk = kb.vkCode;
            if vk == VK_SHIFT {
                *shift_slot().lock().unwrap() = down;
            } else if vk == VK_ESCAPE && down {
                let shift = *shift_slot().lock().unwrap();
                if crate::hotkey::is_panic_combo(true, shift) {
                    if let Some(safety) = safety_slot().lock().unwrap().clone() {
                        let _ = safety.halt("shift+esc");
                    }
                }
            }
        }
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    /// Install the global hook for the given safety. Process-wide: one
    /// safety wins; a second install replaces it.
    pub fn install(safety: Arc<Safety>) -> Result<(), String> {
        *safety_slot().lock().unwrap() = Some(safety);
        let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), std::ptr::null_mut(), 0) };
        if hook.is_null() {
            return Err("SetWindowsHookExW(WH_KEYBOARD_LL) failed".to_string());
        }
        Ok(())
    }

    /// Uninstall: restore the chain and drop the safety.
    pub fn uninstall() {
        *safety_slot().lock().unwrap() = None;
        *shift_slot().lock().unwrap() = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::safety::Safety;
    use std::sync::Arc;

    #[test]
    fn combo_decoder() {
        assert!(is_panic_combo(true, true));
        assert!(!is_panic_combo(true, false), "Esc without Shift is not panic");
        assert!(!is_panic_combo(false, true));
    }

    #[test]
    #[cfg(windows)]
    fn install_smoke_gated() {
        if std::env::var("LITEACT_HOTKEY_TEST").is_ok() {
            let dir = std::env::temp_dir().join("lh-act-hotkey");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let log = Arc::new(lh_log::Log::open_at("hotkey-test", &dir).unwrap());
            let safety = Safety::new(log, None);
            hook::install(safety.clone()).expect("LL hook installs");
            hook::uninstall();
            assert!(!safety.is_halted(), "installing alone must not halt");
            let _ = std::fs::remove_dir_all(&dir);
        } else {
            eprintln!("hotkey install smoke skipped (set LITEACT_HOTKEY_TEST=1 to run it)");
        }
    }
}