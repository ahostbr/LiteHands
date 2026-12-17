//! Shared HTTP error phrasing. Response bodies are never rendered verbatim:
//! upstream diagnostics can echo credentials (the Python backends redact the
//! same way — `anthropic_backend._http_error`).

/// A user-safe message for a non-success status, ported from the Python
/// backends' status→detail table.
pub fn status_message(status: u16, provider: &str) -> String {
    let detail = match status {
        401 => "API key was rejected. Check the key in settings or the environment.",
        403 => "access denied. Check API key permissions and the workspace ID.",
        429 => "rate or spend limit reached. Check limits, then retry later.",
        s if s >= 500 => "service is unavailable. Try again later.",
        _ => "request refused. Check the selected model, output budget and account.",
    };
    format!("{provider} {detail} (HTTP {status}). No fallback was used.")
}