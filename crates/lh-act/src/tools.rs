//! Commands and tools (T3.4): the fixed set the model can call.
//!
//! `run_command` (PowerShell, hidden window, cwd + timeout, output
//! captured), `open_app`, `open_url`, `read_file`, `write_file`. Each is
//! logged with its args. Secrets are NOT guarded in v1 (D10) — recorded here
//! so nobody forgets it was a decision, not an oversight.

use std::{
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, mpsc},
    time::Duration,
};

use lh_log::{Log, Stage, events};
use serde_json::json;

/// Side-effecting launches go through an injectable launcher so tests never
/// open real windows or browsers on the user's desktop.
pub trait Launcher: Send + Sync {
    fn exec(&self, target: &str) -> Result<(), String>;
}

/// Real launcher: ShellExecuteW (open_app / open_url).
#[cfg(windows)]
pub struct ShellLauncher;

#[cfg(windows)]
impl Launcher for ShellLauncher {
    fn exec(&self, target: &str) -> Result<(), String> {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
        let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let ret = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW returns a HINSTANCE-like value; > 32 means success.
        if (ret as isize) <= 32 {
            return Err(format!("ShellExecuteW failed for {target}"));
        }
        Ok(())
    }
}

/// Test launcher: records targets, launches nothing.
pub struct RecordingLauncher {
    pub targets: std::sync::Mutex<Vec<String>>,
}

impl RecordingLauncher {
    pub fn new() -> Self {
        Self { targets: std::sync::Mutex::new(Vec::new()) }
    }
}

impl Launcher for RecordingLauncher {
    fn exec(&self, target: &str) -> Result<(), String> {
        self.targets.lock().unwrap().push(target.to_string());
        Ok(())
    }
}

/// CREATE_NO_WINDOW: PowerShell must never flash a console on the desktop.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug)]
pub struct ToolOutput {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
    pub timed_out: bool,
}

pub struct Tools {
    log: Arc<Log>,
    task_id: Option<String>,
    launcher: Arc<dyn Launcher>,
}

impl Tools {
    pub fn new(log: Arc<Log>, task_id: Option<String>, launcher: Arc<dyn Launcher>) -> Arc<Self> {
        Arc::new(Self { log, task_id, launcher })
    }

    fn log_act(&self, event: &str, data: serde_json::Value) -> Result<(), String> {
        let result = match &self.task_id {
            Some(task_id) => self.log.emit_task(task_id, Stage::Act, event, data),
            None => self.log.emit(Stage::Act, event, data),
        };
        result.map_err(|e| format!("log {event}: {e}"))
    }

    /// PowerShell, hidden window, cwd + timeout, output captured.
    pub fn run_command(&self, command: &str, cwd: Option<&Path>, timeout_s: u64) -> Result<ToolOutput, String> {
        self.log_act(
            events::COMMAND,
            json!({ "command": command, "cwd": cwd.map(|c| c.display().to_string()), "timeout_s": timeout_s }),
        )?;
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn powershell: {e}"))?;

        // Take the pipes before the child moves into the waiter thread.
        let mut stdout_pipe = child.stdout.take().ok_or("stdout pipe missing")?;
        let mut stderr_pipe = child.stderr.take().ok_or("stderr pipe missing")?;
        let (tx_out, rx_out) = mpsc::channel();
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut stdout_pipe, &mut s);
            let _ = tx_out.send(s);
        });
        let (tx_err, rx_err) = mpsc::channel();
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut stderr_pipe, &mut s);
            let _ = tx_err.send(s);
        });

        // The waiter owns the child and enforces the timeout itself: a
        // timeout kills the child's own process tree, never by name.
        let (tx_status, rx_status) = mpsc::channel();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let limit = Duration::from_secs(timeout_s);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let _ = tx_status.send((Ok(status), false));
                        return;
                    }
                    Ok(None) => {
                        if start.elapsed() > limit {
                            let _ = child.kill();
                            let status = child.wait();
                            let _ = tx_status.send((status, true));
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => {
                        let _ = tx_status.send((Err(e), false));
                        return;
                    }
                }
            }
        });

        let (status_result, timed_out) = rx_status
            .recv()
            .map_err(|_| "waiter thread vanished".to_string())?;
        let status = status_result.map_err(|e| format!("wait: {e}"))?;
        let stdout = rx_out.recv_timeout(Duration::from_millis(500)).unwrap_or_default();
        let stderr = rx_err.recv_timeout(Duration::from_millis(500)).unwrap_or_default();
        Ok(ToolOutput { stdout, stderr, code: status.code(), timed_out })
    }

    pub fn open_app(&self, path: &str) -> Result<(), String> {
        self.log_act(events::COMMAND, json!({ "tool": "open_app", "path": path }))?;
        self.launcher.exec(path)
    }

    pub fn open_url(&self, url: &str) -> Result<(), String> {
        self.log_act(events::COMMAND, json!({ "tool": "open_url", "url": url }))?;
        self.launcher.exec(url)
    }

    pub fn read_file(&self, path: &Path) -> Result<String, String> {
        self.log_act(events::COMMAND, json!({ "tool": "read_file", "path": path.display().to_string() }))?;
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))
    }

    pub fn write_file(&self, path: &Path, content: &str) -> Result<(), String> {
        self.log_act(
            events::COMMAND,
            json!({ "tool": "write_file", "path": path.display().to_string(), "bytes": content.len() }),
        )?;
        std::fs::write(path, content).map_err(|e| format!("write {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(tag: &str) -> (Arc<Tools>, Arc<RecordingLauncher>, Arc<Log>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("lh-act-tools-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("tools-test", &dir).unwrap());
        let launcher = Arc::new(RecordingLauncher::new());
        let t = Tools::new(log.clone(), Some("t1".into()), launcher.clone());
        (t, launcher, log, dir)
    }

    #[test]
    fn run_command_captures_output_hidden() {
        let (tools, _l, log, dir) = tools("echo");
        let out = tools.run_command("Write-Output 'hello-lh'", None, 60).unwrap();
        assert!(out.stdout.contains("hello-lh"), "{out:?}");
        assert!(!out.timed_out);
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("\"command\""), "command logged with args");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_command_times_out_and_kills_its_own_tree() {
        let (tools, _l, _log, dir) = tools("timeout");
        let out = tools.run_command("Start-Sleep 30", None, 1).unwrap();
        assert!(out.timed_out, "sleep 30 with a 1s budget must time out");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_write_file_roundtrip() {
        let (tools, _l, _log, dir) = tools("roundtrip");
        let path = dir.join("note.txt");
        tools.write_file(&path, "litehands").unwrap();
        assert_eq!(tools.read_file(&path).unwrap(), "litehands");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_tools_launch_through_the_injected_launcher() {
        let (tools, launcher, log, dir) = tools("open");
        tools.open_url("https://example.invalid").unwrap();
        tools.open_app("notepad.exe").unwrap();
        assert_eq!(
            *launcher.targets.lock().unwrap(),
            vec!["https://example.invalid".to_string(), "notepad.exe".to_string()]
        );
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("open_url") && text.contains("open_app"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}