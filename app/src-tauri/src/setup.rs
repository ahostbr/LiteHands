//! The first-start page's side of the control API: where LiteHands thinks.
//!
//! `GET  /setup`         what is set, whether it can answer, which local model servers answer now
//! `POST /setup/try`     one real question to the model that is being set up; the answer or the error
//! `POST /setup/use`     keep the choice (the key goes into Windows' credential store)
//! `POST /setup/forget`  remove a kept key
//!
//! Looking for local servers only ever reads `GET /v1/models`: it starts
//! nothing and loads nothing. "Try it" does send a request, and with a server
//! that loads models on demand (LM Studio, Ollama) that loads the model the
//! user picked; that is their own pick on their own PC.
//!
//! A key is never logged and never sent back: the page only learns whether one
//! is kept. An error text is cleaned of the key before it leaves.

use std::sync::Arc;
use std::time::Duration;

use lh_agent::agent::{ModelChoice, ask_once};
use lh_agent::backend::{BackendKind, BackendSettings, build_backend};
use lh_agent::control::Reply;
use litetui_backends::request::{ContentPart, ImageUrl};
use serde_json::{Value, json};

use crate::runtime::{DEFAULT_BASALT_URL, Runtime, parse_backend_kind};

/// The local model servers the page looks for: name, address, backend kind.
pub const LOCAL_SERVERS: [(&str, &str, &str); 4] = [
    ("Basalt", DEFAULT_BASALT_URL, "basalt"),
    ("LM Studio", "http://127.0.0.1:1234", "openai_compatible"),
    ("Ollama", "http://127.0.0.1:11434", "openai_compatible"),
    ("llama.cpp", "http://127.0.0.1:8080", "openai_compatible"),
];

/// The backends a user can pick as the model that sees the screen. The Claude
/// CLI is not one of them: it cannot see pictures (lh_agent::backend).
pub const PICKABLE: [&str; 4] = ["basalt", "openai_compatible", "anthropic", "cloud_openai"];

fn models_url(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.ends_with("/v1") { format!("{trimmed}/models") } else { format!("{trimmed}/v1/models") }
}

/// The model names a server lists at `GET {base}/v1/models`. A read only.
pub fn models_at(base: &str, key: Option<&str>, timeout: Duration) -> Result<Vec<String>, String> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| format!("{e}"))?;
    let url = models_url(base);
    rt.block_on(async {
        let client = reqwest::Client::builder().timeout(timeout).build().map_err(|e| e.to_string())?;
        let mut req = client.get(&url);
        if let Some(k) = key.filter(|k| !k.is_empty()) {
            req = req.bearer_auth(k);
        }
        let res = req.send().await.map_err(|_| format!("nothing answers at {base}"))?;
        if !res.status().is_success() {
            return Err(format!("{base} answered {}", res.status().as_u16()));
        }
        // (This reqwest is built without its json feature: read the text.)
        let text = res.text().await.map_err(|_| format!("{base} broke off its answer"))?;
        let body: Value = serde_json::from_str(&text).map_err(|_| format!("{base} did not answer like a model server"))?;
        let names: Vec<String> =
            body["data"].as_array().map(|a| a.iter().filter_map(|m| m["id"].as_str().map(str::to_string)).collect()).unwrap_or_default();
        Ok(names)
    })
}

/// Every local server from [`LOCAL_SERVERS`] that answers now, asked side by side.
pub fn find_servers() -> Vec<Value> {
    let asked: Vec<_> = LOCAL_SERVERS
        .iter()
        .map(|&(name, base, kind)| {
            std::thread::spawn(move || {
                models_at(base, None, Duration::from_millis(1200)).ok().map(|models| json!({ "name": name, "base_url": base, "backend": kind, "models": models }))
            })
        })
        .collect();
    asked.into_iter().filter_map(|t| t.join().ok().flatten()).collect()
}

/// The choice a request names, with the key from the request or else the kept one.
struct Choice {
    kind: BackendKind,
    kind_name: String,
    base_url: Option<String>,
    model: Option<String>,
    key: Option<String>,
    /// The key came with this request (so `use` has to keep it).
    new_key: bool,
}

fn text_of(v: &Value, name: &str) -> Option<String> {
    v[name].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn choice(body: &[u8]) -> Result<Choice, String> {
    let v: Value = serde_json::from_slice(body).map_err(|_| "the request is not JSON".to_string())?;
    let kind_name = text_of(&v, "backend").ok_or("say which backend")?;
    if !PICKABLE.contains(&kind_name.as_str()) {
        return Err(format!("{kind_name} cannot be the model that sees the screen"));
    }
    let kind = parse_backend_kind(&kind_name)?;
    let typed = text_of(&v, "key");
    let new_key = typed.is_some();
    let base_url = text_of(&v, "base_url");
    // No key typed: the kept one, if it was typed for this very address.
    let key = typed.or_else(|| crate::secrets::key(&kind_name, base_url.as_deref()));
    Ok(Choice { kind, base_url, model: text_of(&v, "model"), key, new_key, kind_name })
}

fn backend_settings(c: &Choice) -> BackendSettings {
    BackendSettings {
        kind: c.kind,
        base_url: c.base_url.clone(),
        model: c.model.clone(),
        api_key: c.key.clone(),
        vision: true,
        // A test picture is all "Try it" sends.
        video: false,
        hard_step_claude: false,
    }
}

fn model_choice(c: &Choice) -> Result<ModelChoice, String> {
    match (&c.model, c.kind) {
        (Some(m), _) => Ok(ModelChoice::Named(m.clone())),
        (None, BackendKind::Basalt) => Ok(ModelChoice::Served { base_url: c.base_url.clone().unwrap_or_else(|| DEFAULT_BASALT_URL.to_string()) }),
        (None, _) => Err("name the model".to_string()),
    }
}

/// Never let a key out in an error text.
fn clean(text: String, key: Option<&str>) -> String {
    match key.filter(|k| k.len() >= 6) {
        Some(k) => text.replace(k, "(the key)"),
        None => text,
    }
}

/// A drawn test picture: a red square on a dark ground, as a data URL.
fn test_picture() -> Result<String, String> {
    use base64::Engine as _;
    let (w, h) = (96u32, 96u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let inside = (24..72).contains(&x) && (24..72).contains(&y);
            rgba.extend_from_slice(if inside { &[220, 30, 30, 255] } else { &[20, 22, 28, 255] });
        }
    }
    let png = crate::runtime::encode_png(&rgba, w, h)?;
    Ok(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)))
}

/// One real question with one picture, to the model that is being set up.
fn try_it(c: &Choice) -> Result<Value, String> {
    let backend = build_backend(&backend_settings(c))?;
    let parts = vec![
        ContentPart::Text { text: "This is a test. What colour is the square in the picture? Answer in one short sentence.".into() },
        ContentPart::ImageUrl { image_url: ImageUrl { url: test_picture()? } },
    ];
    let answer = ask_once(&backend, &model_choice(c)?, parts, None, Some(300))?;
    if answer.text.trim().is_empty() {
        return Err(format!("{} answered, but with no words. Is it a model that reads pictures?", answer.model));
    }
    Ok(json!({ "ok": true, "answer": answer.text.trim(), "model": answer.model, "ms": answer.ms }))
}

/// Whether the saved choice can answer now, and if not, why, in plain words.
pub fn readiness(rt: &Runtime) -> (bool, String) {
    let s = rt.settings.lock().unwrap().clone();
    let has_key = |kind: &str, env: &str| crate::secrets::has_key(kind, s.base_url.as_deref()) || std::env::var_os(env).is_some_and(|v| !v.is_empty());
    let named = s.model.as_deref().is_some_and(|m| !m.trim().is_empty());
    match parse_backend_kind(&s.backend) {
        Ok(BackendKind::Basalt) => {
            let base = s.base_url.clone().unwrap_or_else(|| DEFAULT_BASALT_URL.to_string());
            match models_at(&base, None, Duration::from_millis(1200)) {
                Ok(m) if !m.is_empty() => (true, String::new()),
                Ok(_) => (false, format!("The model server at {base} has no model loaded.")),
                Err(_) => (false, format!("No model server answers at {base}.")),
            }
        }
        Ok(BackendKind::OpenAiCompatible) => match (&s.base_url, named) {
            (None, _) => (false, "No address is set for the model server.".into()),
            (_, false) => (false, "No model is named.".into()),
            (Some(base), true) => match models_at(base, crate::secrets::key("openai_compatible", Some(base)).as_deref(), Duration::from_millis(1500)) {
                Ok(_) => (true, String::new()),
                Err(e) => (false, format!("The model server does not answer: {e}.")),
            },
        },
        Ok(BackendKind::Anthropic) if !has_key("anthropic", "ANTHROPIC_API_KEY") => (false, "No Anthropic key is kept.".into()),
        Ok(BackendKind::CloudOpenai) if !has_key("cloud_openai", "OPENAI_API_KEY") => (false, "No OpenAI key is kept.".into()),
        Ok(BackendKind::Anthropic | BackendKind::CloudOpenai) if !named => (false, "No model is named.".into()),
        Ok(BackendKind::Anthropic | BackendKind::CloudOpenai) => (true, String::new()),
        Ok(BackendKind::ClaudeCli) => (false, "The Claude CLI cannot see the screen; pick another model.".into()),
        Err(e) => (false, e),
    }
}

fn status(rt: &Runtime) -> Value {
    let s = rt.settings.lock().unwrap().clone();
    let (ready, why_not) = readiness(rt);
    json!({
        "ready": ready,
        "why_not": why_not,
        "backend": s.backend,
        "base_url": s.base_url,
        "model": s.model,
        "keys": {
            "anthropic": crate::secrets::has_key("anthropic", None),
            "cloud_openai": crate::secrets::has_key("cloud_openai", None),
            "openai_compatible": crate::secrets::kept_for("openai_compatible").is_some(),
        },
        // The one address that key is for.
        "key_for": crate::secrets::kept_for("openai_compatible"),
        "servers": find_servers(),
    })
}

/// The routes. `None` for a path that is not one of them.
pub fn route(rt: &Arc<Runtime>, method: &str, path: &str, body: &[u8]) -> Option<Reply> {
    let ok = |v: Value| Reply::json(200, &v);
    let bad = |e: String| Reply::json(400, &json!({ "ok": false, "error": e }));
    Some(match (method, path) {
        ("GET", "/setup") => ok(status(rt)),
        ("POST", "/setup/try") => match choice(body) {
            Err(e) => bad(e),
            Ok(c) => match try_it(&c) {
                Ok(v) => ok(v),
                // A model that does not answer is an answer for the page, not a broken request.
                Err(e) => ok(json!({ "ok": false, "error": clean(e, c.key.as_deref()) })),
            },
        },
        ("POST", "/setup/use") => match choice(body) {
            Err(e) => bad(e),
            Ok(c) => {
                let kept = if c.new_key { crate::secrets::set_key(&c.kind_name, c.base_url.as_deref(), c.key.as_deref().unwrap_or("")) } else { Ok(()) };
                match kept.and_then(|_| rt.use_backend(&c.kind_name, c.base_url.as_deref(), c.model.as_deref())) {
                    Ok(_) => ok(json!({ "ok": true, "setup": status(rt) })),
                    Err(e) => bad(clean(e, c.key.as_deref())),
                }
            }
        },
        ("POST", "/setup/forget") => {
            let kind = serde_json::from_slice::<Value>(body).ok().and_then(|v| text_of(&v, "backend"));
            match kind.ok_or_else(|| "say which backend".to_string()).and_then(|k| crate::secrets::set_key(&k, None, "")) {
                Ok(()) => ok(json!({ "ok": true, "setup": status(rt) })),
                Err(e) => bad(e),
            }
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_models_address_is_built_with_and_without_v1() {
        assert_eq!(models_url("http://127.0.0.1:1234"), "http://127.0.0.1:1234/v1/models");
        assert_eq!(models_url("http://127.0.0.1:1234/v1/"), "http://127.0.0.1:1234/v1/models");
    }

    #[test]
    fn a_key_never_leaves_in_an_error_text() {
        let e = clean("401: Incorrect API key provided: sk-abc123456".into(), Some("sk-abc123456"));
        assert_eq!(e, "401: Incorrect API key provided: (the key)");
        assert_eq!(clean("plain".into(), None), "plain");
    }

    #[test]
    fn the_claude_cli_and_unknown_names_cannot_be_picked() {
        assert!(choice(br#"{"backend":"claude_cli"}"#).is_err());
        assert!(choice(br#"{"backend":"gpt5"}"#).is_err());
        assert!(choice(b"not json").is_err());
        let c = choice(br#"{"backend":"openai_compatible","base_url":" http://127.0.0.1:9 ","model":"m","key":"k-123456"}"#).unwrap();
        assert_eq!((c.base_url.as_deref(), c.model.as_deref(), c.new_key), (Some("http://127.0.0.1:9"), Some("m"), true));
        assert!(model_choice(&choice(br#"{"backend":"anthropic","key":"k-123456"}"#).unwrap()).is_err(), "a cloud model must be named");
    }

    #[test]
    fn the_test_picture_is_a_png_data_url() {
        assert!(test_picture().unwrap().starts_with("data:image/png;base64,iVBOR"));
    }

    #[test]
    fn a_server_that_is_not_there_is_not_found() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = l.local_addr().unwrap().port();
        drop(l);
        assert!(models_at(&format!("http://127.0.0.1:{closed}"), None, Duration::from_millis(500)).is_err());
    }
}
