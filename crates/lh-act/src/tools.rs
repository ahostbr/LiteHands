//! Commands and tools (T3.4): the fixed set the model can call.
//!
//! `run_command` (PowerShell, hidden window, cwd + timeout, output
//! captured), `open_app`, `open_url`, `read_file`, `write_file`. Each is
//! logged with its args. Secrets are NOT guarded in v1 (D10) — recorded here
//! so nobody forgets it was a decision, not an oversight.

use std::{
    io::Read,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use lh_log::{Log, Stage, events};
use serde_json::json;

use crate::safety::Safety;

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

/// The process tree of one running command. Windows adds every process the
/// command starts to the job, so ending the job ends all of them. The job is
/// NOT killed when the handle closes: an app the command opened on purpose
/// outlives a command that finished normally.
struct Job(windows_sys::Win32::Foundation::HANDLE);

impl Job {
    fn holding(child: &Child) -> Result<Self, String> {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
        let job = Job(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) });
        if job.0.is_null() {
            return Err(format!("CreateJobObjectW: {}", std::io::Error::last_os_error()));
        }
        if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
            return Err(format!("AssignProcessToJobObject: {}", std::io::Error::last_os_error()));
        }
        Ok(job)
    }

    fn kill(&self) {
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1) };
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

/// Collects a pipe on its own thread. Read as it arrives, so output written
/// before a kill, or while a grandchild still holds the pipe, is not lost.
struct PipeReader {
    bytes: Arc<Mutex<Vec<u8>>>,
    thread: std::thread::JoinHandle<()>,
}

impl PipeReader {
    fn start(mut pipe: impl Read + Send + 'static) -> Self {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let sink = bytes.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Self { bytes, thread }
    }

    /// What arrived, waiting at most `grace` for the pipe to close.
    fn finish(self, grace: Duration) -> String {
        let deadline = Instant::now() + grace;
        while !self.thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        String::from_utf8_lossy(&self.bytes.lock().unwrap()).into_owned()
    }
}

pub struct Tools {
    log: Arc<Log>,
    safety: Arc<Safety>,
    task_id: Option<String>,
    launcher: Arc<dyn Launcher>,
}

impl Tools {
    pub fn new(
        log: Arc<Log>,
        safety: Arc<Safety>,
        task_id: Option<String>,
        launcher: Arc<dyn Launcher>,
    ) -> Arc<Self> {
        Arc::new(Self { log, safety, task_id, launcher })
    }

    /// Log one action, or refuse it because of a halt. The effect follows
    /// outside the gate: starting a process can take long enough to hold up
    /// the halt line.
    fn log_act(&self, event: &str, data: serde_json::Value) -> Result<(), String> {
        self.safety.act(|| {
            match &self.task_id {
                Some(task_id) => self.log.emit_task(task_id, Stage::Act, event, data),
                None => self.log.emit(Stage::Act, event, data),
            }
            .map_err(|e| format!("log {event}: {e}"))
        })
    }

    /// PowerShell, hidden window, cwd + timeout, output captured. A timeout
    /// or a halt ends the command and every process it started.
    pub fn run_command(&self, command: &str, cwd: Option<&Path>, timeout_s: u64) -> Result<ToolOutput, String> {
        self.log_act(
            events::COMMAND,
            json!({ "command": command, "cwd": cwd.map(|c| c.display().to_string()), "timeout_s": timeout_s }),
        )?;
        let mut cmd = Command::new("powershell.exe");
        // Windows PowerShell writes the OEM code page to a pipe by default.
        let command = format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; {command}");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &command]);
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd
            // Never the app's own stdin: the harness sends `panic` on it.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn powershell: {e}"))?;

        let job = match Job::holding(&child) {
            Ok(job) => job,
            Err(e) => {
                // A command that could not be stopped must not run.
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let stdout = PipeReader::start(child.stdout.take().ok_or("stdout pipe missing")?);
        let stderr = PipeReader::start(child.stderr.take().ok_or("stderr pipe missing")?);

        let deadline = Instant::now() + Duration::from_secs(timeout_s);
        let mut timed_out = false;
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|e| format!("wait: {e}"))? {
                break status;
            }
            let halted = self.safety.check();
            timed_out = Instant::now() >= deadline;
            if halted.is_err() || timed_out {
                job.kill();
                let status = child.wait().map_err(|e| format!("wait: {e}"))?;
                halted?;
                break status;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let grace = Duration::from_millis(500);
        Ok(ToolOutput {
            stdout: stdout.finish(grace),
            stderr: stderr.finish(grace),
            code: status.code(),
            timed_out,
        })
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
        let safety = Safety::new(log.clone(), Some("t1".into()));
        let t = Tools::new(log.clone(), safety, Some("t1".into()), launcher.clone());
        (t, launcher, log, dir)
    }

    /// A command that starts a hidden, long-lived grandchild, writes its pid
    /// to `pid_file`, then sleeps.
    fn sleeper_with_grandchild(pid_file: &Path) -> String {
        format!(
            "$p = Start-Process ping.exe -ArgumentList '-n','120','127.0.0.1' -NoNewWindow -PassThru; \
             Set-Content -LiteralPath '{}' -Value $p.Id; Start-Sleep 120",
            pid_file.display()
        )
    }

    fn wait_for_pid(pid_file: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let text = std::fs::read_to_string(pid_file).unwrap_or_default();
            if let Ok(pid) = text.trim().trim_start_matches('\u{feff}').parse() {
                return pid;
            }
            assert!(Instant::now() < deadline, "the grandchild never started");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn process_is_running(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return false;
            }
            let running = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
            CloseHandle(handle);
            running
        }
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
    fn run_command_keeps_non_ascii_output() {
        let (tools, _l, _log, dir) = tools("utf8");
        let out = tools.run_command("Write-Output ([string][char]0xE9 + 'A')", None, 60).unwrap();
        assert!(out.stdout.contains("éA"), "{out:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_command_times_out_and_kills_its_own_tree() {
        let (tools, _l, _log, dir) = tools("timeout");
        let pid_file = dir.join("pid.txt");
        let out = tools.run_command(&sleeper_with_grandchild(&pid_file), None, 10).unwrap();
        assert!(out.timed_out, "a 120 s sleep with a 10 s budget must time out");
        assert!(!process_is_running(wait_for_pid(&pid_file)), "the grandchild died with it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn halt_stops_a_running_command_and_its_tree() {
        let (tools, _l, _log, dir) = tools("halt");
        let pid_file = dir.join("pid.txt");
        let command = sleeper_with_grandchild(&pid_file);
        let tools2 = tools.clone();
        let running = std::thread::spawn(move || tools2.run_command(&command, None, 120));
        let pid = wait_for_pid(&pid_file);
        assert!(process_is_running(pid));

        let halted = Instant::now();
        tools.safety.halt("test").unwrap();
        let err = running.join().unwrap().unwrap_err();
        assert!(err.contains("halted"), "{err}");
        assert!(halted.elapsed() < Duration::from_secs(2), "took {:?}", halted.elapsed());
        assert!(!process_is_running(pid), "the grandchild died with it");

        // And nothing new starts while halted.
        assert!(tools.run_command("Write-Output 1", None, 5).unwrap_err().contains("halted"));
        assert!(tools.open_app("notepad.exe").is_err());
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