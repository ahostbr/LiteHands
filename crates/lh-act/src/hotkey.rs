//! T3.6 panic hotkey: Shift+Esc anywhere calls [`Safety::halt`], the same
//! path the spoken "stop" takes. Runs on the shared [`crate::kbhook`].

use crate::kbhook::{KeyEvent, VK_ESCAPE};

/// Follows the Shift keys and recognises Esc pressed while one is held.
#[derive(Debug, Default)]
pub struct PanicDetector {
    left: bool,
    right: bool,
}

impl PanicDetector {
    /// Feed one keystroke; true when it completes the panic combo.
    pub fn feed(&mut self, key: &KeyEvent) -> bool {
        if key.is_shift() {
            if key.vk == 0xA1 {
                self.right = key.down;
            } else {
                self.left = key.down;
            }
            return false;
        }
        key.vk == VK_ESCAPE && key.down && (self.left || self.right)
    }
}

#[cfg(windows)]
pub mod hook {
    use std::sync::{Arc, Mutex};

    use super::PanicDetector;
    use crate::{kbhook, safety::Safety};

    const NAME: &str = "panic";

    /// Arm the panic key for `safety`. Process-wide: a second install
    /// replaces the first. An error means the key does NOT work, and the
    /// caller must not let LiteHands drive the PC.
    pub fn install(safety: Arc<Safety>) -> Result<(), String> {
        let detector = Mutex::new(PanicDetector::default());
        kbhook::subscribe(
            NAME,
            Arc::new(move |key| {
                let panic = detector.lock().unwrap_or_else(|e| e.into_inner()).feed(key);
                if panic {
                    let _ = safety.halt("shift+esc");
                }
            }),
        )
    }

    pub fn uninstall() {
        kbhook::unsubscribe(NAME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WM_KEYDOWN: u32 = 0x0100;
    const WM_KEYUP: u32 = 0x0101;

    /// Raw hook arguments in, so the codes Windows really sends are covered.
    fn feed(d: &mut PanicDetector, msg: u32, vk: u32) -> bool {
        d.feed(&KeyEvent::decode(msg, vk, 0, 0).unwrap())
    }

    #[test]
    fn either_shift_plus_esc_is_panic() {
        for shift in [0xA0, 0xA1, 0x10] {
            let mut d = PanicDetector::default();
            assert!(!feed(&mut d, WM_KEYDOWN, shift));
            assert!(feed(&mut d, WM_KEYDOWN, VK_ESCAPE), "shift {shift:#x} + Esc");
            assert!(!feed(&mut d, WM_KEYUP, VK_ESCAPE), "releasing Esc is not a second panic");
            assert!(!feed(&mut d, WM_KEYUP, shift));
            assert!(!feed(&mut d, WM_KEYDOWN, VK_ESCAPE), "Esc alone is not panic");
        }
    }

    #[test]
    fn releasing_one_shift_keeps_the_other_armed() {
        let mut d = PanicDetector::default();
        feed(&mut d, WM_KEYDOWN, 0xA0);
        feed(&mut d, WM_KEYDOWN, 0xA1);
        feed(&mut d, WM_KEYUP, 0xA0);
        assert!(feed(&mut d, WM_KEYDOWN, VK_ESCAPE));
    }
}
