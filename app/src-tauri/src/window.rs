//! The window can always be opened again, and one start is enough.
//!
//! The window's X only hides it: the app lives on in the tray. Up to 2.0.1
//! nothing brought it back: the tray menu had no entry for it, and a second
//! start ended without a word, because the first one held the port. Now the
//! tray opens it, and a second start signals the running LiteHands to.
//!
//! The handover is a named mutex and a named event, not the control API: they
//! exist from the first moment of a start, so two quick double-clicks cannot
//! both become the app, and no token goes to whatever holds a port.

use std::hash::{Hash, Hasher};
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{CreateEventW, CreateMutexW, INFINITE, SetEvent, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

/// This start's place among the LiteHands of one user profile.
pub struct Instance {
    /// No other one runs or is starting.
    pub first: bool,
    /// The event's handle, kept (with the mutex's) for the life of the process.
    show: usize,
}

impl Instance {
    /// `token_path` names the profile: test copies with a data folder of their
    /// own never reach the user's LiteHands.
    pub fn claim(token_path: &Path) -> Instance {
        let mut h = std::hash::DefaultHasher::new();
        token_path.to_string_lossy().to_lowercase().hash(&mut h);
        let name = |what: &str| -> Vec<u16> { format!("Local\\LiteHands-{what}-{:016x}\0", h.finish()).encode_utf16().collect() };
        let (event_name, mutex_name) = (name("show"), name("running"));
        // The event first: whoever finds the mutex can count on the event.
        // SAFETY: the names end in NUL and live through the calls.
        unsafe {
            let show = CreateEventW(std::ptr::null(), 0, 0, event_name.as_ptr());
            let mutex = CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr());
            let error = GetLastError();
            let taken = if mutex.is_null() { error == ERROR_ACCESS_DENIED } else { error == ERROR_ALREADY_EXISTS };
            Instance { first: !taken, show: show as usize }
        }
    }

    /// Asks the first one to open its window. It is remembered until that one
    /// waits for it, so a window that is still being built misses nothing.
    pub fn show_first(&self) {
        // SAFETY: plain calls; a null handle only makes SetEvent fail.
        unsafe {
            // Windows lets only the program the user just started bring a
            // window to the front; this hands that right on.
            AllowSetForegroundWindow(u32::MAX);
            SetEvent(self.show as HANDLE);
        }
    }

    /// The first one says how its window is opened.
    pub fn on_show(&self, open: impl Fn() + Send + 'static) {
        let show = self.show;
        let _ = std::thread::Builder::new().name("lh-show".into()).spawn(move || {
            // SAFETY: the handle stays open for the life of the process.
            while unsafe { WaitForSingleObject(show as HANDLE, INFINITE) } == WAIT_OBJECT_0 {
                open();
            }
        });
    }
}

/// The port for this start: the saved one, or any free one when another
/// program holds it. Without this the app ended without a word.
pub fn port_to_use(saved: u16) -> u16 {
    if TcpListener::bind((Ipv4Addr::LOCALHOST, saved)).is_ok() { saved } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn profile(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("lh-window-{name}-{}", std::process::id())).join("token")
    }

    #[test]
    fn a_second_start_reaches_the_first_even_before_its_window_is_there() {
        let first = Instance::claim(&profile("second"));
        let second = Instance::claim(&profile("second"));
        assert!(first.first && !second.first, "the second start knows one runs");
        second.show_first();
        let (tx, rx) = std::sync::mpsc::channel();
        first.on_show(move || {
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(5)).expect("asked before the window was ready, opened when it was");
        second.show_first();
        rx.recv_timeout(Duration::from_secs(5)).expect("and every time after");
    }

    #[test]
    fn another_profile_is_another_litehands() {
        let a = Instance::claim(&profile("a"));
        let b = Instance::claim(&profile("b"));
        assert!(a.first && b.first);
    }

    #[test]
    fn a_taken_port_is_not_the_end() {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        assert_eq!(port_to_use(port), 0, "held by another program: any free one");
        drop(l);
        assert_eq!(port_to_use(port), port);
    }
}
