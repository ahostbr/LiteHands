//! Push-to-talk on the shared [`crate::kbhook`]: a matching key down sets the
//! held flag, a matching key up clears it. The app hands the flag to the
//! voice session as its `ptt_held` closure.

use crate::kbhook::KeyEvent;

/// What is held after this keystroke? `matches` decides whether a
/// `(vk, extended)` pair is the configured key (the app wires
/// `VoiceSettings::ptt_matches`).
pub fn held_after(current: bool, key: &KeyEvent, matches: &dyn Fn(u32, bool) -> bool) -> bool {
    if matches(key.vk, key.extended) { key.down } else { current }
}

#[cfg(windows)]
pub mod hook {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use crate::kbhook;

    const NAME: &str = "push-to-talk";

    static HELD: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

    /// Watch for the push-to-talk key. Process-wide: a second install
    /// replaces the first.
    pub fn install(
        held: Arc<AtomicBool>,
        matches: Arc<dyn Fn(u32, bool) -> bool + Send + Sync>,
    ) -> Result<(), String> {
        let flag = held.clone();
        kbhook::subscribe(
            NAME,
            Arc::new(move |key| {
                let next = super::held_after(flag.load(Ordering::SeqCst), key, &*matches);
                flag.store(next, Ordering::SeqCst);
            }),
        )?;
        *HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(held);
        Ok(())
    }

    /// Stop watching and clear the flag, so a key held at this moment does
    /// not leave the microphone open.
    pub fn uninstall() {
        kbhook::unsubscribe(NAME);
        if let Some(held) = HELD.lock().unwrap_or_else(|e| e.into_inner()).take() {
            held.store(false, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Right-Ctrl, as `VoiceSettings::ptt_matches` decides it (lh-act cannot
    /// depend on lh-voice: that would be a cycle).
    fn right_ctrl(vk: u32, _extended: bool) -> bool {
        vk == 0xA3
    }

    fn key(vk: u32, down: bool) -> KeyEvent {
        KeyEvent { vk, extended: vk == 0xA3, down }
    }

    #[test]
    fn held_follows_the_matching_key() {
        assert!(held_after(false, &key(0xA3, true), &right_ctrl));
        assert!(!held_after(true, &key(0xA3, false), &right_ctrl));
        assert!(!held_after(false, &key(0xA2, true), &right_ctrl), "Left-Ctrl is not Right-Ctrl");
        assert!(held_after(true, &key(0x41, true), &right_ctrl), "another key changes nothing");
        assert!(held_after(true, &key(0x41, false), &right_ctrl));
    }

    #[test]
    #[cfg(windows)]
    fn uninstall_clears_a_held_key_gated() {
        if std::env::var("LITEACT_HOTKEY_TEST").is_err() {
            eprintln!("push-to-talk install skipped (set LITEACT_HOTKEY_TEST=1 to run it)");
            return;
        }
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let held = Arc::new(AtomicBool::new(false));
        hook::install(held.clone(), Arc::new(right_ctrl)).expect("hook installs");
        held.store(true, Ordering::SeqCst);
        hook::uninstall();
        assert!(!held.load(Ordering::SeqCst), "uninstall clears the flag");
    }
}
