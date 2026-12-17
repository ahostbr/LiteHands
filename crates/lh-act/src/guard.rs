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
    /// Visible top-level windows whose title contains `needle` (any case),
    /// front-most first.
    fn find(&self, needle: &str) -> Vec<(isize, String)>;
    /// Bring a window to the front and give it the focus.
    fn bring_forward(&self, hwnd: isize) -> Result<(), String>;
    /// The window's rectangle (left, top, right, bottom).
    fn rect(&self, _hwnd: isize) -> Option<[i32; 4]> {
        None
    }
    /// A window that never takes the focus when clicked (WS_EX_NOACTIVATE).
    fn no_activate(&self, _hwnd: isize) -> bool {
        false
    }
}

pub struct ProtectedWindows {
    set: HashSet<isize>,
    probe: Arc<dyn WindowProbe>,
    /// A live run's one area (`LITEHANDS_ONLY_AREA`): nothing lands outside
    /// it, and no step may take the focus from a window outside it.
    area: Option<[i32; 4]>,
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
        Self { set, probe, area: None }
    }

    /// Limit the run to one desktop area (see [`Self::check_at`]).
    pub fn with_area(mut self, area: Option<[i32; 4]>) -> Self {
        self.area = area;
        self
    }

    pub fn area(&self) -> Option<[i32; 4]> {
        self.area
    }

    /// From [`PROTECTED_ENV`] and `LITEHANDS_ONLY_AREA`: `Ok(None)` when
    /// both are unset or empty.
    #[cfg(windows)]
    pub fn from_env() -> Result<Option<Self>, String> {
        let area = lh_perceive::monitors::only_area()?;
        match std::env::var(PROTECTED_ENV) {
            Ok(v) if !v.trim().is_empty() => Ok(Some(Self::new(parse_list(&v)?, Arc::new(Win32Probe)).with_area(area))),
            _ if area.is_some() => Ok(Some(Self::new(HashSet::new(), Arc::new(Win32Probe)).with_area(area))),
            _ => Ok(None),
        }
    }

    /// The foreground window as "title (hwnd)", for the per-step log.
    pub fn foreground_label(&self) -> String {
        let fg = self.probe.foreground();
        let h = *fg.get(1).or(fg.first()).unwrap_or(&0);
        format!("{:?} ({h})", self.probe.title(h))
    }

    /// In a limited run: the foreground window must be one of the run's
    /// (not protected) and sit in the area. Else a key, text or a click
    /// would land in, or take the focus from, a window that is not ours.
    fn foreground_in_area(&self, what: &str) -> Result<(), String> {
        let Some(area) = self.area else { return Ok(()) };
        let fg = self.probe.foreground();
        let Some(&root) = fg.get(1).or(fg.first()) else {
            return Err(format!("skipped: no foreground window; {what} only into this run's own window on monitor 1"));
        };
        let ours = !fg.iter().any(|h| self.set.contains(h));
        let inside = self
            .probe
            .rect(root)
            .is_some_and(|r| lh_perceive::monitors::area_contains(area, (r[0] + r[2]) / 2, (r[1] + r[3]) / 2));
        if ours && inside {
            Ok(())
        } else {
            Err(format!(
                "skipped: the foreground window is {:?} ({root}), not one of this run's windows on monitor 1; \
                 {what} only when this run's own window there has the focus (the focus is never forced)",
                self.probe.title(root)
            ))
        }
    }

    pub fn point_in_area(&self, x: i32, y: i32) -> Result<(), String> {
        match self.area {
            Some(a) if !lh_perceive::monitors::area_contains(a, x, y) => {
                Err(format!("refused: ({x}, {y}) is off monitor 1; this run may act only on monitor 1"))
            }
            _ => Ok(()),
        }
    }

    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    pub fn is_protected(&self, hwnd: isize) -> bool {
        self.set.contains(&hwnd)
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

    /// A click, drag end or similar at this desktop point. In a limited run
    /// the point must be in the area, and the click must not take the focus
    /// from a window that is not the run's (a no-activate window never takes
    /// it).
    pub fn check_at(&self, x: i32, y: i32) -> Result<(), String> {
        self.check_point(x, y)?;
        let hits = self.probe.at(x, y);
        let target = hits.get(1).or(hits.first()).copied();
        if target.is_some_and(|t| self.probe.no_activate(t)) {
            return Ok(());
        }
        self.foreground_in_area("a click goes")
    }

    /// In a limited run with the cursor off the area: the centre of the
    /// run's own focused window there, where a scroll may move the pointer
    /// first. `None` otherwise.
    pub fn scroll_point(&self) -> Option<(i32, i32)> {
        let area = self.area?;
        let (x, y) = self.probe.cursor()?;
        if lh_perceive::monitors::area_contains(area, x, y) || self.foreground_in_area("").is_err() {
            return None;
        }
        let fg = self.probe.foreground();
        let r = self.probe.rect(*fg.get(1).or(fg.first())?)?;
        Some(((r[0] + r[2]) / 2, (r[1] + r[3]) / 2))
    }

    /// A point with no click (the pointer, the wheel): in the area and not on
    /// a protected window.
    pub fn check_point(&self, x: i32, y: i32) -> Result<(), String> {
        self.point_in_area(x, y)?;
        self.refuse(self.probe.at(x, y), &format!("({x}, {y}) is on"))
    }

    /// Keys and typed text go to the foreground window.
    pub fn check_foreground(&self) -> Result<(), String> {
        self.refuse(self.probe.foreground(), "keys would go to")?;
        self.foreground_in_area("keys and text go")
    }

    /// The wheel goes to the window under the cursor (no focus change).
    pub fn check_cursor(&self) -> Result<(), String> {
        match self.probe.cursor() {
            Some((x, y)) => self.check_point(x, y),
            None if self.area.is_some() => Err("refused: no cursor position; the wheel lands under the cursor".into()),
            None => Ok(()),
        }
    }

    /// open_url hands the URL to the default browser, which puts it in a tab
    /// of a window that is already open (Phase 3 run 1). Refused while
    /// windows are protected; a new browser window is the way.
    pub fn check_open_url(&self) -> Result<(), String> {
        Err("refused: open_url would put the page in a browser window that was open before this \
             run. Start a NEW browser window in the task's own profile instead, e.g. run_command \
             `Start-Process chrome.exe -ArgumentList '--user-data-dir=<profile folder>','--no-first-run','--new-window','<url>'`."
            .to_string())
    }

    pub fn check_command(&self, command: &str) -> Result<(), String> {
        let lower = command.to_lowercase();
        if let Some(p) = WINDOW_COMMANDS.iter().find(|p| lower.contains(*p)) {
            return Err(format!(
                "refused: this command drives windows ({p}); during a test run windows that were \
                 open before it are protected, so focus, close and input go through the \
                 focus_window, click, key and type tools only"
            ));
        }
        check_browser_profile(&lower)
    }
}

/// During a run the user's own browser profiles are off limits (Ryan,
/// 2026-12-16, after v1 run 1's browser-2 opened Edge's download list in his
/// profile and clicked one of his files): no command may read or write under
/// a browser's `User Data`, and a browser starts only with its own
/// `--user-data-dir` (the task's throwaway profile). `lower` is lower-case.
fn check_browser_profile(lower: &str) -> Result<(), String> {
    if lower.contains("\\user data") || lower.contains("/user data") {
        return Err("refused: the user's browser profiles (\"User Data\") are off limits during a \
                    test run; use the task's throwaway profile"
            .to_string());
    }
    let words: Vec<&str> = lower.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).collect();
    // Edge signs even a brand-new --user-data-dir profile in to the Windows
    // account and syncs it (probe 2026-12-16: 433 MB synced into the sandbox
    // in two minutes), so it has no throwaway profile.
    if words.contains(&"msedge") {
        return Err("refused: Edge signs a new profile in to the user's account during a test run; \
                    use chrome.exe with --user-data-dir=<the task's profile folder> --no-first-run \
                    --new-window"
            .to_string());
    }
    if words.contains(&"chrome") && !lower.contains("--user-data-dir") {
        return Err("refused: a browser may start only with its own throwaway profile during a \
                    test run: add --user-data-dir=<the task's profile folder> --no-first-run \
                    --new-window"
            .to_string());
    }
    Ok(())
}

/// The live desktop.
#[cfg(windows)]
pub struct Win32Probe;

#[cfg(windows)]
mod win {
    use windows_sys::Win32::{
        Foundation::{BOOL, HWND, LPARAM, POINT},
        System::Threading::{AttachThreadInput, GetCurrentThreadId},
        UI::WindowsAndMessaging::{
            BringWindowToTop, EnumWindows, GA_ROOT, GA_ROOTOWNER, GetAncestor, GetCursorPos, GetForegroundWindow,
            GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_RESTORE,
            SetForegroundWindow, ShowWindow, WindowFromPoint,
        },
    };

    /// The window's rectangle on the desktop.
    pub fn rect(h: isize) -> Option<[i32; 4]> {
        use windows_sys::Win32::{Foundation::RECT, UI::WindowsAndMessaging::GetWindowRect};
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: r is a valid out pointer.
        (unsafe { GetWindowRect(h as HWND, &mut r) } != 0).then_some([r.left, r.top, r.right, r.bottom])
    }

    /// GWL_STYLE and GWL_EXSTYLE.
    pub fn styles(h: isize) -> (u32, u32) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GWL_STYLE, GetWindowLongPtrW};
        // SAFETY: plain query.
        unsafe { (GetWindowLongPtrW(h as HWND, GWL_STYLE) as u32, GetWindowLongPtrW(h as HWND, GWL_EXSTYLE) as u32) }
    }

    /// Move (and if needed shrink) a window into `area` without activating
    /// it or changing its z-order.
    pub fn move_into(h: isize, area: [i32; 4]) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos};
        let Some(r) = rect(h) else { return false };
        let (aw, ah) = (area[2] - area[0], area[3] - area[1]);
        let (w, hgt) = ((r[2] - r[0]).min(aw - 40), (r[3] - r[1]).min(ah - 80));
        let (x, y) = (area[0] + (aw - w) / 2, area[1] + (ah - hgt) / 3);
        // SAFETY: plain window call on a handle.
        unsafe { SetWindowPos(h as HWND, std::ptr::null_mut(), x, y, w, hgt, SWP_NOACTIVATE | SWP_NOZORDER) != 0 }
    }

    /// When the process started, in Unix ms.
    pub fn process_started_ms(pid: u32) -> Option<i64> {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, FILETIME},
            System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        };
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z, z, z, z);
        // SAFETY: out pointers are valid; the handle is closed.
        unsafe {
            let ph = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if ph.is_null() {
                return None;
            }
            let ok = GetProcessTimes(ph, &mut c, &mut e, &mut k, &mut u) != 0;
            CloseHandle(ph);
            let t = ((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64;
            // FILETIME: 100 ns since 1601.
            ok.then(|| (t / 10_000) as i64 - 11_644_473_600_000)
        }
    }

    /// Visible top-level windows in z-order (front first), with titles.
    pub fn visible() -> Vec<(isize, String)> {
        unsafe extern "system" fn each(h: HWND, data: LPARAM) -> BOOL {
            // SAFETY: data is the &mut Vec passed below, alive for the call.
            let out = unsafe { &mut *(data as *mut Vec<(isize, String)>) };
            if unsafe { IsWindowVisible(h) } != 0 {
                out.push((h as isize, title(h as isize)));
            }
            1
        }
        let mut out: Vec<(isize, String)> = Vec::new();
        // SAFETY: the callback only touches `out`, which outlives the call.
        unsafe { EnumWindows(Some(each), &mut out as *mut _ as LPARAM) };
        out
    }

    /// A background process may not take the foreground; attaching to the
    /// foreground thread's input queue for the call lets it. No input is sent.
    pub fn bring_forward(hwnd: isize) -> Result<(), String> {
        let h = hwnd as HWND;
        // SAFETY: plain window calls on a handle; attach/detach are paired.
        unsafe {
            if IsIconic(h) != 0 {
                ShowWindow(h, SW_RESTORE);
            }
            let fg = GetForegroundWindow();
            let fg_thread = if fg.is_null() { 0 } else { GetWindowThreadProcessId(fg, std::ptr::null_mut()) };
            let me = GetCurrentThreadId();
            let attached = fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, 1) != 0;
            BringWindowToTop(h);
            SetForegroundWindow(h);
            if attached {
                AttachThreadInput(me, fg_thread, 0);
            }
            if GetForegroundWindow() == h {
                Ok(())
            } else {
                Err(format!("Windows did not let {:?} come to the front", title(hwnd)))
            }
        }
    }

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

    pub fn facts(hwnd: isize, title: String) -> super::WindowFacts {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
            UI::WindowsAndMessaging::GetClassNameW,
        };
        let h = hwnd as HWND;
        // SAFETY: buffers are sized and lengths passed; the process handle is closed.
        unsafe {
            let mut cls = [0u16; 256];
            let n = GetClassNameW(h, cls.as_mut_ptr(), cls.len() as i32);
            let class = String::from_utf16_lossy(&cls[..n.max(0) as usize]);
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, &mut pid);
            let mut process = String::new();
            let ph = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if !ph.is_null() {
                let mut buf = [0u16; 1024];
                let mut len = buf.len() as u32;
                if QueryFullProcessImageNameW(ph, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0 {
                    let path = String::from_utf16_lossy(&buf[..len as usize]);
                    process = path.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase();
                }
                CloseHandle(ph);
            }
            let owner = GetAncestor(h, GA_ROOTOWNER);
            let root_owner = if owner.is_null() { hwnd } else { owner as isize };
            super::WindowFacts { hwnd, title, class, process, root_owner, pid }
        }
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
    fn find(&self, needle: &str) -> Vec<(isize, String)> {
        let needle = needle.to_lowercase();
        win::visible().into_iter().filter(|(_, t)| !t.is_empty() && t.to_lowercase().contains(&needle)).collect()
    }
    fn bring_forward(&self, hwnd: isize) -> Result<(), String> {
        win::bring_forward(hwnd)
    }
    fn rect(&self, hwnd: isize) -> Option<[i32; 4]> {
        win::rect(hwnd)
    }
    fn no_activate(&self, hwnd: isize) -> bool {
        win::styles(hwnd).1 & 0x0800_0000 != 0 // WS_EX_NOACTIVATE
    }
}

/// Live-run helpers for the window mover (the app's `--only-area` mode).
#[cfg(windows)]
pub mod live {
    pub use super::win::{move_into, process_started_ms, rect, styles};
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
        win::visible().into_iter().map(|(hwnd, title)| WindowInfo { hwnd, title }).collect()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// What the per-task cleanup needs to know about one window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowFacts {
    pub hwnd: isize,
    pub title: String,
    pub class: String,
    /// Lower-case exe file name, e.g. "msedge.exe" ("" when unknown).
    pub process: String,
    /// GA_ROOTOWNER: the window that owns it at the top (itself if none).
    pub root_owner: isize,
    /// The owning process id (0 when unknown).
    pub pid: u32,
}

/// Apps whose windows the harness may close after a task (Sentinel
/// a32b9b58): browsers, Notepad, and Explorer FOLDER windows only.
fn closable_app(f: &WindowFacts) -> bool {
    matches!(f.process.as_str(), "msedge.exe" | "chrome.exe" | "notepad.exe")
        || (f.process == "explorer.exe" && f.class == "CabinetWClass")
        // The harness's own fixture windows (harness/fixtures/*-window.ps1).
        || (f.process == "powershell.exe" && f.title.starts_with("LiteHands ") && f.title.ends_with(" fixture"))
}

/// The windows to close after a task (Sentinel a32b9b58): only handles that
/// first appeared during that task (absent from `before_task`), never one in
/// the run's start snapshot, and only closable app windows or dialogs
/// (#32770) whose owner is a closable app window that is not in the start
/// snapshot either. Dialogs come first, so a Save As is cancelled before its
/// window is asked to close.
pub fn cleanup_targets(
    start: &HashSet<isize>,
    before_task: &HashSet<isize>,
    now: &[WindowFacts],
) -> Vec<WindowFacts> {
    let new = |h: isize| !start.contains(&h) && !before_task.contains(&h);
    let by_hwnd = |h: isize| now.iter().find(|f| f.hwnd == h);
    let mut dialogs = Vec::new();
    let mut windows = Vec::new();
    for f in now.iter().filter(|f| new(f.hwnd)) {
        if f.class == "#32770" && f.root_owner != f.hwnd {
            let owner_ok = !start.contains(&f.root_owner) && by_hwnd(f.root_owner).is_some_and(closable_app);
            if owner_ok {
                dialogs.push(f.clone());
            }
        } else if closable_app(f) {
            windows.push(f.clone());
        }
    }
    dialogs.extend(windows);
    dialogs
}

/// Facts for every visible top-level window now. Empty off Windows.
pub fn window_facts() -> Vec<WindowFacts> {
    #[cfg(windows)]
    {
        win::visible().into_iter().map(|(hwnd, title)| win::facts(hwnd, title)).collect()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// The foreground window's top-level facts (the risk check reads these).
pub fn foreground_facts() -> Option<WindowFacts> {
    #[cfg(windows)]
    {
        let fg = win::foreground();
        // roots(): [the window, its root, its root owner]; the root holds the title.
        let h = *fg.get(1).or(fg.first())?;
        Some(win::facts(h, win::title(h)))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Whether the process `pid` may be ended to get rid of a run window that
/// would not close (Notepad holds WM_CLOSE behind its own in-window prompts):
/// it is a closable app, and none of its visible windows was open at the
/// start of the run, so ending it cannot take a window of the user's with it.
pub fn killable(pid: u32, start: &HashSet<isize>, now: &[WindowFacts]) -> bool {
    let mut windows = now.iter().filter(|f| f.pid == pid).peekable();
    pid != 0 && windows.peek().is_some() && windows.all(|f| !start.contains(&f.hwnd) && closable_app(f))
}

/// End a process (see [`killable`]). Returns whether Windows accepted it.
pub fn terminate(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess},
        };
        // SAFETY: the handle is checked and closed.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if h.is_null() {
                return false;
            }
            let ok = TerminateProcess(h, 1) != 0;
            CloseHandle(h);
            ok
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        false
    }
}

/// Ask a window to close (WM_CLOSE); a dialog treats it as Cancel.
pub fn close_window(hwnd: isize) {
    #[cfg(windows)]
    // SAFETY: posting a message to any handle value is harmless.
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
            hwnd as _,
            windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
            0,
            0,
        );
    }
    #[cfg(not(windows))]
    let _ = hwnd;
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
            match hwnd {
                1 => "Ryan's form - Browser".into(),
                2 => "my form - Browser".into(),
                _ => format!("window {hwnd}"),
            }
        }
        fn find(&self, needle: &str) -> Vec<(isize, String)> {
            let needle = needle.to_lowercase();
            [1, 2].into_iter().map(|h| (h, self.title(h))).filter(|(_, t)| t.to_lowercase().contains(&needle)).collect()
        }
        fn bring_forward(&self, hwnd: isize) -> Result<(), String> {
            *self.foreground.lock().unwrap() = hwnd;
            Ok(())
        }
        fn rect(&self, hwnd: isize) -> Option<[i32; 4]> {
            match hwnd {
                1 => Some([0, 0, 1000, 900]),
                2 => Some([1000, 0, 2000, 900]),
                _ => None,
            }
        }
    }

    /// A live run limited to x 1000..2000 (window 2's side).
    #[test]
    fn a_limited_run_stays_in_its_area_and_never_takes_the_users_focus() {
        let (g, desk) = guard();
        let g = g.with_area(Some([1000, 0, 2000, 1000]));
        assert!(g.check_at(1500, 500).is_ok(), "own window, own focus");
        assert!(g.check_at(2500, 500).unwrap_err().contains("off monitor 1"));
        assert!(g.point_in_area(500, 10).is_err());
        // The user clicks their window: no click or key may take it back.
        *desk.foreground.lock().unwrap() = 1;
        let e = g.check_at(1500, 500).unwrap_err();
        assert!(e.starts_with("skipped") && e.contains("Ryan's form") && e.contains("(1)"), "{e}");
        assert!(g.check_foreground().is_err());
        assert_eq!(g.scroll_point(), None, "no scroll while the focus is theirs");
        // Own focus again, cursor on their monitor: scroll moves it over ours first.
        *desk.foreground.lock().unwrap() = 2;
        *desk.cursor.lock().unwrap() = (10, 10);
        assert_eq!(g.scroll_point(), Some((1500, 450)));
        assert!(g.check_cursor().is_err(), "the wheel itself is still checked where it lands");
        assert_eq!(g.foreground_label(), "\"my form - Browser\" (2)");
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
        assert!(err.contains("Ryan's form") && err.contains("open before this run"), "{err}");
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

    fn facts(hwnd: isize, process: &str, class: &str, root_owner: isize) -> WindowFacts {
        WindowFacts { hwnd, title: format!("w{hwnd}"), class: class.into(), process: process.into(), root_owner, pid: 0 }
    }

    #[test]
    fn cleanup_closes_only_new_app_windows_and_their_dialogs() {
        let start: HashSet<isize> = [1, 2].into_iter().collect(); // Ryan's Chrome 1, his Explorer 2
        let before: HashSet<isize> = [1, 2, 10].into_iter().collect(); // 10: an earlier task's Edge
        let now = vec![
            facts(1, "chrome.exe", "Chrome_WidgetWin_1", 1),
            facts(2, "explorer.exe", "CabinetWClass", 2),
            facts(10, "msedge.exe", "Chrome_WidgetWin_1", 10),
            facts(11, "msedge.exe", "Chrome_WidgetWin_1", 11),   // new Edge: close
            facts(12, "msedge.exe", "#32770", 11),               // its Save As: close, first
            facts(13, "chrome.exe", "#32770", 1),                // a dialog on Ryan's Chrome: keep
            facts(14, "notepad.exe", "Notepad", 14),             // new Notepad: close
            facts(15, "taskmgr.exe", "TaskManagerWindow", 15),   // someone's Task Manager: keep
            facts(16, "explorer.exe", "Shell_TrayWnd", 16),      // explorer but not a folder: keep
            facts(17, "explorer.exe", "CabinetWClass", 17),      // new folder window: close
        ];
        let got: Vec<isize> = cleanup_targets(&start, &before, &now).iter().map(|f| f.hwnd).collect();
        assert_eq!(got, vec![12, 11, 14, 17]);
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
        assert!(g.check_open_url().is_err());
    }

    /// v1 run 1 (2026-12-16): browser-2 read Ryan's Edge Preferences and
    /// clicked a file in his profile's download list. Browsers start in the
    /// task's own profile; the user's profiles are not read.
    #[test]
    fn browsers_start_only_in_a_throwaway_profile() {
        let (g, _) = guard();
        for c in [
            "Start-Process msedge -ArgumentList '--new-window','file:///x'",
            "Start-Process chrome.exe '--new-window'",
            "Get-Content \"$HOME\\AppData\\Local\\Microsoft\\Edge\\User Data\\Default\\Preferences\"",
            "Start-Process msedge '--user-data-dir=C:\\Users\\Ryan\\AppData\\Local\\Microsoft\\Edge\\User Data'",
            // Edge signed the throwaway profile in to Ryan's account in the probe.
            "Start-Process msedge -ArgumentList '--user-data-dir=C:\\p\\harness\\sandbox\\browser-profile','--new-window'",
        ] {
            assert!(g.check_command(c).is_err(), "{c}");
        }
        assert!(g
            .check_command("Start-Process chrome.exe -ArgumentList '--user-data-dir=C:\\p\\harness\\sandbox\\browser-profile','--no-first-run','--new-window','file:///x'")
            .is_ok());
        assert!(g.check_command("Get-ChildItem C:\\Projects\\LiteHands\\harness\\downloads").is_ok());
    }

    #[test]
    fn a_process_is_killable_only_when_every_window_is_the_runs() {
        let start: HashSet<isize> = [1].into_iter().collect();
        let mut ryans = facts(1, "notepad.exe", "Notepad", 1);
        ryans.pid = 7;
        let mut ours = facts(2, "notepad.exe", "Notepad", 2);
        ours.pid = 7;
        let mut alone = facts(3, "notepad.exe", "Notepad", 3);
        alone.pid = 8;
        let mut other_app = facts(4, "taskmgr.exe", "TaskManagerWindow", 4);
        other_app.pid = 9;
        let now = vec![ryans, ours, alone, other_app];
        assert!(!killable(7, &start, &now), "shares a process with a protected window");
        assert!(killable(8, &start, &now));
        assert!(!killable(9, &start, &now), "not a closable app");
        assert!(!killable(0, &start, &now), "unknown pid");
    }
}
