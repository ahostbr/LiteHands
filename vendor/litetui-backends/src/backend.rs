//! T0.1: the `Backend` trait (port of the Python backend interface's chat
//! surface) and the turn-cancellation registry behind `Backend::cancel`.

use crate::event::{Caps, Event, TurnId};
use crate::request::ChatRequest;
use futures_util::stream::Stream;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub type BackendStream = Pin<Box<dyn Stream<Item = Event> + Send>>;

/// One model backend. Implementations never start, stop or load an engine —
/// that is the app's job, behind Sentinel/user approval (T0.4 rule).
pub trait Backend: Send + Sync {
    /// Stable wire name: "openai", "basalt", "anthropic", "claude-cli".
    fn name(&self) -> &'static str;

    fn capabilities(&self) -> Caps;

    /// Stream one chat turn. The stream ends with exactly one terminal event:
    /// `TurnEnd` on success, `Error` on failure or truncation. Cancelling a
    /// turn yields `Error` — never a silent end.
    fn stream_chat(&self, req: ChatRequest) -> BackendStream;

    /// Ask the in-flight turn with this id to stop. Unknown ids are ignored.
    fn cancel(&self, turn: TurnId);
}

/// A cancellation handle handed to a running stream. The stream polls it
/// between chunks; flipping it ends the stream with `Event::Error`.
#[derive(Debug, Clone)]
pub struct TurnCancellation(Arc<AtomicBool>);

impl TurnCancellation {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Maps live turn ids to their cancellation handles.
#[derive(Debug, Default)]
pub struct CancelRegistry {
    inner: Mutex<HashMap<TurnId, TurnCancellation>>,
}

impl CancelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a running turn; returns the handle its stream polls.
    pub fn register(&self, turn: TurnId) -> TurnCancellation {
        let handle = TurnCancellation::new();
        if let Ok(mut inner) = self.inner.lock() {
            inner.insert(turn, handle.clone());
        }
        handle
    }

    /// Flip one turn's handle. Returns whether the id was live.
    pub fn cancel(&self, turn: TurnId) -> bool {
        let found = self.inner.lock().map(|inner| {
            if let Some(handle) = inner.get(&turn) {
                handle.cancel();
                true
            } else {
                false
            }
        });
        found.unwrap_or(false)
    }

    /// Drop a finished turn's handle (the stream calls this when it ends).
    pub fn release(&self, turn: TurnId) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.remove(&turn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_turn_cancels_and_unknown_ids_do_not() {
        let registry = CancelRegistry::new();
        let live = TurnId(7);
        let handle = registry.register(live);
        assert!(!handle.cancelled());
        assert!(registry.cancel(live));
        assert!(handle.cancelled());
        assert!(!registry.cancel(TurnId(999)));
    }

    #[test]
    fn released_turns_no_longer_cancel() {
        let registry = CancelRegistry::new();
        let turn = TurnId(1);
        registry.register(turn);
        registry.release(turn);
        assert!(!registry.cancel(turn));
    }
}