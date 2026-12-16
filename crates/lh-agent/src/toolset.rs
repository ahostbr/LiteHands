//! T5.1's tool surface: the WS3 tool set as OpenAI-style function specs, and
//! the dispatch glue from a model tool call to lh-act's `ActionRunner` /
//! `Tools`.
//!
//! Confirm mode (T3.5/D6): clicks and typing gate inside `ActionRunner`;
//! the side-effecting tools that are not input actions (run_command,
//! open_app, open_url, write_file) gate here through
//! `ActionRunner::wait_for_confirm`. read_file is read-only and never gates.
//!
//! Every executed tool's own act lines are logged by lh-act (WS3); the loop
//! adds one model-stage `tool_call` line per call (name + outcome).

use std::path::Path;
use std::sync::Arc;

use lh_act::actions::ActionRunner;
use lh_act::input::Button;
use lh_act::tools::Tools;
use litetui_backends::request::ToolCall;
use litetui_backends::request::ToolSpec;
use serde_json::{json, Value};

/// Cap on what a tool result may put back into the model's context.
const RESULT_CAP: usize = 8000;
/// Default and maximum run_command timeout (seconds).
const DEFAULT_TIMEOUT_S: u64 = 60;
const MAX_TIMEOUT_S: u64 = 300;

pub fn default_run_command_timeout() -> u64 {
    DEFAULT_TIMEOUT_S
}

/// The fixed tool set the model can call (T5.1 / WS3).
pub fn tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "point".into(),
            description: "Move the mouse pointer to a screen coordinate (virtual desktop space, pixels).".into(),
            parameters: json!({
                "type": "object",
                "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } },
                "required": ["x", "y"],
            }),
        },
        ToolSpec {
            name: "click".into(),
            description: "Click at a screen coordinate. button defaults to \"left\"; also \"right\", \"middle\".".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                },
                "required": ["x", "y"],
            }),
        },
        ToolSpec {
            name: "type".into(),
            description: "Type text with the keyboard (Unicode).".into(),
            parameters: json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
            }),
        },
        ToolSpec {
            name: "scroll".into(),
            description: "Scroll the mouse wheel. Positive = up/away, negative = down/toward.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "amount": { "type": "integer" } },
                "required": ["amount"],
            }),
        },
        ToolSpec {
            name: "run_command".into(),
            description: "Run a PowerShell command (hidden window, cwd + timeout, output captured).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string" },
                    "timeout_s": { "type": "integer" },
                },
                "required": ["command"],
            }),
        },
        ToolSpec {
            name: "open_app".into(),
            description: "Open an application or file by path/program name (ShellExecute).".into(),
            parameters: json!({
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"],
            }),
        },
        ToolSpec {
            name: "open_url".into(),
            description: "Open a URL in the default browser.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "url": { "type": "string" } },
                "required": ["url"],
            }),
        },
        ToolSpec {
            name: "read_file".into(),
            description: "Read a UTF-8 text file from disk.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
            }),
        },
        ToolSpec {
            name: "write_file".into(),
            description: "Write UTF-8 text to a file on disk (overwrites).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                },
                "required": ["path", "content"],
            }),
        },
    ]
}

fn parse_button(args: &Value) -> Result<Button, String> {
    match args.get("button").and_then(|b| b.as_str()) {
        None => Ok(Button::Left),
        Some("left") => Ok(Button::Left),
        Some("right") => Ok(Button::Right),
        Some("middle") => Ok(Button::Middle),
        Some(other) => Err(format!("unknown button {other:?}")),
    }
}

fn cap(s: String) -> String {
    if s.chars().count() > RESULT_CAP {
        let head: String = s.chars().take(RESULT_CAP).collect();
        format!("{head}\n…[truncated at {RESULT_CAP} chars]")
    } else {
        s
    }
}

/// Execute one model tool call; returns the text fed back as the tool
/// result. Errors become result text (the model sees and can react); they
/// are never silently swallowed.
pub fn execute_tool(runner: &Arc<ActionRunner>, tools: &Arc<Tools>, call: &ToolCall) -> String {
    match execute_inner(runner, tools, call) {
        Ok(s) => s,
        Err(e) => format!("error: {e}"),
    }
}

fn execute_inner(
    runner: &Arc<ActionRunner>,
    tools: &Arc<Tools>,
    call: &ToolCall,
) -> Result<String, String> {
    let args: Value = match serde_json::from_str(&call.arguments) {
        Ok(v) => v,
        Err(e) => return Err(format!("tool arguments are not valid JSON: {e}")),
    };
    let num = |key: &str| -> Result<i64, String> {
        args.get(key)
            .and_then(|v| v.as_i64())
            .ok_or_else(|| format!("error: {key} is missing or not an integer"))
    };
    let text = |key: &str| -> Result<String, String> {
        args.get(key)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("error: {key} is missing or not a string"))
    };
    let gate = |kind: &str, summary: String| runner.wait_for_confirm(kind, &summary);

    match call.name.as_str() {
        "point" => {
            let (x, y) = (num("x")?, num("y")?);
            runner.point(x as i32, y as i32).map(|_| "ok".to_string())
        }
        "click" => {
            let (x, y) = (num("x")?, num("y")?);
            let button = parse_button(&args)?;
            runner.click(x as i32, y as i32, button).map(|_| "ok".to_string())
        }
        "type" => {
            let t = text("text")?;
            runner.type_text(&t).map(|_| "ok".to_string())
        }
        "scroll" => {
            let amount = num("amount")?;
            runner.scroll(amount as i32).map(|_| "ok".to_string())
        }
        "run_command" => {
            let command = text("command")?;
            gate("run_command", format!("run {command}"))?;
            let cwd = args
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from);
            let timeout_s = args
                .get("timeout_s")
                .and_then(|v| v.as_u64())
                .unwrap_or(DEFAULT_TIMEOUT_S)
                .min(MAX_TIMEOUT_S);
            match tools.run_command(&command, cwd.as_deref(), timeout_s) {
                Ok(out) => {
                    if out.timed_out {
                        Err(format!("command timed out after {timeout_s}s"))
                    } else {
                        let mut s = format!("exit: {:?}\n", out.code);
                        if !out.stdout.trim().is_empty() {
                            s += &format!("stdout:\n{}\n", out.stdout);
                        }
                        if !out.stderr.trim().is_empty() {
                            s += &format!("stderr:\n{}\n", out.stderr);
                        }
                        Ok(cap(s))
                    }
                }
                Err(e) => Err(e),
            }
        }
        "open_app" => {
            let name = text("name")?;
            gate("open_app", format!("open {name}"))?;
            tools.open_app(&name).map(|_| "ok".to_string())
        }
        "open_url" => {
            let url = text("url")?;
            gate("open_url", format!("open {url}"))?;
            tools.open_url(&url).map(|_| "ok".to_string())
        }
        "read_file" => {
            let path = text("path")?;
            tools.read_file(Path::new(&path)).map(cap)
        }
        "write_file" => {
            let (path, content) = (text("path")?, text("content")?);
            gate("write_file", format!("write {path}"))?;
            tools
                .write_file(Path::new(&path), &content)
                .map(|_| "ok".to_string())
        }
        other => Err(format!("unknown tool: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_act::actions::Mode;
    use lh_act::input::RecordingBackend;
    use lh_act::safety::Safety;
    use lh_act::tools::{RecordingLauncher, Tools};
    use lh_log::Log;

    fn harness(tag: &str, mode: Mode) -> (Arc<ActionRunner>, Arc<Tools>, Arc<RecordingBackend>) {
        let dir = std::env::temp_dir().join(format!("lh-agent-toolset-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("toolset-test", &dir).unwrap());
        let backend = Arc::new(RecordingBackend::new());
        let safety = Safety::new(log.clone(), Some("t-tools".into()));
        let runner = ActionRunner::new(backend.clone(), safety.clone(), log.clone(), None, mode);
        let tools = Tools::new(log, safety, None, Arc::new(RecordingLauncher::new()));
        (runner, tools, backend)
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall { id: "c1".into(), name: name.into(), arguments: args.to_string() }
    }

    #[test]
    fn act_tools_dispatch_to_the_runner() {
        let (runner, tools, backend) = harness("act", Mode::Auto);
        assert_eq!(execute_tool(&runner, &tools, &call("point", json!({"x": 10, "y": 20}))), "ok");
        assert_eq!(
            execute_tool(&runner, &tools, &call("click", json!({"x": 1, "y": 2, "button": "right"}))),
            "ok"
        );
        assert_eq!(execute_tool(&runner, &tools, &call("type", json!({"text": "hi"}))), "ok");
        assert_eq!(
            backend.names(),
            vec!["mouse_move", "mouse_move", "mouse_down", "mouse_up", "char", "char"]
        );
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-agent-toolset-act"));
    }

    #[test]
    fn errors_become_result_text_not_panics() {
        let (runner, tools, _backend) = harness("err", Mode::Auto);
        let bad = execute_tool(&runner, &tools, &call("point", json!({"x": "ten"})));
        assert!(bad.starts_with("error:"), "{bad}");
        let unknown = execute_tool(&runner, &tools, &call("teleport", json!({})));
        assert!(unknown.contains("unknown tool"), "{unknown}");
        let not_json = ToolCall { id: "c".into(), name: "point".into(), arguments: "{oops".into() };
        assert!(execute_tool(&runner, &tools, &not_json).starts_with("error:"));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-agent-toolset-err"));
    }

    #[test]
    fn confirm_mode_gates_commands_too() {
        let dir = std::env::temp_dir().join("lh-agent-toolset-confirm");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("toolset-confirm", &dir).unwrap());
        let safety = Safety::new(log.clone(), None);
        let runner = ActionRunner::new(
            Arc::new(RecordingBackend::new()),
            safety.clone(),
            log.clone(),
            None,
            Mode::Confirm,
        );
        let tools = Tools::new(log, safety.clone(), None, Arc::new(RecordingLauncher::new()));
        // No "yes" coming: the gate blocks until halt drops it, exactly like
        // a queued click in WS3.
        let handle = std::thread::spawn(move || {
            execute_tool(&runner, &tools, &call("run_command", json!({"command": "echo hi"})))
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        safety.halt("test").unwrap();
        let out = handle.join().unwrap();
        assert!(out.starts_with("error:"), "gate dropped by halt: {out}");
        assert!(out.contains("halted"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}