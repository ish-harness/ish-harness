//! What a command prints while it runs, as `tool_update` events of its call
//! ([`ish_caps::live_output`] reads, masks and limits it).
//!
//! Every call of a session's run has a [`Sink`], also one a subagent makes; only a command ish
//! runs itself writes to it. The call's end closes it first: an update that comes later (the
//! reader has a thread of its own) is dropped, so `tool_end` stays the last word on a call.

use super::Session;
use ish_caps::live_output::{LiveLimits, LiveOutput, LiveSink, LiveUpdate};
use ish_data_plane::events::{kind, ToolOutput};
use parking_lot::Mutex;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

/// A call: the subagent's parent call, and its own id.
type CallKey = (Option<String>, String);

/// The sinks of the calls that run.
#[derive(Default)]
pub(super) struct LiveCalls(Mutex<HashMap<CallKey, Arc<Sink>>>);

impl LiveCalls {
    /// The call ends: once this returned, nothing more of it is shown.
    pub(super) fn end(&self, parent: Option<&str>, id: &str) {
        let key = (parent.map(str::to_string), id.to_string());
        let sink = self.0.lock().remove(&key);
        if let Some(sink) = sink {
            *sink.next.lock() = None;
        }
    }

    // (Its tests run shell commands.)
    #[cfg(all(test, unix))]
    pub(super) fn sinks(&self) -> Vec<Arc<dyn LiveSink>> {
        let calls = self.0.lock();
        calls
            .values()
            .map(|s| s.clone() as Arc<dyn LiveSink>)
            .collect()
    }

    /// The turn ends, and every call with it.
    pub(super) fn end_all(&self) {
        let sinks = std::mem::take(&mut *self.0.lock());
        for sink in sinks.into_values() {
            *sink.next.lock() = None;
        }
    }
}

struct Sink {
    session: Weak<Session>,
    call: CallKey,
    /// Where the next piece begins; `None` when the call ended. Held while an update is recorded.
    next: Mutex<Option<u64>>,
}

impl LiveSink for Sink {
    fn update(&self, update: LiveUpdate) {
        let mut next = self.next.lock();
        let (Some(at), Some(session)) = (*next, self.session.upgrade()) else {
            return;
        };
        let offset = at + update.skipped;
        *next = Some(offset + update.text.len() as u64);
        // (The last update of a call that reached its limit may have no text.)
        if update.text.is_empty() {
            return;
        }
        let output = ToolOutput {
            offset,
            text: update.text,
            truncated: update.skipped > 0,
        };
        let (parent, id) = self.call.clone();
        session.emit_with(
            kind::TOOL_UPDATE,
            json!({"id": id, "status": "in_progress", "output": output}),
            parent,
            None,
        );
    }
}

/// What watches the call this task is about to make, when it makes it in a session's turn.
pub(crate) fn of_current_call() -> Option<LiveOutput> {
    let session = super::current_scope()?.session().clone();
    let call = crate::subagents::CURRENT_CALL
        .try_with(|scope| (scope.parent.clone(), scope.call_id.clone()))
        .ok()?;
    let sink = Arc::new(Sink {
        session: Arc::downgrade(&session),
        call: call.clone(),
        next: Mutex::new(Some(0)),
    });
    session.live_calls.0.lock().insert(call, sink.clone());
    Some(LiveOutput {
        sink,
        redactor: session.redactor().clone(),
        limits: LiveLimits::default(),
    })
}
