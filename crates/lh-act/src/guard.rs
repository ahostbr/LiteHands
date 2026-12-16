//! Protected windows: windows that were open before a harness run are off
//! limits to the run (Sentinel 9878ee57, 2026-12-16, after Phase 3 run 1 drove
//! the browser window Ryan already had open).
//!
//! The harness snapshots the top-level windows at the start of a run and
//! passes their handles to every app it spawns in [`PROTECTED_ENV`]. The app
//! then refuses any click, drag or scroll that would land in one of them, any
//! key or typed text while one of them has the focus, and any shell command
//! that drives windows (focus, close, kill, synthetic input). Outside harness
//! runs the variable is unset and nothing is refused: the user's own tasks
//! are meant to drive the user's own windows.

use std::{collections::HashSet, sync::Arc};

/// Comma-separated window handles (decimal or 0x-hex) the app must not touch.
pub const PROTECTED_ENV: &str = "LITEHANDS_PROTECTED_WINDOWS";

/// What the guard needs to know about the live desktop. A trait so tests use
/// a fake desktop and never query (or touch) real windows.
pub trait WindowProbe: Send + Sync {
    /// The top-level window under a desktop point, and the window that owns
    /// it at the root (a menu or dialog belongs to its owner).
    fn at(&self, x: i32, y: i32) -> Vec<isize>;
    /// The foreground window and its root owner.
    fn foreground(&self) -> Vec<isize>;
    /// The cursor position, in desktop pixels (scroll lands under it).
    fn cursor(&self) -> Option<(i32, i32)>;
    fn title(&self, hwnd: isize) -> String;
}

pub struct ProtectedWindows {
    set: HashSet<isize>,
    probe: Arc<dyn WindowProbe>,
}

/// Parse a [`PROTECTED_ENV`] value. Unparseable entries are an error: a typo
/// must not quietly unprotect a window.
pub fn parse_list(value: &str) -> Result<HashSet<isize>, String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let parsed = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                Some(hex) => isize::from_str_radix(hex, 16),
                None => s.parse::<isize>(),
            };
            parsed.map_err(|e| format!("{PROTECTED_ENV}: bad window handle {s:?}: {e}"))
        })
        .collect()
}

/// Shell commands that drive windows rather than files: focusing, closing,
/// killing processes, or sending synthetic input. Refused while windows are
/// protected, because a command can reach any window and the guard cannot see
/// which one. Lower-case substrings.
const WINDOW_COMMANDS: &[&str] = &[
    "setforegroundwindow",
    "appactivate",
    "showwindow",
    "closemainwindow",
    "postmessage",
    "sendmessage",
    "sendkeys",
    "keybd_event",
    "sendinput",
    "mouse_event",
    "setcursorpos",
    "stop-process",
    "taskkill",
    "kill(",
    ".kill",
];

impl ProtectedWindows {
    pub fn new(set: HashSet<isize>, probe: Arc<dyn WindowProbe>) -> Self {
        Self { set, probe }
    }

    /// From [`PROTECTED_ENV`]: `Ok(None)` when it is unset or empty.
    #[cfg(windows)]
    pub fn from_env() -> Result<Option<Self>, String> {
        match std::env::var(PROTECTED_ENV) {
            Ok(v) if !v.trim().is_empty() => Ok(Some(Self::new(parse_list(&v)?, Arc::new(Win32Probe)))),
            _ => Ok(None),
        }
    }

    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    fn refuse(&self, hits: Vec<isize>, what: &str) -> Result<(), String> {
        match hits.into_iter().find(|h| self.set.contains(h)) {
            Some(h) => Err(format!(
                "refused: {what} the window {:?}, which was open before this run; \
                 it is not yours to touch. Open your own window instead.",
                self.probe.title(h)
            )),
            None => Ok(()),
        }
    }

    /// A click, drag end or similar at this desktop point.
    pub fn check_at(&self, x: i32, y: i32) -> Result<(), String> {
        self.refuse(self.probe.at(x, y), &format!("({x}, {y}) is on"))
    }

    /// Keys and typed text go to the foreground window.
    pub fn check_foreground(&self) -> Result<(), String> {
        self.refuse(self.probe.foreground(), "keys would go to")
    }

    /// The wheel goes to the window under the cursor.
    pub fn check_cursor(&self) -> Result<(), String> {
        match self.probe.cursor() {
            Some((x, y)) => self.check_at(x, y),
            None => Ok(()),
        }
    }

    /// open_url hands the URL to the default browser, which puts it in a tab
    /// of a window that is already open (Phase 3 run 1). Refused while
    /// windows are protected; a new browser window is the way.
    pub fn check_open_url(&self) -> Result<(), String> {
        Err("refused: open_url would put the page in a browser window that was open before this \
             run. Start a NEW browser window instead, e.g. run_command \
             `Start-Process msedge -ArgumentList '--new-window','<url>'`."
            .to_string())
    }

    pub fn check_command(&self, command: &str) -> Result<(), String> {
        let lower = command.to_lowercase();
        match WINDOW_COMMANDS.iter().find(|p| lower.contains(*p)) {
            Some(p) => Err(format!(
                "refused: this command drives windows ({p}); during a test run windows that were \
                 open before it are protected, so focus, close and input go through the click, \
                 key and type tools only"
            )),
            None => Ok(()),
        }
    }
}

/// The live desktop.
#[cfg(windows)]
pub struct Win32Probe;

#[cfg(windows)]
mod win {
    use windows_sys::Win32::{
        Foundation::{HWND, POINT},
        UI::WindowsAndMessaging::{
            GA_ROOT, GA_ROOTOWNER, GetAncestor, GetCursorPos, GetForegroundWindow, GetWindowTextLengthW,
            GetWindowTextW, WindowFromPoint,
        },
    };

    pub fn roots(h: HWND) -> Vec<isize> {
        if h.is_null() {
            return Vec::new();
        }
        // SAFETY: GetAncestor tolerates any handle value.
        let (root, owner) = unsafe { (GetAncestor(h, GA_ROOT), GetAncestor(h, GA_ROOTOWNER)) };
        [h, root, owner].into_iter().filter(|h| !h.is_null()).map(|h| h as isize).collect()
    }

    pub fn at(x: i32, y: i32) -> Vec<isize> {
        // SAFETY: plain query.
        roots(unsafe { WindowFromPoint(POINT { x, y }) })
    }

    pub fn foreground() -> Vec<isize> {
        // SAFETY: plain query.
        roots(unsafe { GetForegroundWindow() })
    }

    pub fn cursor() -> Option<(i32, i32)> {
        let mut p = POINT { x: 0, y: 0 };
        // SAFETY: p is a valid out pointer.
        (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
    }

    pub fn title(h: isize) -> String {
        let h = h as HWND;
        // SAFETY: the buffer is sized from GetWindowTextLengthW.
        unsafe {
            let n = GetWindowTextLengthW(h);
            if n <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; n as usize + 1];
            let got = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
            String::from_utf16_lossy(&buf[..got.max(0) as usize])
        }
    }
}

#[cfg(windows)]
impl WindowProbe for Win32Probe {
    fn at(&self, x: i32, y: i32) -> Vec<isize> {
        win::at(x, y)
    }
    fn foreground(&self) -> Vec<isize> {
        win::foreground()
    }
    fn cursor(&self) -> Option<(i32, i32)> {
        win::cursor()
    }
    fn title(&self, hwnd: isize) -> String {
        win::title(hwnd)
    }
}

/// One window in a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
}

/// Every visible top-level window right now (the harness calls this at the
/// start of a run). Empty off Windows.
pub fn snapshot() -> Vec<WindowInfo> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{BOOL, HWND, LPARAM},
            UI::WindowsAndMessaging::{EnumWindows, IsWindowVisible},
        };
        unsafe extern "system" fn each(h: HWND, data: LPARAM) -> BOOL {
            // SAFETY: data is the &mut Vec passed below, alive for the call.
            let out = unsafe { &mut *(data as *mut Vec<WindowInfo>) };
            if unsafe { IsWindowVisible(h) } != 0 {
                out.push(WindowInfo { hwnd: h as isize, title: win::title(h as isize) });
            }
            1
        }
        let mut out: Vec<WindowInfo> = Vec::new();
        // SAFETY: the callback only touches `out`, which outlives the call.
        unsafe { EnumWindows(Some(each), &mut out as *mut _ as LPARAM) };
        out
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Whether a window handle still names a window (the harness checks every
/// protected window at the end of a run). Always true off Windows.
pub fn still_open(hwnd: isize) -> bool {
    #[cfg(windows)]
    {
        // SAFETY: IsWindow tolerates any handle value.
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(hwnd as _) != 0 }
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        true
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A fake desktop: window 1 (protected, "Ryan's browser") covers x < 1000;
    /// window 2 (the run's own) covers the rest; a menu 3 owned by 1 sits at
    /// y > 900. The foreground and cursor are settable.
    pub struct FakeDesktop {
        pub foreground: Mutex<isize>,
        pub cursor: Mutex<(i32, i32)>,
    }

    impl WindowProbe for FakeDesktop {
        fn at(&self, x: i32, y: i32) -> Vec<isize> {
            if y > 900 { vec![3, 1] } else if x < 1000 { vec![1] } else { vec![2] }
        }
        fn foreground(&self) -> Vec<isize> {
            vec![*self.foreground.lock().unwrap()]
        }
        fn cursor(&self) -> Option<(i32, i32)> {
            Some(*self.cursor.lock().unwrap())
        }
        fn title(&self, hwnd: isize) -> String {
            format!("window {hwnd}")
        }
    }

    pub fn guard() -> (ProtectedWindows, Arc<FakeDesktop>) {
        let desk = Arc::new(FakeDesktop { foreground: Mutex::new(2), cursor: Mutex::new((1500, 500)) });
        (ProtectedWindows::new([1].into_iter().collect(), desk.clone()), desk)
    }

    #[test]
    fn parses_decimal_and_hex_and_refuses_junk() {
        let set = parse_list(" 0x940a7a, 123 ,").unwrap();
        assert!(set.contains(&0x940a7a) && set.contains(&123) && set.len() == 2);
        assert!(parse_list("0xZZ").is_err(), "a typo must not unprotect silently");
        assert!(parse_list("").unwrap().is_empty());
    }

    #[test]
    fn points_on_protected_windows_and_their_menus_are_refused() {
        let (g, _) = guard();
        let err = g.check_at(500, 500).unwrap_err();
        assert!(err.contains("window 1") && err.contains("open before this run"), "{err}");
        assert!(g.check_at(1500, 500).is_ok(), "the run's own window");
        assert!(g.check_at(1500, 950).is_err(), "a menu owned by a protected window");
    }

    #[test]
    fn keys_and_wheel_follow_focus_and_cursor() {
        let (g, desk) = guard();
        assert!(g.check_foreground().is_ok());
        *desk.foreground.lock().unwrap() = 1;
        assert!(g.check_foreground().is_err());
        assert!(g.check_cursor().is_ok());
        *desk.cursor.lock().unwrap() = (10, 10);
        assert!(g.check_cursor().is_err());
    }

    #[test]
    fn window_driving_commands_are_refused() {
        let (g, _) = guard();
        for c in [
            "$w.AppActivate(10556)",
            "Stop-Process -Name chrome",
            "taskkill /im notepad.exe",
            "[DllImport(\"user32.dll\")] SetForegroundWindow",
            "(Get-Process x).CloseMainWindow()",
        ] {
            assert!(g.check_command(c).is_err(), "{c}");
        }
        assert!(g.check_command("Move-Item a b; Get-ChildItem").is_ok());
        assert!(g.check_command("Start-Process msedge -ArgumentList '--new-window','file:///x'").is_ok());
        assert!(g.check_open_url().is_err());
    }
}
