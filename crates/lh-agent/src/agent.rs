//! T5.1 the agent loop: turn = {latest perception parts + transcript} →
//! `Backend::stream_chat` (WS0) with the WS3 tool set → execute tool calls
//! (Confirm mode waits) → feed results back, with fresh screenshots → repeat
//! until the model ends the task, `halt`, or [`MAX_ROUNDS`]. One task at a
//! time (D10). Logs `task_start`/`task_end`, and one `model/turn_end` per
//! turn carrying the model's text (the harness reads answers from it).
//!
//! Perception (T2.4): every screenshot goes with the text
//! `layout::describe` writes for it, and the model answers points in that
//! screenshot's pixels (see `toolset`). After each round of tools the loop
//! takes new screenshots and sends them as a user message; older
//! screenshots in the history are replaced by a short note so the context
//! does not grow by a full set of images per round.
//!
//! Threading: `run_task` is a blocking call — the app shell runs it on a
//! worker. A halt does not wait for the model: the turn's stream is polled
//! for at most [`HALT_POLL`] at a time and dropped on halt, which closes the
//! connection and so stops the server generating.
//!
//! Hard-step escalation (T5.2): with `hard_step_claude` ON and an escalation
//! backend configured, the task's turns route to the escalation backend;
//! OFF by default means the primary backend runs everything.

use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use base64::Engine as _;
use futures_util::StreamExt;
use lh_act::actions::ActionRunner;
use lh_act::lh_perceive::{layout, monitors::Monitor};
use lh_act::safety::Safety;
use lh_act::tools::Tools;
use lh_log::{Log, Outcome, Stage, events};
use litetui_backends::backend::Backend;
use litetui_backends::event::{Event, StopReason, TurnId};
use litetui_backends::request::{ChatRequest, ContentPart, ImageUrl, Message, Role, ToolCall, ToolSpec};
use serde_json::json;

use crate::toolset::{self, Screen};

/// One monitor's screenshot as the model is sent it.
#[derive(Clone, Debug, PartialEq)]
pub struct Shot {
    pub monitor: Monitor,
    /// Image size in pixels (downscaled from the monitor).
    pub w: u32,
    pub h: u32,
    pub png: Vec<u8>,
}

impl Shot {
    fn screen(&self) -> Screen {
        Screen { monitor: self.monitor, w: self.w, h: self.h }
    }
}

/// Takes a fresh screenshot of every monitor. The app passes the real
/// capture; tests pass fakes.
pub type Screens = Arc<dyn Fn() -> Result<Vec<Shot>, String> + Send + Sync>;

/// One task request: the spoken/typed transcript plus the latest perception.
pub struct TaskInput {
    pub task_id: String,
    /// The user's request (spoken transcript or typed chat).
    pub transcript: String,
    /// Latest "what it sees": one screenshot per monitor.
    pub shots: Vec<Shot>,
    /// System prompt override; None = the built-in default.
    pub system: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TaskOutcome {
    /// The model ended the turn without more tool calls.
    Completed { text: String },
    /// Halt won (Shift+Esc, spoken stop, control API): no more tools ran.
    Halted,
    /// The turn failed (backend error, bad stop reason, stream truncation,
    /// round limit, no model to talk to).
    Failed { reason: String },
}

/// Which model id goes in each request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelChoice {
    /// The id the user set.
    Named(String),
    /// Ask the server (`GET {base_url}/v1/models`) at the start of each task:
    /// Basalt and other one-model servers name the model they have loaded,
    /// and an engine swap is picked up without touching settings.
    Served { base_url: String },
}

impl From<&str> for ModelChoice {
    fn from(name: &str) -> Self {
        ModelChoice::Named(name.to_string())
    }
}

impl From<String> for ModelChoice {
    fn from(name: String) -> Self {
        ModelChoice::Named(name)
    }
}

/// Longest a halt can go unnoticed while the model is thinking.
const HALT_POLL: Duration = Duration::from_millis(20);
/// Rounds of tool calls one task may take before it is stopped.
pub const MAX_ROUNDS: usize = 40;
/// Pause after a round of tools before the new screenshots, so the screen
/// has reacted.
const SETTLE: Duration = Duration::from_millis(400);

const DEFAULT_SYSTEM: &str = "You are LiteHands, a local computer-use agent on Windows. \
You see each monitor as a screenshot; the text before each screenshot names the monitor. \
Give every point as {monitor, x, y} in the pixels of that monitor's screenshot. \
Act through tools: point, click, double_click, drag, scroll, type, key, draw, \
run_command, open_app, open_url, read_file, write_file. Work in small steps; after \
your tools run you are sent new screenshots, so check them before the next step. \
Never invent coordinates you have not seen. End the task by answering in plain text.";

pub struct AgentLoop {
    primary: Arc<dyn Backend>,
    escalation: Option<Arc<dyn Backend>>,
    hard_step_claude: bool,
    runner: Arc<ActionRunner>,
    tools: Arc<Tools>,
    safety: Arc<Safety>,
    log: Arc<Log>,
    model: ModelChoice,
    runtime: Arc<tokio::runtime::Runtime>,
    busy: Arc<AtomicBool>,
    screens: Option<Screens>,
    /// Where each backend's requests go when that is off this machine, for
    /// the `cloud/call` lines: (primary, escalation).
    cloud: (Option<String>, Option<String>),
}

impl AgentLoop {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        primary: Arc<dyn Backend>,
        escalation: Option<Arc<dyn Backend>>,
        hard_step_claude: bool,
        runner: Arc<ActionRunner>,
        tools: Arc<Tools>,
        safety: Arc<Safety>,
        log: Arc<Log>,
        model: impl Into<ModelChoice>,
    ) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .enable_io()
            .build()
            .map_err(|e| format!("tokio runtime: {e}"))?;
        Ok(Self {
            primary,
            escalation,
            hard_step_claude,
            runner,
            tools,
            safety,
            log,
            model: model.into(),
            runtime: Arc::new(runtime),
            busy: Arc::new(AtomicBool::new(false)),
            screens: None,
            cloud: (None, None),
        })
    }

    /// Use one busy flag across loops: when settings swap the loop, a task
    /// still running on the old one keeps the new one from starting a second.
    pub fn sharing_busy(mut self, busy: Arc<AtomicBool>) -> Self {
        self.busy = busy;
        self
    }

    /// Where fresh screenshots come from after each round of tools. Without
    /// it the model works from the task's first screenshots only.
    pub fn with_screens(mut self, screens: Screens) -> Self {
        self.screens = Some(screens);
        self
    }

    /// The endpoints that are off this machine, so every request to one is
    /// logged as `cloud/call` (the offline proof counts those lines).
    pub fn with_cloud_endpoints(mut self, primary: Option<String>, escalation: Option<String>) -> Self {
        self.cloud = (primary, escalation);
        self
    }

    /// Run exactly one task (D10). Blocking; the caller owns the thread.
    pub fn run_task(&self, input: TaskInput) -> Result<TaskOutcome, String> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err("one task at a time (D10): a task is already running".to_string());
        }
        // The driving indicator is on exactly while a task may send input.
        self.runner.set_driving(true);
        let result = self.run_task_inner(input);
        self.runner.set_driving(false);
        self.busy.store(false, Ordering::SeqCst);
        result
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn run_task_inner(&self, input: TaskInput) -> Result<TaskOutcome, String> {
        let task_id = input.task_id.as_str();
        let start_ms = lh_log::unix_now_millis();
        let _ = self.log.emit_task(
            task_id,
            Stage::Task,
            events::TASK_START,
            json!({
                "transcript_len": input.transcript.chars().count(),
                "image_count": input.shots.len(),
                "model": match &self.model {
                    ModelChoice::Named(m) => m.clone(),
                    ModelChoice::Served { base_url } => format!("served by {base_url}"),
                },
            }),
        );
        // Before anything goes out: a halted LiteHands asks no server anything.
        if self.safety.is_halted() {
            return Ok(self.finish(task_id, start_ms, 0, TaskOutcome::Halted));
        }
        let model = match self.model_id() {
            Ok(model) => model,
            Err(reason) => return Ok(self.finish(task_id, start_ms, 0, TaskOutcome::Failed { reason })),
        };

        let system = input.system.as_deref().unwrap_or(DEFAULT_SYSTEM);
        let mut messages = vec![Message::system(system)];
        let mut parts = screen_parts(&input.shots);
        parts.push(ContentPart::Text { text: input.transcript.clone() });
        messages.push(Message::user_parts(parts));
        let mut screens: Vec<Screen> = input.shots.iter().map(Shot::screen).collect();

        let specs: Vec<ToolSpec> = toolset::tool_specs();
        let mut rounds = 0usize;

        loop {
            if self.safety.is_halted() {
                return Ok(self.finish(task_id, start_ms, rounds, TaskOutcome::Halted));
            }
            if rounds >= MAX_ROUNDS {
                let reason = format!("stopped after {MAX_ROUNDS} rounds of tools without an answer");
                return Ok(self.finish(task_id, start_ms, rounds, TaskOutcome::Failed { reason }));
            }

            // T5.2 hard-step switch: ON + escalation configured → the
            // escalation backend runs the task's turns.
            let (backend, cloud) = match (&self.escalation, self.hard_step_claude) {
                (Some(escalation), true) => (escalation, &self.cloud.1),
                _ => (&self.primary, &self.cloud.0),
            };
            let _ = self.log.emit_task(
                task_id,
                Stage::Model,
                events::REQUEST,
                json!({ "turn": rounds, "backend": backend.name(), "model": model }),
            );
            if let Some(url) = cloud {
                let _ = self.log.cloud_call("POST", url);
            }

            let turn_id = TurnId::next();
            let req = ChatRequest {
                turn_id: Some(turn_id),
                model: model.clone(),
                messages: messages.clone(),
                tools: specs.clone(),
                ..Default::default()
            };
            let (events, halted) = self.drain_turn(backend, req, turn_id);
            if halted {
                return Ok(self.finish(task_id, start_ms, rounds, TaskOutcome::Halted));
            }

            let mut text = String::new();
            let mut calls: BTreeMap<usize, (Option<String>, Option<String>, String)> = BTreeMap::new();
            let mut stop: Option<StopReason> = None;
            for ev in events {
                match ev {
                    Event::TextDelta { text: t } => text.push_str(&t),
                    Event::ReasoningDelta { .. } => {} // not history; not logged in v1
                    Event::ToolCall(d) => {
                        let entry = calls.entry(d.index).or_insert((None, None, String::new()));
                        if let Some(id) = d.call_id {
                            entry.0 = Some(id);
                        }
                        if let Some(name) = d.name {
                            entry.1 = Some(name);
                        }
                        entry.2.push_str(&d.arguments_delta);
                    }
                    Event::TurnEnd { stop_reason, .. } => stop = Some(stop_reason),
                    Event::Error { message } => {
                        return Ok(self.finish(task_id, start_ms, rounds, TaskOutcome::Failed { reason: message }));
                    }
                }
            }

            let Some(stop_reason) = stop else {
                // WS0 contract: a stream ends with exactly one terminal event.
                let reason = "stream ended without a terminal event".to_string();
                return Ok(self.finish(task_id, start_ms, rounds, TaskOutcome::Failed { reason }));
            };
            let _ = self.log.emit_task(
                task_id,
                Stage::Model,
                events::TURN_END,
                json!({
                    "turn": rounds,
                    "stop_reason": format!("{stop_reason:?}"),
                    "text": text,
                    "tool_calls": calls.len(),
                }),
            );

            match stop_reason {
                StopReason::EndTurn => {
                    return Ok(self.finish(task_id, start_ms, rounds, TaskOutcome::Completed { text }));
                }
                StopReason::ToolUse => {
                    if calls.is_empty() {
                        let reason = "ToolUse stop but the model sent no tool calls".to_string();
                        return Ok(self.finish(task_id, start_ms, rounds, TaskOutcome::Failed { reason }));
                    }
                    let tool_calls: Vec<ToolCall> = calls
                        .into_values()
                        .map(|(id, name, args)| ToolCall {
                            id: id.unwrap_or_else(|| format!("call-{}", uuid::Uuid::now_v7())),
                            name: name.unwrap_or_else(|| "unknown".to_string()),
                            arguments: args,
                        })
                        .collect();
                    messages.push(Message {
                        role: Role::Assistant,
                        content: if text.is_empty() { vec![] } else { vec![ContentPart::Text { text: text.clone() }] },
                        tool_calls: tool_calls.clone(),
                        tool_call_id: None,
                    });
                    for call in &tool_calls {
                        if self.safety.is_halted() {
                            return Ok(self.finish(task_id, start_ms, rounds, TaskOutcome::Halted));
                        }
                        let result = toolset::execute_tool(&self.runner, &self.tools, &screens, call);
                        let failed = result.starts_with("error:");
                        let _ = self.log.emit_task(
                            task_id,
                            Stage::Model,
                            "tool_call",
                            json!({ "name": call.name, "failed": failed }),
                        );
                        messages.push(Message::tool_result(&call.id, result));
                    }
                    rounds += 1;
                    if let Some(fresh) = self.fresh_screens(task_id) {
                        if !fresh.is_empty() {
                            strip_images(&mut messages);
                            let mut parts = vec![ContentPart::Text {
                                text: "The screens after your last tools:".to_string(),
                            }];
                            parts.extend(screen_parts(&fresh));
                            messages.push(Message::user_parts(parts));
                            screens = fresh.iter().map(Shot::screen).collect();
                        }
                    }
                }
                other => {
                    let reason = format!("turn ended with stop reason {other:?}");
                    return Ok(self.finish(task_id, start_ms, rounds, TaskOutcome::Failed { reason }));
                }
            }
        }
    }

    /// New screenshots after a round, once the screen has settled. `None`
    /// when there is no capture or a halt came first.
    fn fresh_screens(&self, task_id: &str) -> Option<Vec<Shot>> {
        let screens = self.screens.as_ref()?;
        let deadline = std::time::Instant::now() + SETTLE;
        while std::time::Instant::now() < deadline {
            if self.safety.is_halted() {
                return None;
            }
            std::thread::sleep(HALT_POLL);
        }
        match screens() {
            Ok(shots) => Some(shots),
            Err(e) => {
                let _ = self.log.emit_task(task_id, Stage::Perceive, "capture_error", json!({ "error": e }));
                None
            }
        }
    }

    fn model_id(&self) -> Result<String, String> {
        match &self.model {
            ModelChoice::Named(model) => Ok(model.clone()),
            ModelChoice::Served { base_url } => self.runtime.block_on(served_model(base_url)),
        }
    }

    /// Collect one turn's events; the flag is true when a halt cut it short.
    fn drain_turn(&self, backend: &Arc<dyn Backend>, req: ChatRequest, turn_id: TurnId) -> (Vec<Event>, bool) {
        self.runtime.block_on(async {
            let mut stream = backend.stream_chat(req);
            let mut events = Vec::new();
            loop {
                if self.safety.is_halted() {
                    // Dropping the stream is what stops it (WS0 polls its
                    // cancel flag only between server events); cancel is for
                    // the backend's own bookkeeping.
                    backend.cancel(turn_id);
                    return (events, true);
                }
                match tokio::time::timeout(HALT_POLL, stream.next()).await {
                    Err(_) => {} // nothing yet: look at the halt flag again
                    Ok(None) => break,
                    Ok(Some(ev)) => {
                        let terminal = matches!(ev, Event::TurnEnd { .. } | Event::Error { .. });
                        events.push(ev);
                        if terminal {
                            break;
                        }
                    }
                }
            }
            (events, self.safety.is_halted())
        })
    }

    fn finish(&self, task_id: &str, start_ms: i64, rounds: usize, outcome: TaskOutcome) -> TaskOutcome {
        // The schema's words (lh_log::Outcome): the harness reads them.
        let word = match &outcome {
            TaskOutcome::Completed { .. } => Outcome::Pass,
            TaskOutcome::Halted => Outcome::Halted,
            TaskOutcome::Failed { .. } => Outcome::Fail,
        };
        let mut data = json!({
            "outcome": word.as_str(),
            "rounds": rounds,
            "duration_ms": lh_log::unix_now_millis() - start_ms,
        });
        match &outcome {
            TaskOutcome::Completed { text } => data["text_chars"] = json!(text.chars().count()),
            TaskOutcome::Failed { reason } => data["reason"] = json!(reason),
            TaskOutcome::Halted => {}
        }
        let _ = self.log.emit_task(task_id, Stage::Task, events::TASK_END, data);
        outcome
    }
}

/// The text naming each monitor, then its screenshot.
fn screen_parts(shots: &[Shot]) -> Vec<ContentPart> {
    shots
        .iter()
        .flat_map(|shot| {
            [
                ContentPart::Text { text: layout::describe(&shot.monitor, shot.w, shot.h) },
                ContentPart::ImageUrl {
                    image_url: ImageUrl {
                        url: format!(
                            "data:image/png;base64,{}",
                            base64::engine::general_purpose::STANDARD.encode(&shot.png)
                        ),
                    },
                },
            ]
        })
        .collect()
}

/// Replace every image already in the history with a short note: only the
/// newest screenshots stay.
fn strip_images(messages: &mut [Message]) {
    for message in messages.iter_mut() {
        for part in message.content.iter_mut() {
            if matches!(part, ContentPart::ImageUrl { .. }) {
                *part = ContentPart::Text { text: "[older screenshot removed]".to_string() };
            }
        }
    }
}

/// The id of the model a one-model server has loaded: the first entry of
/// `GET {base}/v1/models`. Never loads anything; a GET only reads.
async fn served_model(base_url: &str) -> Result<String, String> {
    let trimmed = base_url.trim_end_matches('/');
    let url = if trimmed.ends_with("/v1") { format!("{trimmed}/models") } else { format!("{trimmed}/v1/models") };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| format!("HTTP client: {e}"))?;
    let reply = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("the model server at {base_url} does not answer: {e}"))?;
    let body: serde_json::Value =
        reply.json().await.map_err(|e| format!("{url} sent something that is not JSON: {e}"))?;
    body["data"][0]["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{url} lists no model"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(id: u32, w: u32, h: u32) -> Shot {
        let monitor = Monitor { id, left: 0, top: 0, width: w * 2, height: h * 2, primary: id == 0, scale: 1.0 };
        Shot { monitor, w, h, png: vec![0x89, b'P', b'N', b'G'] }
    }

    #[test]
    fn each_screenshot_follows_the_text_that_names_its_monitor() {
        let parts = screen_parts(&[shot(0, 100, 50), shot(1, 80, 40)]);
        assert_eq!(parts.len(), 4);
        let ContentPart::Text { text } = &parts[0] else { panic!("text first") };
        assert!(text.contains("monitor 0") && text.contains("100x50"), "{text}");
        assert!(matches!(&parts[1], ContentPart::ImageUrl { image_url } if image_url.url.starts_with("data:image/png;base64,")));
        let ContentPart::Text { text } = &parts[2] else { panic!("text before the second image") };
        assert!(text.contains("monitor 1"), "{text}");
    }

    #[test]
    fn strip_images_keeps_the_text() {
        let mut messages = vec![Message::user_parts(screen_parts(&[shot(0, 10, 10)]))];
        strip_images(&mut messages);
        assert!(messages[0].content.iter().all(|p| matches!(p, ContentPart::Text { .. })));
        assert_eq!(messages[0].content.len(), 2);
    }

    /// A one-shot HTTP server on a free port answering with `body`.
    fn serve_once(body: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn served_model_reads_the_loaded_id() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let base = serve_once(r#"{"object":"list","data":[{"id":"Qwen4-35B-A3B-NVFP4-070-mtp1207"}]}"#);
        assert_eq!(rt.block_on(served_model(&base)).unwrap(), "Qwen4-35B-A3B-NVFP4-070-mtp1207");
        let empty = serve_once(r#"{"object":"list","data":[]}"#);
        assert!(rt.block_on(served_model(&format!("{empty}/v1"))).unwrap_err().contains("lists no model"));
        // A closed port: an error that says so, quickly.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let err = rt.block_on(served_model(&format!("http://127.0.0.1:{closed}"))).unwrap_err();
        assert!(err.contains("does not answer"), "{err}");
    }
}
