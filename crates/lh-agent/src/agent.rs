//! T5.1 the agent loop: turn = {latest perception parts + transcript} →
//! `Backend::stream_chat` (WS0) with the WS3 tool set → execute tool calls
//! (Confirm mode waits) → feed results back → repeat until the model ends
//! the task or `halt`. One task at a time (D10). Logs `task_start`/`task_end`.
//!
//! Threading: `run_task` is a blocking call — the app shell (Tauri) runs it
//! on a worker. Inside one turn, events are drained on a feeder thread that
//! `block_on`s the backend stream on the loop's tokio runtime; the main
//! thread polls events and, on halt, calls `Backend::cancel` (WS0: cancel
//! ends a stuck stream with `Event::Error`).
//!
//! Hard-step escalation (T5.2): with `hard_step_claude` ON and an escalation
//! backend configured, the task's turns route to the escalation backend;
//! OFF by default means the primary backend runs everything. (Interpretation
//! flagged to Sentinel: the sub-plan does not define "hard step" further;
//! routing whole tasks is the honest v1 reading of the switch.)

use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

use base64::Engine as _;
use futures_util::StreamExt;
use lh_act::actions::ActionRunner;
use lh_act::safety::Safety;
use lh_act::tools::Tools;
use lh_log::{Log, Stage, events};
use litetui_backends::backend::Backend;
use litetui_backends::event::{Event, StopReason, TurnId};
use litetui_backends::request::{
    ChatRequest, ContentPart, ImageUrl, Message, ToolCall, ToolSpec,
};
use serde_json::json;

use crate::toolset;

/// One task request: the spoken/typed transcript plus the latest perception.
pub struct TaskInput {
    pub task_id: String,
    /// The user's request (spoken transcript or typed chat).
    pub transcript: String,
    /// Latest "what it sees": PNG bytes per monitor (lh-perceive frames).
    pub images: Vec<Vec<u8>>,
    /// System prompt override; None = the built-in default.
    pub system: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TaskOutcome {
    /// The model ended the turn without more tool calls.
    Completed { text: String },
    /// Halt won (Shift+Esc, spoken stop, control API): no more tools ran.
    Halted,
    /// The turn failed (backend error, bad stop reason, stream truncation).
    Failed { reason: String },
}

const DEFAULT_SYSTEM: &str = "You are LiteHands, a local computer-use agent on Windows. \
You see the screen as images and act through tools: point, click, type, scroll, \
run_command, open_app, open_url, read_file, write_file. Work in small steps, check \
the screen after acting, and end the task by answering or stating completion in plain text. \
Never invent coordinates you have not seen.";

pub struct AgentLoop {
    primary: Arc<dyn Backend>,
    escalation: Option<Arc<dyn Backend>>,
    hard_step_claude: bool,
    runner: Arc<ActionRunner>,
    tools: Arc<Tools>,
    safety: Arc<Safety>,
    log: Arc<Log>,
    model: String,
    runtime: Arc<tokio::runtime::Runtime>,
    busy: AtomicBool,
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
        model: String,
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
            model,
            runtime: Arc::new(runtime),
            busy: AtomicBool::new(false),
        })
    }

    /// Run exactly one task (D10). Blocking; the caller owns the thread.
    pub fn run_task(&self, input: TaskInput) -> Result<TaskOutcome, String> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err("one task at a time (D10): a task is already running".to_string());
        }
        let result = self.run_task_inner(input);
        self.busy.store(false, Ordering::SeqCst);
        result
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn run_task_inner(&self, input: TaskInput) -> Result<TaskOutcome, String> {
        let start_ms = lh_log::unix_now_millis();
        let _ = self.log.emit_task(
            &input.task_id,
            Stage::Task,
            events::TASK_START,
            json!({
                "transcript_len": input.transcript.chars().count(),
                "image_count": input.images.len(),
                "model": self.model,
            }),
        );

        let system = input.system.as_deref().unwrap_or(DEFAULT_SYSTEM);
        let mut messages = vec![Message::system(system)];
        let mut parts: Vec<ContentPart> = input
            .images
            .iter()
            .map(|png| ContentPart::ImageUrl {
                image_url: ImageUrl {
                    url: format!(
                        "data:image/png;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(png)
                    ),
                },
            })
            .collect();
        parts.push(ContentPart::Text { text: input.transcript.clone() });
        messages.push(Message::user_parts(parts));

        let specs: Vec<ToolSpec> = toolset::tool_specs();
        let mut turns = 0usize;

        loop {
            if self.safety.is_halted() {
                return Ok(self.finish(&input.task_id, start_ms, turns, TaskOutcome::Halted));
            }

            // T5.2 hard-step switch: ON + escalation configured → the
            // escalation backend runs the task's turns.
            let backend = if self.hard_step_claude {
                self.escalation.as_ref().unwrap_or(&self.primary)
            } else {
                &self.primary
            };

            let turn_id = TurnId::next();
            let req = ChatRequest {
                turn_id: Some(turn_id),
                model: self.model.clone(),
                messages: messages.clone(),
                tools: specs.clone(),
                ..Default::default()
            };
            let (events, halted) = self.drain_turn(backend, req, turn_id);
            if halted {
                return Ok(self.finish(&input.task_id, start_ms, turns, TaskOutcome::Halted));
            }

            let mut text = String::new();
            let mut calls: BTreeMap<usize, (Option<String>, Option<String>, String)> =
                BTreeMap::new();
            let mut terminal: Option<(StopReason, String)> = None;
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
                    Event::TurnEnd { stop_reason, .. } => terminal = Some((stop_reason, String::new())),
                    Event::Error { message } => {
                        return Ok(self
                            .finish(
                                &input.task_id,
                                start_ms,
                                turns,
                                TaskOutcome::Failed { reason: message },
                            ));
                    }
                }
            }

            let Some((stop_reason, _)) = terminal else {
                // WS0 contract: a stream ends with exactly one terminal event.
                return Ok(self.finish(
                    &input.task_id,
                    start_ms,
                    turns,
                    TaskOutcome::Failed {
                        reason: "stream ended without a terminal event".to_string(),
                    },
                ));
            };

            match stop_reason {
                StopReason::EndTurn => {
                    if !text.is_empty() {
                        let _ = self.log.emit(
                            Stage::Model,
                            "assistant_text",
                            json!({ "turn": turns, "text": text }),
                        );
                        messages.push(Message::assistant(&text));
                    }
                    return Ok(self.finish(
                        &input.task_id,
                        start_ms,
                        turns,
                        TaskOutcome::Completed { text },
                    ));
                }
                StopReason::ToolUse => {
                    if calls.is_empty() {
                        return Ok(self.finish(
                            &input.task_id,
                            start_ms,
                            turns,
                            TaskOutcome::Failed {
                                reason: "ToolUse stop but the model sent no tool calls".to_string(),
                            },
                        ));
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
                        role: litetui_backends::request::Role::Assistant,
                        content: if text.is_empty() {
                            vec![]
                        } else {
                            vec![ContentPart::Text { text: text.clone() }]
                        },
                        tool_calls: tool_calls.clone(),
                        tool_call_id: None,
                    });
                    for call in &tool_calls {
                        if self.safety.is_halted() {
                            return Ok(
                                self.finish(&input.task_id, start_ms, turns, TaskOutcome::Halted)
                            );
                        }
                        let result = toolset::execute_tool(&self.runner, &self.tools, call);
                        let failed = result.starts_with("error:");
                        let _ = self.log.emit(
                            Stage::Model,
                            "tool_call",
                            json!({ "name": call.name, "failed": failed }),
                        );
                        messages.push(Message::tool_result(&call.id, result));
                    }
                    turns += 1;
                }
                other => {
                    return Ok(self.finish(
                        &input.task_id,
                        start_ms,
                        turns,
                        TaskOutcome::Failed {
                            reason: format!("turn ended with stop reason {other:?}"),
                        },
                    ));
                }
            }
        }
    }

    /// Drain one turn: a feeder thread `block_on`s the stream and forwards
    /// events; this thread polls them and cancels on halt (WS0: cancel ends
    /// a stuck stream with `Event::Error`, which unblocks the feeder).
    fn drain_turn(
        &self,
        backend: &Arc<dyn Backend>,
        req: ChatRequest,
        turn_id: TurnId,
    ) -> (Vec<Event>, bool) {
        let (tx, rx) = mpsc::channel();
        let mut stream = backend.stream_chat(req);
        let rt = self.runtime.clone();
        let safety = self.safety.clone();
        let feeder = std::thread::spawn(move || {
            rt.block_on(async {
                loop {
                    if safety.is_halted() {
                        break;
                    }
                    match stream.next().await {
                        Some(ev) => {
                            let terminal = matches!(ev, Event::TurnEnd { .. } | Event::Error { .. });
                            if tx.send(ev).is_err() {
                                break;
                            }
                            if terminal {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            });
        });

        let mut events = Vec::new();
        let mut cancelled = false;
        loop {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(ev) => {
                    let terminal = matches!(ev, Event::TurnEnd { .. } | Event::Error { .. });
                    events.push(ev);
                    if terminal {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if self.safety.is_halted() && !cancelled {
                        backend.cancel(turn_id);
                        cancelled = true;
                    }
                }
            }
        }
        let _ = feeder.join();
        (events, self.safety.is_halted())
    }

    fn finish(
        &self,
        task_id: &str,
        start_ms: i64,
        turns: usize,
        outcome: TaskOutcome,
    ) -> TaskOutcome {
        let outcome_name = match &outcome {
            TaskOutcome::Completed { .. } => "completed",
            TaskOutcome::Halted => "halted",
            TaskOutcome::Failed { .. } => "failed",
        };
        let mut data = json!({
            "outcome": outcome_name,
            "turns": turns,
            "duration_ms": lh_log::unix_now_millis() - start_ms,
        });
        match &outcome {
            TaskOutcome::Completed { text } => {
                data["text_chars"] = json!(text.chars().count());
            }
            TaskOutcome::Failed { reason } => {
                data["reason"] = json!(reason);
            }
            TaskOutcome::Halted => {}
        }
        let _ = self.log.emit_task(task_id, Stage::Task, events::TASK_END, data);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_input_shape_is_sane() {
        // Compile-shape guard: the fields the app shell will fill.
        let input = TaskInput {
            task_id: "t1".into(),
            transcript: "open explorer".into(),
            images: vec![vec![0x89, b'P', b'N', b'G']],
            system: None,
        };
        assert_eq!(input.task_id, "t1");
    }
}