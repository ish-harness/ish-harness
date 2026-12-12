//! One Rust pull stream for agent runs, for every SDK.
//!
//! * `agent.stream.open` `{}` -> `{"stream": "<handle>"}`: a Rust-owned bounded event buffer
//!   ([`STREAM_CAPACITY`] events).
//! * An agent run request with `"stream_handle": "<handle>"` (any run entry point: the classic
//!   callback entry points and the completion entry points, sync or spawned) runs in stream mode:
//!   it delivers its stream events, verbatim, into that buffer; it waits for the first
//!   `agent.stream.next` before it starts; it blocks while the buffer is full (back-pressure); and
//!   it marks the stream done when it ends. Its own result or error is the entry point's response,
//!   as without a stream.
//! * `agent.stream.next` `{stream, max_events?}` -> `{"events": [...], "done": bool}` blocks until
//!   at least one event is buffered or the stream is done. `done` is true once the run ended and
//!   every event was taken.
//! * `agent.stream.close` `{stream, failure?: {type, message}}` stops early: it discards the
//!   buffered events and cancels the run (Rust-side); the run ends with `stream_cancelled`, or with
//!   `stream_handler_failed` when `failure` (a consumer error) is given. After close, `next` blocks
//!   until the run has ended and returns `{"events": [], "done": true}`. Close is idempotent.
//!
//! `handle.close` releases a stream handle (closing the stream first).

use super::RunCancellation;
use parking_lot::{Condvar, Mutex as ParkingMutex};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

/// Events an agent stream buffers before the run blocks (back-pressure).
pub const STREAM_CAPACITY: usize = 64;

/// Prefix of an agent stream handle.
pub(crate) const STREAM_HANDLE_PREFIX: &str = "agent_stream_";

#[derive(Default)]
struct State {
    events: VecDeque<Value>,
    /// The first `next` was called: an attached run may start.
    started: bool,
    /// A run took the stream.
    attached: bool,
    /// The attached run ended.
    done: bool,
    /// `close` was called.
    closed: bool,
    /// The consumer was told the stream is done (a `next` returned `done: true`).
    drained: bool,
    /// The cancellation of the attached run, cancelled by `close`.
    run: Option<RunCancellation>,
    /// A consumer failure reported by `close` before a run attached.
    failure: Option<String>,
}

/// One agent stream.
#[derive(Default)]
pub(crate) struct AgentStream {
    state: ParkingMutex<State>,
    changed: Condvar,
}

fn streams() -> &'static ParkingMutex<HashMap<String, Arc<AgentStream>>> {
    static STREAMS: OnceLock<ParkingMutex<HashMap<String, Arc<AgentStream>>>> = OnceLock::new();
    STREAMS.get_or_init(Default::default)
}

fn lookup(handle: &str) -> Result<Arc<AgentStream>, String> {
    streams()
        .lock()
        .get(handle)
        .cloned()
        .ok_or_else(|| super::invalid_argument(format!("Invalid agent stream handle '{handle}'")))
}

fn stream_field(args: &Value) -> Result<&str, String> {
    match args.get("stream") {
        Some(Value::String(handle)) => Ok(handle),
        _ => Err(super::invalid_argument(
            "stream is required (an agent stream handle)",
        )),
    }
}

/// `agent.stream.*` operations.
pub(crate) fn dispatch(op: &str, args: &Value) -> Option<Result<Value, String>> {
    Some(match op {
        "agent.stream.open" => Ok(open()),
        "agent.stream.next" => next(args),
        "agent.stream.close" => close_op(args),
        _ => return None,
    })
}

fn open() -> Value {
    let handle = format!("{STREAM_HANDLE_PREFIX}{}", uuid::Uuid::new_v4().simple());
    streams()
        .lock()
        .insert(handle.clone(), Arc::new(AgentStream::default()));
    json!({"stream": handle})
}

pub(crate) fn next(args: &Value) -> Result<Value, String> {
    let stream = lookup(stream_field(args)?)?;
    let max = match args.get("max_events") {
        None | Some(Value::Null) => STREAM_CAPACITY,
        Some(value) => value
            .as_u64()
            .filter(|max| *max > 0)
            .and_then(|max| usize::try_from(max).ok())
            .ok_or_else(|| super::invalid_argument("max_events must be a positive integer"))?,
    };
    let mut state = stream.state.lock();
    if !state.started {
        state.started = true;
        stream.changed.notify_all();
    }
    loop {
        if state.closed {
            // After close: wait for the attached run to end; buffered events are discarded.
            if !state.attached || state.done {
                state.drained = true;
                stream.changed.notify_all();
                return Ok(json!({"events": [], "done": true}));
            }
        } else if !state.events.is_empty() || state.done {
            let count = state.events.len().min(max);
            let events: Vec<Value> = state.events.drain(..count).collect();
            let done = state.done && state.events.is_empty();
            state.drained |= done;
            stream.changed.notify_all();
            return Ok(json!({"events": events, "done": done}));
        }
        stream.changed.wait(&mut state);
    }
}

/// Parses one answer of a Rust pull stream, `{"events": [...], "done": bool}`: the shape
/// `agent.stream.next` returns and the one Rust expects from a host producer it pulls (the agent
/// HTTP server's `stream_next`). Events of a done answer are still delivered.
pub(crate) fn batch(value: Value) -> Result<(Vec<Value>, bool), String> {
    let Value::Object(mut object) = value else {
        return Err(r#"a pull answers {"events": [...], "done": bool}"#.into());
    };
    let done = match object.get("done") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(done)) => *done,
        Some(_) => return Err("done must be a boolean".into()),
    };
    match object.remove("events") {
        None | Some(Value::Null) => Ok((Vec::new(), done)),
        Some(Value::Array(events)) => Ok((events, done)),
        Some(_) => Err("events must be an array".into()),
    }
}

fn close_op(args: &Value) -> Result<Value, String> {
    let handle = stream_field(args)?;
    let failure = match args.get("failure") {
        None | Some(Value::Null) => None,
        Some(Value::Object(failure)) => {
            let message = failure
                .get("message")
                .and_then(Value::as_str)
                .filter(|message| !message.is_empty())
                .or_else(|| failure.get("type").and_then(Value::as_str))
                .unwrap_or("stream handler failed");
            Some(message.to_string())
        }
        Some(_) => {
            return Err(super::invalid_type(
                "failure must be an object {type, message}",
            ))
        }
    };
    let stream = lookup(handle)?;
    stream.close(failure);
    Ok(json!({"closed": true}))
}

/// `handle.close` of a stream handle: close the stream and release the handle.
pub(crate) fn close_handle(handle: &str) -> bool {
    match streams().lock().remove(handle) {
        Some(stream) => {
            stream.close(None);
            true
        }
        None => false,
    }
}

impl AgentStream {
    fn close(&self, failure: Option<String>) {
        let mut state = self.state.lock();
        state.events.clear();
        if let Some(failure) = failure {
            if !state.closed {
                match &state.run {
                    Some(run) => {
                        run.failure.lock().get_or_insert(failure);
                    }
                    None => {
                        state.failure.get_or_insert(failure);
                    }
                }
            }
        }
        state.closed = true;
        if let Some(run) = &state.run {
            run.token.cancel();
        }
        self.changed.notify_all();
    }

    /// Wait until the consumer pulls for the first time (or closes the stream).
    pub(crate) fn wait_started(&self) {
        let mut state = self.state.lock();
        while !state.started && !state.closed {
            self.changed.wait(&mut state);
        }
    }

    /// Deliver one event; blocks while the buffer is full. Events after close are dropped.
    pub(crate) fn push(&self, event: Value) {
        let mut state = self.state.lock();
        while state.events.len() >= STREAM_CAPACITY && !state.closed {
            self.changed.wait(&mut state);
        }
        if state.closed {
            return;
        }
        state.events.push_back(event);
        self.changed.notify_all();
    }

    /// The attached run ended.
    pub(crate) fn finish(&self) {
        let mut state = self.state.lock();
        state.done = true;
        self.changed.notify_all();
    }

    /// The attached run ended: mark the stream done, then wait until the consumer has taken every
    /// event and been told it is done, or closed the stream. The run's outcome is decided only
    /// then, so a consumer failure reported by `close` after the last event still ends the run
    /// with `stream_handler_failed`.
    pub(crate) fn finish_and_wait_drained(&self) {
        let mut state = self.state.lock();
        state.done = true;
        self.changed.notify_all();
        while !state.drained && !state.closed {
            self.changed.wait(&mut state);
        }
    }
}

/// A run that names agent streams in its request but failed before it took one (a payload that
/// does not parse, say): every such stream that no run took is done at once, so its consumer's
/// `next` returns instead of waiting for a run that never starts.
pub(crate) fn abandon_unattached_in(payload: &str) {
    let mut from = 0;
    while let Some(offset) = payload[from..].find(STREAM_HANDLE_PREFIX) {
        let start = from + offset;
        let end = start
            + STREAM_HANDLE_PREFIX.len()
            + payload[start + STREAM_HANDLE_PREFIX.len()..]
                .bytes()
                .take_while(u8::is_ascii_alphanumeric)
                .count();
        if let Ok(stream) = lookup(&payload[start..end]) {
            let mut state = stream.state.lock();
            if !state.attached {
                state.attached = true;
                state.done = true;
                stream.changed.notify_all();
            }
        }
        from = end;
    }
}

/// The run that `stream_handle` names takes the stream: its cancellation is `cancellation` (the
/// entry point's token) extended so that closing the stream cancels the run (a child token and its
/// own failure slot; the entry point's failure slot is still read by the caller).
pub(crate) fn attach(
    handle: &str,
    cancellation: Option<&RunCancellation>,
) -> Result<(Arc<AgentStream>, RunCancellation), String> {
    let stream = lookup(handle)?;
    let run = RunCancellation {
        token: cancellation
            .map(|run| run.token.child_token())
            .unwrap_or_default(),
        failure: Arc::new(ParkingMutex::new(None)),
    };
    {
        let mut state = stream.state.lock();
        if state.attached {
            return Err(super::invalid_argument(format!(
                "agent stream '{handle}' already streams a run"
            )));
        }
        state.attached = true;
        if let Some(failure) = state.failure.take() {
            run.failure.lock().get_or_insert(failure);
        }
        if state.closed {
            run.token.cancel();
        }
        state.run = Some(run.clone());
    }
    Ok((stream, run))
}

/// The `stream_handle` of an agent run request, if any.
pub(crate) fn stream_handle(args: &Value) -> Result<Option<&str>, String> {
    match args.get("stream_handle") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(handle)) => Ok(Some(handle)),
        Some(other) => Err(super::invalid_type(format!(
            "stream_handle must be a string, got {}",
            super::c_api::json_type_name(other)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn call(op: &str, args: Value) -> Result<Value, String> {
        dispatch(op, &args).unwrap()
    }

    #[test]
    fn a_stream_gates_start_buffers_with_back_pressure_and_ends_done() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, run) = attach(&handle, None).unwrap();
        let producer = {
            let stream = stream.clone();
            std::thread::spawn(move || {
                stream.wait_started();
                for index in 0..(STREAM_CAPACITY + 10) {
                    stream.push(json!({"n": index}));
                }
                stream.finish();
            })
        };
        // Not started before the first pull.
        std::thread::sleep(Duration::from_millis(30));
        assert!(stream.state.lock().events.is_empty());
        let mut seen = 0;
        let mut first = true;
        loop {
            let page = call(
                "agent.stream.next",
                json!({"stream": handle, "max_events": 7}),
            )
            .unwrap();
            let events = page["events"].as_array().unwrap();
            assert!(events.len() <= 7);
            if first && !events.is_empty() {
                assert_eq!(events[0], json!({"n": 0}));
                first = false;
            }
            seen += events.len();
            // Back-pressure: never more than the capacity buffered.
            assert!(stream.state.lock().events.len() <= STREAM_CAPACITY);
            if page["done"] == true {
                break;
            }
        }
        producer.join().unwrap();
        assert_eq!(seen, STREAM_CAPACITY + 10);
        assert!(!run.token.is_cancelled());
        assert!(close_handle(&handle));
        assert!(call("agent.stream.next", json!({"stream": handle})).is_err());
    }

    #[test]
    fn close_cancels_the_run_and_next_waits_for_its_end() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        let parent = RunCancellation {
            token: tokio_util::sync::CancellationToken::new(),
            failure: Arc::new(ParkingMutex::new(None)),
        };
        let (stream, run) = attach(&handle, Some(&parent)).unwrap();
        // A second run cannot take the stream.
        assert!(attach(&handle, None).is_err());
        stream.push(json!({"n": 1}));
        let closer = run.clone();
        call(
            "agent.stream.close",
            json!({"stream": handle, "failure": {"type": "ValueError", "message": "consumer broke"}}),
        )
        .unwrap();
        // Idempotent; the first failure wins.
        call("agent.stream.close", json!({"stream": handle})).unwrap();
        assert!(closer.token.is_cancelled());
        assert!(!parent.token.is_cancelled());
        assert_eq!(closer.failure.lock().as_deref(), Some("consumer broke"));
        let ender = {
            let stream = stream.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                stream.finish();
            })
        };
        let page = call("agent.stream.next", json!({"stream": handle})).unwrap();
        assert_eq!(page, json!({"events": [], "done": true}));
        ender.join().unwrap();
        // The parent token cancels the run too.
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (_, run) = attach(&handle, Some(&parent)).unwrap();
        parent.token.cancel();
        assert!(run.token.is_cancelled());
        // A stream closed before any run: next is done at once; a later run starts cancelled.
        let handle = open()["stream"].as_str().unwrap().to_string();
        call("agent.stream.close", json!({"stream": handle})).unwrap();
        assert_eq!(
            call("agent.stream.next", json!({"stream": handle})).unwrap()["done"],
            true
        );
        let (_, run) = attach(&handle, None).unwrap();
        assert!(run.token.is_cancelled());
        assert!(call("agent.stream.next", json!({})).is_err());
    }

    #[test]
    fn a_run_waits_for_the_consumer_and_an_unattached_stream_is_abandoned() {
        // The run's outcome waits until the consumer was told the stream is done (or closed it),
        // so a consumer failure reported after the last event still reaches the run.
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, run) = attach(&handle, None).unwrap();
        stream.push(json!({"n": 1}));
        let ender = {
            let stream = stream.clone();
            std::thread::spawn(move || stream.finish_and_wait_drained())
        };
        std::thread::sleep(Duration::from_millis(30));
        assert!(!ender.is_finished());
        call(
            "agent.stream.close",
            json!({"stream": handle, "failure": {"type": "Error", "message": "late"}}),
        )
        .unwrap();
        ender.join().unwrap();
        assert_eq!(run.failure.lock().as_deref(), Some("late"));
        // Draining to done releases the run too.
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _) = attach(&handle, None).unwrap();
        let ender = {
            let stream = stream.clone();
            std::thread::spawn(move || stream.finish_and_wait_drained())
        };
        let page = call("agent.stream.next", json!({"stream": handle})).unwrap();
        assert_eq!(page, json!({"events": [], "done": true}));
        ender.join().unwrap();
        // A request naming a stream that failed before any run took it: the stream is done.
        let handle = open()["stream"].as_str().unwrap().to_string();
        abandon_unattached_in(&format!(r#"{{"stream_handle": "{handle}", "x": NaN}}"#));
        let page = call("agent.stream.next", json!({"stream": handle})).unwrap();
        assert_eq!(page, json!({"events": [], "done": true}));
        assert!(attach(&handle, None).is_err());
    }
}
