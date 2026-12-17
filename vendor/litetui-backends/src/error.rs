//! Fallible setup/probe errors. Streaming failures surface as
//! `Event::Error`, not as this type: once a turn is streaming, the event
//! stream is the only channel.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    /// Bad configuration (URL, missing key, unsupported option).
    Config(String),
    /// An HTTP exchange failed. The body is never rendered verbatim: it can
    /// echo credentials (the Python backends redact the same way).
    Http { status: u16, message: String },
    /// A stream was unreadable, truncated, or ended before completion.
    Stream(String),
    /// Spawn or I/O failure (Claude CLI, log reads).
    Io(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(m) => write!(f, "{m}"),
            Self::Http { status, message } => write!(f, "HTTP {status}: {message}"),
            Self::Stream(m) => write!(f, "stream error: {m}"),
            Self::Io(m) => write!(f, "I/O error: {m}"),
        }
    }
}

impl std::error::Error for BackendError {}