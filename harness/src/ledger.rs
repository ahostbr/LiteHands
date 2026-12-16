//! Windows the harness's runs have opened, kept across runs (Sentinel
//! 3fb4c22a, 2026-12-16): a Notepad left open by an earlier run was in the
//! next run's start snapshot, so the guard protected it as Ryan's and it was
//! never closed. Every window a run sees appear is written here with its
//! handle, process id and class; at the start of the next run a window that
//! matches an entry on all three is a harness leftover, closed and never
//! protected. Handle alone is not enough: Windows reuses handle values.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use lh_act::guard::WindowFacts;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedWindow {
    pub hwnd: isize,
    pub pid: u32,
    pub class: String,
    pub process: String,
    pub title: String,
    pub run_id: String,
}

impl OwnedWindow {
    pub fn of(f: &WindowFacts, run_id: &str) -> Self {
        Self {
            hwnd: f.hwnd,
            pid: f.pid,
            class: f.class.clone(),
            process: f.process.clone(),
            title: f.title.clone(),
            run_id: run_id.to_string(),
        }
    }

    fn is(&self, f: &WindowFacts) -> bool {
        self.hwnd == f.hwnd && self.pid == f.pid && self.class == f.class
    }
}

pub struct Ledger {
    path: PathBuf,
}

impl Ledger {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Every entry; a missing file is an empty ledger, a bad line is skipped.
    pub fn load(&self) -> Vec<OwnedWindow> {
        std::fs::read_to_string(&self.path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    pub fn record(&self, windows: &[OwnedWindow]) -> Result<(), String> {
        if windows.is_empty() {
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("ledger dir {}: {e}", dir.display()))?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("ledger {}: {e}", self.path.display()))?;
        for w in windows {
            let line = serde_json::to_string(w).map_err(|e| e.to_string())?;
            writeln!(f, "{line}").map_err(|e| format!("ledger {}: {e}", self.path.display()))?;
        }
        Ok(())
    }

    /// Keep only the entries that still name a live window, so the file does
    /// not grow without end.
    pub fn prune(&self, now: &[WindowFacts]) -> Result<(), String> {
        let keep: Vec<OwnedWindow> = self.load().into_iter().filter(|o| now.iter().any(|f| o.is(f))).collect();
        let body: String = keep.iter().filter_map(|o| serde_json::to_string(o).ok()).map(|l| l + "\n").collect();
        if body.is_empty() && !self.path.exists() {
            return Ok(());
        }
        std::fs::write(&self.path, body).map_err(|e| format!("ledger {}: {e}", self.path.display()))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The windows open now that an earlier run opened.
pub fn leftovers(ledger: &[OwnedWindow], now: &[WindowFacts]) -> Vec<WindowFacts> {
    now.iter().filter(|f| ledger.iter().any(|o| o.is(f))).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(hwnd: isize, pid: u32, class: &str) -> WindowFacts {
        WindowFacts {
            hwnd,
            title: format!("w{hwnd}"),
            class: class.into(),
            process: "notepad.exe".into(),
            root_owner: hwnd,
            pid,
        }
    }

    /// The 2026-12-16 case: run A leaves Notepad 0x1cd12de open; run B must
    /// see it as the harness's, not as a window that was already the user's.
    #[test]
    fn a_window_an_earlier_run_left_is_a_leftover_and_a_reused_handle_is_not() {
        let dir = std::env::temp_dir().join(format!("lh-ledger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ledger = Ledger::new(dir.join("owned-windows.jsonl"));
        assert!(ledger.load().is_empty());

        let left = facts(0x1cd12de, 40, "Notepad");
        ledger.record(&[OwnedWindow::of(&left, "harness-1")]).unwrap();

        let ryans = facts(0x500, 41, "Notepad");
        let reused = facts(0x1cd12de, 99, "Notepad"); // same handle value, other process
        let now = vec![left.clone(), ryans.clone()];
        let got: Vec<isize> = leftovers(&ledger.load(), &now).iter().map(|f| f.hwnd).collect();
        assert_eq!(got, vec![0x1cd12de]);
        assert!(leftovers(&ledger.load(), &[reused, ryans.clone()]).is_empty());

        ledger.prune(&[ryans]).unwrap();
        assert!(ledger.load().is_empty(), "entries for closed windows are dropped");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
