//! T5.4 local control API: LiteHands listens on 127.0.0.1 (default 7480)
//! with a bearer token in `%APPDATA%\LiteHands\token`.
//!
//! Routes: `POST /task`, `POST /halt`, `POST /resume`, `POST /confirm`,
//! `POST /mode`, `GET /state`, `GET /frame/<id>`, `GET /events` (SSE
//! streaming lh-log lines). Both the Tauri UI and LiteSuite use this API.
//!
//! Hand-rolled on purpose: four fixed routes, no framework dependency
//! (every dependency is an obstacle). Requests are read with
//! Content-Length only; `Transfer-Encoding: chunked` gets an honest 501.
//! The accept loop is non-blocking + polled so `stop()` is responsive.
//!
//! The task handler is injected and MUST be non-blocking (the app shell
//! runs [`crate::agent::AgentLoop::run_task`] on its own worker); a handler
//! that blocks would stall the API for every other caller.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use lh_act::safety::Safety;
use lh_log::Log;
use serde_json::json;

pub const DEFAULT_PORT: u16 = 7480;
/// 8 MiB: a theme image the user picks (POST /theme/image/<key>) rides in
/// the body; JSON bodies are far smaller.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// (task_id, transcript) → Result<(), String>. Must return immediately;
/// the handler owns task threading (D10: one task at a time is the loop's).
pub type TaskHandler = Arc<dyn Fn(String, String) -> Result<(), String> + Send + Sync>;

/// The mode strip (T5.3): what the UI/tray toggles and what /state reports.
/// Strings, not enums: the API stays a JSON contract the app's enums map to.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModeSnapshot {
    /// "off" (the microphone is not open) | "always" | "ptt" (lh-voice ListenMode).
    pub listen: String,
    /// "auto" | "confirm" (lh-act Mode).
    pub act: String,
    /// Backend kind name (basalt | openai_compatible | anthropic | claude_cli | cloud_openai).
    pub backend: String,
    /// T5.2 hard-step switch.
    pub hard_step_claude: bool,
    /// "video" | "screenshots" (motion::Vision): what a task's turns carry.
    #[serde(default = "video")]
    pub vision: String,
    /// The folder the user named for LiteHands' own files; a file anywhere
    /// else asks first, in every mode.
    #[serde(default)]
    pub work_folder: Option<String>,
    /// Whether the microphone is open NOW. Not the same as `listen`: a saved
    /// "always" with no speech server, or a headless start, has it closed.
    #[serde(default)]
    pub microphone: bool,
    /// Why speaking does not work, in plain words; None when it works or is
    /// simply switched off.
    #[serde(default)]
    pub speech: Option<String>,
}

fn video() -> String {
    "video".into()
}

/// Applies a mode change from a JSON body ({"listen"?, "act"?, "backend"?,
/// "hard_step_claude"?}) and returns the new snapshot. Injected by the app;
/// must be quick and non-blocking.
pub type ModeSetter =
    Arc<dyn Fn(serde_json::Value) -> Result<ModeSnapshot, String> + Send + Sync>;

/// Live per-monitor frames for the "what it sees" thumbnails (T5.3).
/// Injected by the app; JPEG bytes (the same bytes task input encodes).
pub trait FrameProvider: Send + Sync {
    fn monitor_ids(&self) -> Vec<u32>;
    fn latest_jpeg(&self, monitor: u32) -> Option<Vec<u8>>;
}

/// Answers the action waiting for a yes: (id it must be, yes?) → what was
/// answered, as JSON.
pub type ConfirmHandler =
    Arc<dyn Fn(Option<u64>, bool) -> Result<serde_json::Value, String> + Send + Sync>;
/// Ends a halt; refuses while the halted task is still ending.
pub type ResumeHandler = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;
/// The action waiting for a yes, as JSON, for `/state`.
pub type PendingProvider = Arc<dyn Fn() -> Option<serde_json::Value> + Send + Sync>;

/// Handlers the app injects beyond tasks and modes. A route whose handler
/// is absent answers 501.
#[derive(Clone, Default)]
pub struct Controls {
    pub confirm: Option<ConfirmHandler>,
    pub resume: Option<ResumeHandler>,
    pub pending: Option<PendingProvider>,
    /// The app's version (its own CARGO_PKG_VERSION), shown in the UI footer.
    pub version: Option<String>,
    /// Routes the app serves beyond these (theme, about, open, update).
    pub extra: Option<ExtraRoutes>,
    /// The modes as they are NOW, for `/state`. Without it `/state` serves the
    /// copy kept from the last `POST /mode`, which a change made elsewhere
    /// (the tray) never reaches: the window then showed the old mode again
    /// within five seconds, "Microphone off" while it was open.
    pub modes: Option<ModesProvider>,
}

/// The app's modes as they are now.
pub type ModesProvider = Arc<dyn Fn() -> ModeSnapshot + Send + Sync>;

/// An extra route's answer.
pub struct Reply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(status: u16, v: &serde_json::Value) -> Self {
        Self { status, content_type: "application/json", body: v.to_string().into_bytes() }
    }
}

/// (method, path without its query, body) -> the answer, or `None` for a
/// 404. Behind the same token as every route.
pub type ExtraRoutes = Arc<dyn Fn(&str, &str, &[u8]) -> Option<Reply> + Send + Sync>;

pub struct ControlApi {
    port: u16,
    token_path: PathBuf,
    token: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ControlApi {
    /// Bind 127.0.0.1, load-or-create the token, spawn the accept thread.
    /// `port: 0` picks an ephemeral port (tests); `token_path: None` uses
    /// `%APPDATA%\LiteHands\token`.
    pub fn start(
        log: Arc<Log>,
        safety: Arc<Safety>,
        task_handler: TaskHandler,
        port: u16,
        token_path: Option<PathBuf>,
    ) -> Result<Self, String> {
        Self::start_full(log, safety, task_handler, None, None, None, port, token_path, Controls::default())
    }

    /// Full start: the app shell injects the mode setter (T5.3 mode strip)
    /// and the frame provider (T5.3 thumbnails); both are optional, and the
    /// routes answer 501/404 honestly when absent.
    #[allow(clippy::too_many_arguments)]
    pub fn start_full(
        log: Arc<Log>,
        safety: Arc<Safety>,
        task_handler: TaskHandler,
        initial_modes: Option<ModeSnapshot>,
        mode_setter: Option<ModeSetter>,
        frame_provider: Option<Arc<dyn FrameProvider>>,
        port: u16,
        token_path: Option<PathBuf>,
        controls: Controls,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| format!("control api bind: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("control api nonblocking: {e}"))?;
        let actual_port = listener
            .local_addr()
            .map_err(|e| format!("control api local_addr: {e}"))?
            .port();

        let token_path = token_path.unwrap_or_else(default_token_path);
        let token = load_or_create_token(&token_path)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let token_field = token.clone(); // ServerState takes ownership below
        let state = Arc::new(ServerState {
            log,
            safety,
            task_handler,
            mode_setter,
            modes: Arc::new(Mutex::new(initial_modes)),
            frame_provider,
            controls,
            token,
            port: actual_port,
            shutdown: shutdown.clone(),
        });
        let handle = std::thread::Builder::new()
            .name("lh-control-api".into())
            .spawn(move || accept_loop(listener, state))
            .map_err(|e| format!("control api thread: {e}"))?;

        Ok(Self {
            port: actual_port,
            token_path,
            token: token_field,
            shutdown,
            handle: Some(handle),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn token_path(&self) -> &Path {
        &self.token_path
    }

    /// Signal the accept loop to stop and join it.
    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ControlApi {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ServerState {
    log: Arc<Log>,
    safety: Arc<Safety>,
    task_handler: TaskHandler,
    mode_setter: Option<ModeSetter>,
    modes: Arc<Mutex<Option<ModeSnapshot>>>,
    frame_provider: Option<Arc<dyn FrameProvider>>,
    controls: Controls,
    token: String,
    port: u16,
    shutdown: Arc<AtomicBool>,
}

fn default_token_path() -> PathBuf {
    lh_log::data_root().unwrap_or_else(|| std::env::temp_dir().join("LiteHands-test").join("LiteHands")).join("token")
}

/// Load the token or create one (32 hex chars, uuid v7 — local randomness
/// is enough for a loopback API whose file lives in the user's profile).
fn load_or_create_token(path: &Path) -> Result<String, String> {
    if path.is_file() {
        let token = std::fs::read_to_string(path)
            .map_err(|e| format!("token file {}: {e}", path.display()))?;
        let token = token.trim().to_string();
        if !token.is_empty() {
            return Ok(token);
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("token dir {}: {e}", parent.display()))?;
    }
    let token = uuid::Uuid::now_v7().simple().to_string();
    std::fs::write(path, token.as_bytes())
        .map_err(|e| format!("token file {}: {e}", path.display()))?;
    Ok(token)
}

fn accept_loop(listener: TcpListener, state: Arc<ServerState>) {
    loop {
        if state.shutdown.load(Ordering::SeqCst) {
            return;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let state = state.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_nonblocking(false);
                    let _ = handle_connection(stream, &state);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(POLL);
            }
            Err(e) => {
                eprintln!("lh-control-api accept: {e}");
                return;
            }
        }
    }
}

/// What a parsed request turned out to be.
enum Parsed {
    /// Client closed before sending anything.
    Closed,
    Chunked,
    TooLarge,
    Request { method: String, path: String, body: Vec<u8>, authorized: bool },
}

fn read_request(stream: &mut TcpStream, token: &str) -> Result<Parsed, String> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let mut b = [0u8; 1];
        match stream.read(&mut b) {
            Ok(0) => return Ok(Parsed::Closed),
            Ok(_) => buf.push(b[0]),
            Err(e) => return Err(format!("read head: {e}")),
        }
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if buf.len() > 64 * 1024 {
            return Err("request head too large".into());
        }
    }
    let head_end = buf.len();
    // The request line keeps its case (methods are matched uppercase);
    // header NAMES are lowercased for robust matching (hyper-style clients).
    let head_raw = String::from_utf8_lossy(&buf[..head_end]);
    let head = head_raw.to_lowercase();
    let mut raw_lines = head_raw.lines();
    let request_line = raw_lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut content_length = 0usize;
    let mut chunked = false;
    let mut authorized = false;
    for line in head.lines().skip(1) {
        if let Some(v) = line.strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        } else if line.starts_with("transfer-encoding:") && line.contains("chunked") {
            chunked = true;
        } else if let Some(v) = line.strip_prefix("authorization:") {
            if let Some(tok) = v.trim().strip_prefix("bearer ") {
                authorized = tok.trim() == token;
            }
        }
    }
    if chunked {
        return Ok(Parsed::Chunked);
    }
    if content_length > MAX_BODY_BYTES {
        return Ok(Parsed::TooLarge);
    }
    let mut body = vec![0u8; content_length];
    stream.read_exact(&mut body).map_err(|e| format!("read body: {e}"))?;
    Ok(Parsed::Request { method, path, body, authorized })
}

fn handle_connection(mut stream: TcpStream, state: &ServerState) -> Result<(), String> {
    let parsed = read_request(&mut stream, &state.token)?;
    let (method, path, body, authorized) = match parsed {
        Parsed::Closed => return Ok(()),
        Parsed::Chunked => {
            return respond(&mut stream, 501, &json!({ "error": "chunked requests are not accepted" }))
        }
        Parsed::TooLarge => {
            return respond(&mut stream, 413, &json!({ "error": "body exceeds 8 MiB" }))
        }
        Parsed::Request { method, path, body, authorized } => (method, path, body, authorized),
    };

    // CORS preflight (browsers): the Tauri webview and the LiteSuite panel
    // are cross-origin to this loopback API. The token is the auth; CORS
    // only lets those pages read the answer. Preflight never carries the
    // Authorization header, so this check runs before the auth gate.
    if method == "OPTIONS" {
        return respond_options(&mut stream);
    }

    // Route on the path without any query string (/frame/2?t=... cache bust).
    let route_path = path.split('?').next().unwrap_or(&path).to_string();

    // Auth gate: every route, including /state and the SSE stream.
    if !authorized {
        return respond(&mut stream, 401, &json!({ "error": "unauthorized" }));
    }

    let result = match (method.as_str(), route_path.as_str()) {
        ("POST", "/task") => route_task(&mut stream, state, &body),
        ("POST", "/halt") => {
            let already = state.safety.is_halted();
            let _ = state.safety.halt("control-api");
            respond(&mut stream, 200, &json!({ "ok": true, "halted": true, "already_halted": already }))
        }
        ("POST", "/resume") => match &state.controls.resume {
            None => respond(&mut stream, 501, &json!({ "error": "resume is not wired in this build" })),
            Some(resume) => match resume() {
                Ok(()) => respond(&mut stream, 200, &json!({ "ok": true, "halted": state.safety.is_halted() })),
                Err(e) => respond(&mut stream, 409, &json!({ "ok": false, "error": e })),
            },
        },
        ("POST", "/confirm") => route_confirm(&mut stream, state, &body),
        ("POST", "/mode") => route_mode(&mut stream, state, &body),
        ("GET", "/state") => respond(&mut stream, 200, &state_snapshot(state)),
        ("GET", p) if p.starts_with("/frame/") => {
            route_frame(&mut stream, state, &p["/frame/".len()..])
        }
        ("GET", "/events") => route_events(&mut stream, state),
        (m, p) => match state.controls.extra.as_ref().and_then(|extra| extra(m, p, &body)) {
            Some(r) => respond_bytes(&mut stream, r.status, reason(r.status), r.content_type, &r.body),
            None => respond(&mut stream, 404, &json!({ "error": "not found" })),
        },
    };
    // Route-level errors still deserve an answer, not a dead socket.
    if let Err(e) = result {
        let _ = respond(&mut stream, 400, &json!({ "error": e }));
    }
    Ok(())
}

fn route_task(stream: &mut TcpStream, state: &ServerState, body: &[u8]) -> Result<(), String> {
    let parsed: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("task body is not JSON: {e}"))?;
    let transcript = parsed
        .get("transcript")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "task body needs \"transcript\"".to_string())?;
    let task_id = parsed
        .get("task_id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
    // The handler must be non-blocking; its refusal (halted, busy) becomes
    // a 409 the caller can show, never an ok for a task that will not run.
    match (state.task_handler)(task_id.clone(), transcript.to_string()) {
        Ok(()) => respond(stream, 200, &json!({ "ok": true, "task_id": task_id })),
        Err(e) => respond(stream, 409, &json!({ "ok": false, "error": e })),
    }
}

/// SSE: stream lh-log lines appended from now on (live tail, not history).
fn route_events(stream: &mut TcpStream, state: &ServerState) -> Result<(), String> {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n";
    stream.write_all(head.as_bytes()).map_err(|e| format!("sse head: {e}"))?;
    stream.flush().ok();
    let mut offset = std::fs::metadata(state.log.path()).map(|m| m.len()).unwrap_or(0);
    let mut buf = String::new();
    loop {
        if state.shutdown.load(Ordering::SeqCst) {
            return Ok(());
        }
        let new_len =
            std::fs::metadata(state.log.path()).map(|m| m.len()).unwrap_or(0);
        if new_len > offset {
            use std::io::Seek;
            let mut file =
                std::fs::File::open(state.log.path()).map_err(|e| format!("sse open: {e}"))?;
            file.seek(std::io::SeekFrom::Start(offset))
                .map_err(|e| format!("sse seek: {e}"))?;
            let mut chunk = Vec::new();
            file.read_to_end(&mut chunk).ok();
            offset = new_len;
            buf.push_str(&String::from_utf8_lossy(&chunk));
            // Emit whole lines only.
            while let Some(pos) = buf.find('\n') {
                let line: String = buf.drain(..=pos).collect();
                let line = line.trim_end();
                if line.is_empty() {
                    continue;
                }
                let frame = format!("data: {line}\n\n");
                if stream.write_all(frame.as_bytes()).is_err() {
                    return Ok(()); // client gone
                }
                let _ = stream.flush();
            }
        } else {
            std::thread::sleep(POLL);
        }
    }
}

fn respond(stream: &mut TcpStream, status: u16, body: &serde_json::Value) -> Result<(), String> {
    let body = body.to_string();
    let reason = reason(status);
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{CORS}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body.as_bytes()))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("respond: {e}"))
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        _ => "OK",
    }
}

/// Shared CORS headers: loopback-only API, token is the auth (T5.5: the
/// LiteSuite panel loads the same bundle cross-origin).
const CORS: &str =
    "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: authorization, content-type\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS";

fn respond_options(stream: &mut TcpStream) -> Result<(), String> {
    let head = format!(
        "HTTP/1.1 204 No Content\r\n{CORS}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("respond options: {e}"))
}

fn respond_bytes(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    bytes: &[u8],
) -> Result<(), String> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{CORS}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(bytes))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("respond bytes: {e}"))
}

fn state_snapshot(state: &ServerState) -> serde_json::Value {
    let mut v = json!({
        "ok": true,
        "halted": state.safety.is_halted(),
        "port": state.port,
        "log_path": state.log.path().display().to_string(),
    });
    // The app's own word when it gives one; the kept copy otherwise.
    let live = state.controls.modes.as_ref().map(|now| now());
    if let Some(modes) = live.or_else(|| state.modes.lock().unwrap().clone()) {
        v["modes"] = serde_json::to_value(modes).unwrap_or_default();
    }
    if let Some(provider) = &state.frame_provider {
        v["monitors"] = json!(provider.monitor_ids());
    }
    if let Some(pending) = &state.controls.pending {
        v["pending"] = pending().unwrap_or(serde_json::Value::Null);
    }
    if let Some(version) = &state.controls.version {
        v["version"] = json!(version);
    }
    v
}

/// `{"yes": true|false, "id"?: n}`: 409 when nothing (or another action) is
/// waiting, so a stray yes is visible to the caller instead of lost.
fn route_confirm(stream: &mut TcpStream, state: &ServerState, body: &[u8]) -> Result<(), String> {
    let Some(confirm) = state.controls.confirm.clone() else {
        return respond(stream, 501, &json!({ "error": "confirm is not wired in this build" }));
    };
    let parsed: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("confirm body is not JSON: {e}"))?;
    let yes = parsed
        .get("yes")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| "confirm body needs \"yes\": true or false".to_string())?;
    let id = parsed.get("id").and_then(|v| v.as_u64());
    match confirm(id, yes) {
        Ok(answered) => respond(stream, 200, &json!({ "ok": true, "answered": answered })),
        Err(e) => respond(stream, 409, &json!({ "ok": false, "error": e })),
    }
}

fn route_mode(stream: &mut TcpStream, state: &ServerState, body: &[u8]) -> Result<(), String> {
    let Some(setter) = state.mode_setter.clone() else {
        return respond(stream, 501, &json!({ "error": "mode setting is not wired in this build" }));
    };
    let parsed: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("mode body is not JSON: {e}"))?;
    match setter(parsed) {
        Ok(snapshot) => {
            let v = serde_json::to_value(&snapshot).unwrap_or_default();
            *state.modes.lock().unwrap() = Some(snapshot);
            respond(stream, 200, &json!({ "ok": true, "modes": v }))
        }
        Err(e) => respond(stream, 400, &json!({ "ok": false, "error": e })),
    }
}

fn route_frame(stream: &mut TcpStream, state: &ServerState, id_str: &str) -> Result<(), String> {
    let Some(provider) = state.frame_provider.clone() else {
        return respond(stream, 404, &json!({ "error": "no frame provider is wired" }));
    };
    let Ok(id) = id_str.parse::<u32>() else {
        return respond(stream, 400, &json!({ "error": "frame id is not a number" }));
    };
    match provider.latest_jpeg(id) {
        Some(jpeg) => respond_bytes(stream, 200, "OK", "image/jpeg", &jpeg),
        None => respond(stream, 404, &json!({ "error": format!("no frame for monitor {id}") })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_log::Stage;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::Mutex;
    use std::time::Duration;

    #[test]
    fn token_is_created_once_and_reused() {
        let dir = std::env::temp_dir().join("lh-agent-control-token");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("token");
        let first = load_or_create_token(&path).unwrap();
        assert_eq!(first.len(), 32, "32 hex chars");
        let second = load_or_create_token(&path).unwrap();
        assert_eq!(first, second, "stable across calls");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Minimal HTTP/1.1 client: one request, read to EOF (server closes).
    fn http(port: u16, request_line: &str, token: Option<&str>, body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "{request_line}\r\nHost: 127.0.0.1\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        let resp = String::from_utf8_lossy(&resp).to_string();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, body.to_string())
    }

    fn start_test_api(
        tag: &str,
    ) -> (
        Arc<Log>,
        Arc<Safety>,
        Arc<Mutex<Vec<(String, String)>>>,
        ControlApi,
        std::path::PathBuf,
    ) {
        let dir = std::env::temp_dir().join(format!("lh-agent-control-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("control-test", &dir).unwrap());
        let safety = Safety::new(log.clone(), Some("t-control".into()));
        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls2 = calls.clone();
        let handler: TaskHandler = Arc::new(move |id, transcript| {
            calls2.lock().unwrap().push((id, transcript));
            Ok(())
        });
        let api =
            ControlApi::start(log.clone(), safety.clone(), handler, 0, Some(dir.join("token")))
                .unwrap();
        (log, safety, calls, api, dir)
    }

    /// The spec's curl checks, automated: /state JSON, wrong-token 401,
    /// /task reaches the handler, /halt logs a halt line, unknown → 404.
    #[test]
    fn routes_answer_with_auth_and_halt_logs() {
        let (log, safety, calls, mut api, dir) = start_test_api("routes");
        let port = api.port();
        let token = api.token().to_string();

        // GET /state with the right token: 200 JSON.
        let (status, body) = http(port, "GET /state HTTP/1.1", Some(&token), "");
        assert_eq!(status, 200);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["ok"], json!(true));
        assert_eq!(parsed["port"], json!(port));
        assert!(parsed["log_path"].is_string());

        // Wrong token: 401 (the spec's negative). No token: also 401.
        let (status, _) = http(port, "GET /state HTTP/1.1", Some("wrong-token"), "");
        assert_eq!(status, 401);
        let (status, _) = http(port, "GET /state HTTP/1.1", None, "");
        assert_eq!(status, 401);

        // POST /task reaches the handler with (task_id, transcript).
        let (status, body) = http(
            port,
            "POST /task HTTP/1.1",
            Some(&token),
            r#"{"task_id":"t-1","transcript":"hello"}"#,
        );
        assert_eq!(status, 200);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["task_id"], json!("t-1"));
        assert_eq!(
            *calls.lock().unwrap(),
            vec![("t-1".to_string(), "hello".to_string())]
        );

        // POST /task without a transcript: 400, not a dead socket.
        let (status, _) = http(port, "POST /task HTTP/1.1", Some(&token), "{}");
        assert_eq!(status, 400);

        // Unknown route: 404.
        let (status, _) = http(port, "GET /nope HTTP/1.1", Some(&token), "");
        assert_eq!(status, 404);

        // POST /halt: 200, safety halted, and a halt line in the log.
        let (status, body) = http(port, "POST /halt HTTP/1.1", Some(&token), "");
        assert_eq!(status, 200);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["halted"], json!(true));
        assert!(safety.is_halted());
        let log_text = std::fs::read_to_string(log.path()).unwrap();
        assert!(log_text.contains("halt"), "halt line in log: {log_text}");

        api.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SSE /events: frames new lh-log lines as `data:` records.
    #[test]
    fn sse_events_streams_new_log_lines() {
        let (log, _safety, _calls, mut api, dir) = start_test_api("sse");
        let port = api.port();
        let token = api.token().to_string();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream
            .write_all(
                format!(
                    "GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        // Let the server enter its tail loop, then emit a line after it.
        std::thread::sleep(Duration::from_millis(250));
        let _ = log.emit(Stage::Task, "sse-probe", json!({ "n": 7 }));
        let mut acc = String::new();
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if acc.contains("sse-probe") {
                        break;
                    }
                }
                Err(_) => break, // read timeout: the line never arrived
            }
        }
        assert!(acc.contains("data: "), "sse framing present: {}", &acc[..acc.len().min(120)]);
        assert!(acc.contains("sse-probe"), "log line streamed: {acc}");
        api.stop();
        std::thread::sleep(Duration::from_millis(200));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A mode changed outside the API (the tray does that) must show in
    /// `/state`. Up to 2.0.0 `/state` served a copy from the last `POST /mode`:
    /// after "Listen: Always" from the tray the window showed "off" again.
    #[test]
    fn state_serves_the_modes_as_they_are_now_not_a_kept_copy() {
        let dir = std::env::temp_dir().join("lh-agent-control-live-modes");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("control-live-modes", &dir).unwrap());
        let safety = Safety::new(log.clone(), Some("t-live".into()));
        let handler: TaskHandler = Arc::new(|_, _| Ok(()));
        let start = ModeSnapshot {
            listen: "off".into(),
            act: "confirm".into(),
            backend: "basalt".into(),
            hard_step_claude: false,
            vision: "video".into(), work_folder: None, microphone: false, speech: None,
        };
        // The app's state, which the tray changes without the API knowing.
        let app = Arc::new(Mutex::new(start.clone()));
        let now = app.clone();
        let controls = Controls { modes: Some(Arc::new(move || now.lock().unwrap().clone())), ..Controls::default() };
        let mut api = ControlApi::start_full(log, safety, handler, Some(start), None, None, 0, Some(dir.join("token")), controls).unwrap();
        let (port, token) = (api.port(), api.token().to_string());
        let listen = || {
            let (status, body) = http(port, "GET /state HTTP/1.1", Some(&token), "");
            assert_eq!(status, 200);
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["modes"]["listen"].clone()
        };
        assert_eq!(listen(), json!("off"));
        app.lock().unwrap().listen = "always".into();
        assert_eq!(listen(), json!("always"), "the microphone was opened from the tray: /state says so");
        api.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// T5.3 additions: /mode applies via the injected setter, /state carries
    /// modes + monitors, /frame serves provider bytes, OPTIONS preflights.
    #[test]
    fn mode_frame_and_cors_routes() {
        let dir = std::env::temp_dir().join("lh-agent-control-extras");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("control-extras", &dir).unwrap());
        let safety = Safety::new(log.clone(), Some("t-extras".into()));
        let handler: TaskHandler = Arc::new(|_, _| Ok(()));

        // A tiny fake app state: modes behind a mutex, one fake frame.
        let modes = Arc::new(Mutex::new(ModeSnapshot {
            listen: "always".into(),
            act: "auto".into(),
            backend: "basalt".into(),
            hard_step_claude: false,
            vision: "video".into(), work_folder: None, microphone: false, speech: None,
        }));
        let modes2 = modes.clone();
        let setter: ModeSetter = Arc::new(move |body| {
            let mut m = modes2.lock().unwrap();
            if let Some(v) = body.get("listen").and_then(|v| v.as_str()) {
                if v != "always" && v != "ptt" {
                    return Err(format!("bad listen: {v}"));
                }
                m.listen = v.to_string();
            }
            Ok(m.clone())
        });
        struct FakeFrames;
        impl FrameProvider for FakeFrames {
            fn monitor_ids(&self) -> Vec<u32> {
                vec![7]
            }
            fn latest_jpeg(&self, m: u32) -> Option<Vec<u8>> {
                // ASCII on purpose: the test reader is lossy text.
                (m == 7).then(|| b"LHFAKE".to_vec())
            }
        }

        let mut api = ControlApi::start_full(
            log.clone(),
            safety,
            handler,
            Some(ModeSnapshot {
                listen: "always".into(),
                act: "auto".into(),
                backend: "basalt".into(),
                hard_step_claude: false,
                vision: "video".into(), work_folder: None, microphone: false, speech: None,
            }),
            Some(setter),
            Some(Arc::new(FakeFrames)),
            0,
            Some(dir.join("token")),
            Controls::default(),
        )
        .unwrap();
        let port = api.port();
        let token = api.token().to_string();

        // /state carries modes + monitors.
        let (status, body) = http(port, "GET /state HTTP/1.1", Some(&token), "");
        assert_eq!(status, 200);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["modes"]["listen"], json!("always"));
        assert_eq!(parsed["monitors"], json!([7]));

        // POST /mode applies and echoes the snapshot.
        let (status, body) =
            http(port, "POST /mode HTTP/1.1", Some(&token), r#"{"listen":"ptt"}"#);
        assert_eq!(status, 200);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["modes"]["listen"], json!("ptt"));

        // Bad value: 400 with the setter's message.
        let (status, _) = http(port, "POST /mode HTTP/1.1", Some(&token), r#"{"listen":"shout"}"#);
        assert_eq!(status, 400);

        // /frame serves the provider's bytes (query string ignored).
        let (status, body) = http(port, "GET /frame/7?t=1 HTTP/1.1", Some(&token), "");
        assert_eq!(status, 200);
        assert_eq!(body, "LHFAKE");
        // Unknown monitor: 404. Bad id: 400.
        let (status, _) = http(port, "GET /frame/8 HTTP/1.1", Some(&token), "");
        assert_eq!(status, 404);
        let (status, _) = http(port, "GET /frame/x HTTP/1.1", Some(&token), "");
        assert_eq!(status, 400);

        // CORS: OPTIONS preflight answers 204 without a token; the response
        // carries the allow headers.
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream
            .write_all(
                b"OPTIONS /mode HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://tauri.localhost\r\nAccess-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: authorization\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        let resp = String::from_utf8_lossy(&resp).to_string();
        assert!(resp.starts_with("HTTP/1.1 204"), "preflight: {resp}");
        assert!(
            resp.contains("Access-Control-Allow-Origin: *"),
            "preflight CORS: {resp}"
        );

        api.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// /confirm answers only a waiting action (409 otherwise), /resume ends a
    /// halt or says why not, and /state shows what is waiting.
    #[test]
    fn confirm_and_resume_routes() {
        let dir = std::env::temp_dir().join("lh-agent-control-confirm");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("control-confirm", &dir).unwrap());
        let safety = Safety::new(log.clone(), None);
        let waiting = Arc::new(Mutex::new(Some(json!({ "id": 4, "summary": "Left click at 1, 2" }))));
        let answers = Arc::new(Mutex::new(Vec::new()));
        let (w1, w2, a1) = (waiting.clone(), waiting.clone(), answers.clone());
        let resume_safety = safety.clone();
        let busy = Arc::new(Mutex::new(true));
        let busy2 = busy.clone();
        let controls = Controls {
            confirm: Some(Arc::new(move |id, yes| {
                let mut w = w1.lock().unwrap();
                let Some(p) = w.clone() else { return Err("nothing is waiting for a yes".into()) };
                if id.is_some_and(|id| Some(id) != p["id"].as_u64()) {
                    return Err("another action is waiting".into());
                }
                a1.lock().unwrap().push(yes);
                *w = None;
                Ok(p)
            })),
            resume: Some(Arc::new(move || {
                if *busy2.lock().unwrap() {
                    return Err("the halted task is still ending".into());
                }
                resume_safety.resume("control-api")
            })),
            pending: Some(Arc::new(move || w2.lock().unwrap().clone())),
            version: Some("9.8.7".into()),
            extra: Some(Arc::new(|m, p, body| {
                (m == "POST" && p == "/echo").then(|| Reply { status: 200, content_type: "image/png", body: body.to_vec() })
            })),
            modes: None,
        };
        let mut api = ControlApi::start_full(
            log, safety.clone(), Arc::new(|_, _| Ok(())), None, None, None, 0, Some(dir.join("token")), controls,
        )
        .unwrap();
        let (port, token) = (api.port(), api.token().to_string());

        let (_, body) = http(port, "GET /state HTTP/1.1", Some(&token), "");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["pending"]["id"], json!(4));
        assert_eq!(parsed["version"], json!("9.8.7"), "the app's version, for the footer");
        let (status, body) = http(port, "POST /echo HTTP/1.1", Some(&token), "abc");
        assert_eq!((status, body.as_str()), (200, "abc"), "an extra route answers with its own bytes");
        let (status, _) = http(port, "POST /echo HTTP/1.1", None, "abc");
        assert_eq!(status, 401, "extra routes sit behind the token too");
        let (status, _) = http(port, "POST /nothing HTTP/1.1", Some(&token), "");
        assert_eq!(status, 404, "an extra handler's None is a 404");

        let (status, _) = http(port, "POST /confirm HTTP/1.1", Some(&token), r#"{"yes":true,"id":5}"#);
        assert_eq!(status, 409, "an answer for another action");
        let (status, _) = http(port, "POST /confirm HTTP/1.1", Some(&token), r#"{"id":4}"#);
        assert_eq!(status, 400, "no yes/no given");
        let (status, body) = http(port, "POST /confirm HTTP/1.1", Some(&token), r#"{"yes":true,"id":4}"#);
        assert_eq!(status, 200, "{body}");
        assert_eq!(*answers.lock().unwrap(), vec![true]);
        let (status, _) = http(port, "POST /confirm HTTP/1.1", Some(&token), r#"{"yes":true}"#);
        assert_eq!(status, 409, "nothing waiting any more");
        let (_, body) = http(port, "GET /state HTTP/1.1", Some(&token), "");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(parsed["pending"].is_null(), "{parsed}");

        safety.halt("test").unwrap();
        let (status, _) = http(port, "POST /resume HTTP/1.1", Some(&token), "");
        assert_eq!(status, 409, "refused while the task is ending");
        assert!(safety.is_halted());
        *busy.lock().unwrap() = false;
        let (status, body) = http(port, "POST /resume HTTP/1.1", Some(&token), "");
        assert_eq!(status, 200, "{body}");
        assert!(!safety.is_halted());

        api.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}