//! One Rust pull stream for agent runs, for every SDK.
//!
//! * `agent.stream.open` `{}` -> `{"stream": "<handle>"}`: a Rust-owned bounded event buffer
//!   ([`STREAM_CAPACITY`] events).
//! * An agent run request with `"stream_handle": "<handle>"` (any run entry point: the classic
//!   callback entry points and the completion entry points, sync or spawned) runs in stream mode:
//!   it delivers its stream events, verbatim, into that buffer; it waits for the first pull (an
//!   `agent.stream.advance`, or a pump forwarding the stream to its host) before it starts; it
//!   blocks while the buffer is full (back-pressure); and it marks the stream done when it ends.
//!   Its own result or error is the entry point's response, as without a stream.
//! * `agent.stream.close` `{stream, failure?: {message}}` stops early: it discards the
//!   buffered events and cancels the run (Rust-side); the run ends with a result of stop reason `cancelled`
//!   (a cancelled run returns, it does not raise), or with `stream_handler_failed` when `failure`
//!   (a consumer error) is given. After close, a pull blocks
//!   until the run has ended and then reports the end. Close is idempotent.
//!
//! * `agent.stream.advance` `{stream, after}` -> `{"event": <event> | null, "sequence": <n>}` answers the
//!   event behind `after`, one at a time, as the stream's current event; `null` once the stream ended
//!   (every event taken, or closed). `sequence` numbers the events of the stream from 1, and `after` is the
//!   `sequence` of the last event the consumer handed to its caller (null: none yet). The last event
//!   answered is kept, and every pull that does not name it in `after` is answered with it again: a pull
//!   whose answer reached nobody (cancelled, dropped, interrupted) loses nothing.
//! * `agent.stream.demand` `{stream, n}` -> `{requested, pending}` is a consumer's Reactive Streams
//!   `request(n)`: Rust keeps the stream's outstanding demand (saturating at [`MAX_DEMAND`], the
//!   largest signed 64-bit integer); `n` that is not a positive integer is `invalid_argument` with
//!   the text of `stream.demand.validate`. `agent.stream.advance` with `demanded: true` takes one
//!   unit of that demand with the event it takes (no outstanding demand is `invalid_argument`; an event
//!   answered again was paid for, and the end takes none) and answers the demand still outstanding as
//!   `pending`; close discards it.
//! * `agent.stream.event` `{stream}` -> `{"event": <event>}`: the current event (an error before the
//!   first event, and after `agent.stream.advance` reported the end).
//! * `agent.stream.result` `{stream}` -> the run's response itself (the `agent.run` response type): fails with `stream_not_finished`
//!   while the stream runs (or when it was closed before a run took it); once it ended (or was closed) it
//!   waits for the run's outcome, which the run's entry point records on the stream: the run's result, or
//!   its failure as this operation's error (an early stop is the run's result with stop reason `cancelled`;
//!   `stream_cancelled` only when the run never produced one).
//!
//! `handle.close` releases a stream handle: it closes the stream (so the run it streams is cancelled, as
//! by `agent.stream.close`), forgets the handle and wakes every caller still waiting on the stream: a
//! pull answers the end and `agent.stream.result` answers its outcome when the run had recorded one,
//! otherwise `stream_closed`. It never waits for the run: the run ends on its own thread (every wait of
//! the run watches the stream and its cancellation) and drops the last reference to the stream, which
//! frees it. Releasing is therefore how every SDK ends a stream nobody reads any more, from `close()`, a
//! finalizer or a destructor alike, without blocking that thread.
//!
//! Cancelling the run's token (the call's cancellation) wakes the run wherever it waits on the stream:
//! for the first pull, for room in a full buffer (once cancelled the run is no longer held back by the
//! buffer, it ends) and for the consumer to take the end. No pull is needed for a cancelled run to end.

use super::RunCancellation;
use parking_lot::{Condvar, Mutex as ParkingMutex, MutexGuard};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

/// Events an agent stream buffers before the run blocks (back-pressure).
pub const STREAM_CAPACITY: usize = 64;

/// The most demand a stream keeps outstanding: `request(Long.MAX_VALUE)` is "unbounded" and later
/// requests saturate there.
pub const MAX_DEMAND: u64 = i64::MAX as u64;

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
    /// The event taken last.
    current: Option<Value>,
    /// How many events were taken: the sequence of `current`.
    taken: u64,
    /// `agent.stream.advance` reported the end.
    ended: bool,
    /// The outcome of the run that took the stream, recorded by its entry point.
    outcome: Option<Result<Value, String>>,
    /// Demand the consumer requested (`agent.stream.demand`) and has not taken yet.
    demand: u64,
    /// The handle was released (`handle.close`): nobody waits for the outcome any more.
    released: bool,
    /// Further tokens `close` cancels (the token a completion host's requests follow).
    linked: Vec<CancellationToken>,
    /// The entry-point run that took the stream ([`NamedStreams::run`]); 0 for a run no entry point
    /// owns.
    owner: u64,
    /// The operations that wait on the stream and block an event loop ([`super::loops`]): each change of
    /// the stream ends them, and an operation that still has to wait says so again.
    waits: Vec<u64>,
    /// Whether the producer of the stream has more for it already (a session's turn: its log is ahead).
    behind: Option<Behind>,
}

/// See [`State::behind`].
type Behind = Arc<dyn Fn() -> bool + Send + Sync>;

impl State {
    /// The attached run's token fired (the call was cancelled, or the stream closed).
    fn run_cancelled(&self) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| run.token.is_cancelled())
    }
}

/// One agent stream.
#[derive(Default)]
pub(crate) struct AgentStream {
    state: ParkingMutex<State>,
    changed: Condvar,
    /// Stops the task that wakes the stream's waiters when the attached run's token fires.
    watch: CancellationToken,
}

impl Drop for AgentStream {
    fn drop(&mut self) {
        self.watch.cancel();
    }
}

fn streams() -> &'static ParkingMutex<HashMap<String, Arc<AgentStream>>> {
    static STREAMS: OnceLock<ParkingMutex<HashMap<String, Arc<AgentStream>>>> = OnceLock::new();
    STREAMS.get_or_init(Default::default)
}

/// The handles of released streams, newest last, bounded: a call that raced the release of its stream
/// (a `next` right after a cancel or close) is told the stream is closed, not that the handle is unknown.
fn released() -> &'static ParkingMutex<(HashSet<String>, VecDeque<String>)> {
    static RELEASED: OnceLock<ParkingMutex<(HashSet<String>, VecDeque<String>)>> = OnceLock::new();
    RELEASED.get_or_init(Default::default)
}

const RELEASED_LIMIT: usize = 65_536;

fn remember_released(handle: &str) {
    let mut released = released().lock();
    if released.0.insert(handle.to_string()) {
        released.1.push_back(handle.to_string());
        if released.1.len() > RELEASED_LIMIT {
            if let Some(oldest) = released.1.pop_front() {
                released.0.remove(&oldest);
            }
        }
    }
}

pub(super) fn cursor_live(handle: &str) -> bool {
    handle.starts_with(STREAM_HANDLE_PREFIX) && lookup(handle).is_ok()
}

fn lookup(handle: &str) -> Result<Arc<AgentStream>, String> {
    let found = streams().lock().get(handle).cloned();
    found.ok_or_else(|| {
        if released().lock().0.contains(handle) {
            super::coded_error("stream_closed", "the stream is closed")
        } else {
            super::invalid_argument(format!("Invalid agent stream handle '{handle}'"))
        }
    })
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
        "agent.stream.close" => close_op(args),
        "agent.stream.advance" => advance(args),
        "agent.stream.demand" => demand(args),
        "agent.stream.event" => current_event(args),
        "agent.stream.result" => result(args),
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

/// Open a stream and attach it to the composed request in one operation.
/// A new run stream and the member of its run request that names it, for a host that puts it there itself: the request
/// then crosses once, with the run.
pub(super) fn open_member() -> Value {
    let mut opened = open();
    opened["member"] = "stream_handle".into();
    opened
}

pub(super) fn start_request(request: &Value) -> Result<Value, String> {
    let mut request = request
        .as_object()
        .cloned()
        .ok_or_else(|| super::invalid_type("stream request must be an object"))?;
    let opened = open();
    request.insert("stream_handle".into(), opened["stream"].clone());
    Ok(json!({"stream": opened["stream"], "request": request}))
}

/// A stream whose producer is a Rust task of its own (a session's prompt: a pump over the turn's events), not an
/// agent run named in a request: it is taken and started at once. Closing it stops the pump's delivery and
/// cancels nothing.
/// `behind` says whether the producer has something for the stream it has not delivered yet; it calls
/// [`AgentStream::delivered`] when that may have changed.
pub(crate) fn open_attached(
    behind: impl Fn() -> bool + Send + Sync + 'static,
) -> (String, Arc<AgentStream>) {
    let handle = format!("{STREAM_HANDLE_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let stream = Arc::new(AgentStream::default());
    {
        let mut state = stream.state.lock();
        state.attached = true;
        state.started = true;
        state.behind = Some(Arc::new(behind));
    }
    streams().lock().insert(handle.clone(), stream.clone());
    (handle, stream)
}

/// How often a waiting pull looks at its call's token.
const CANCEL_CHECK: std::time::Duration = std::time::Duration::from_millis(20);

/// What a waiting pull does once it looked at the stream's state.
enum Look<T> {
    Answer(Result<T, String>),
    Wait,
}

/// One pull of the stream `handle`: starts an attached run, then waits until `look` answers, or the call's token
/// fires. A host whose call was cancelled gets its thread back, and takes nothing: the token is read before the
/// state each time.
fn pull<T>(handle: &str, mut look: impl FnMut(&mut State) -> Look<T>) -> Result<T, String> {
    let stream = lookup(handle)?;
    let cancellation = super::call_cancellation();
    let mut state = stream.state.lock();
    if !state.started {
        state.started = true;
        stream.wake(&mut state);
    }
    loop {
        if cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err("operation cancelled".to_owned());
        }
        if let Look::Answer(answer) = look(&mut state) {
            stream.wake(&mut state);
            return answer;
        }
        stream.wait(
            &mut state,
            handle,
            cancellation.is_some().then_some(CANCEL_CHECK),
        );
    }
}

impl State {
    /// `event` is the current event now (`None`: the end).
    fn take(&mut self, event: Option<Value>) {
        self.ended |= event.is_none();
        self.taken += u64::from(event.is_some());
        self.current = event;
    }

    /// The next buffered event, `Answer(None)` at the end, `Wait` before either. After `close` the buffered
    /// events are discarded and the end waits for the attached run to end (or the release of the handle).
    ///
    /// The end comes in an answer of its own, after the consumer handled every event: a run waits for it
    /// (`finish_and_wait_drained`) before deciding its outcome, so a consumer that fails on the last event can
    /// still close the stream with that failure.
    fn next(&mut self) -> Look<Option<Value>> {
        if !self.closed {
            if let Some(event) = self.events.pop_front() {
                return Look::Answer(Ok(Some(event)));
            }
        }
        let ended = self.done || (self.closed && (!self.attached || self.released));
        self.drained |= ended;
        if ended {
            Look::Answer(Ok(None))
        } else {
            Look::Wait
        }
    }
}

/// The next event of the stream for a pump that forwards it to its host; `None` at the end.
pub(crate) fn next(handle: &str) -> Result<Option<Value>, String> {
    pull(handle, State::next)
}

/// The `after` of a pull: the sequence of the last event its caller handed out, 0 for none.
pub(crate) fn after_field(args: &Value) -> Result<u64, String> {
    match args.get("after") {
        None | Some(Value::Null) => Ok(0),
        Some(after) => after.as_u64().ok_or_else(|| {
            super::invalid_argument("after must be the sequence of an event, or null")
        }),
    }
}

/// The `sequence` of an answer, which is the `after` of the next pull: null when no event was answered yet. The end answers
/// the `after` it was asked with.
pub(crate) fn named(sequence: u64) -> Option<u64> {
    (sequence > 0).then_some(sequence)
}

/// The arguments of a pull of `stream` whose caller handed out every event it was answered.
#[cfg(test)]
pub(crate) fn behind(stream: impl Into<Value>) -> Value {
    let stream = stream.into();
    let handle = stream.as_str().unwrap_or_default();
    let after = lookup(handle).map_or_else(
        |_| super::sessions::answered(handle),
        |stream| stream.state.lock().taken,
    );
    json!({"stream": stream, "after": after})
}

/// `after` names an event the stream has not answered yet.
pub(crate) fn after_unknown(after: u64) -> String {
    super::invalid_argument(format!(
        "after names event {after}, which the stream has not answered yet"
    ))
}

/// `after` names an event before the one answered last, `last`: the events behind it are gone.
pub(crate) fn after_passed(after: u64, last: u64) -> String {
    super::invalid_argument(format!(
        "after names event {after}, but the stream keeps only the last event it answered ({last})"
    ))
}

fn advance(args: &Value) -> Result<Value, String> {
    let handle = stream_field(args)?;
    let after = after_field(args)?;
    let demanded = match args.get("demanded") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(demanded)) => *demanded,
        Some(_) => return Err(super::invalid_argument("demanded must be a boolean")),
    };
    pull(handle, |state| {
        let answer = |state: &State, event: Option<&Value>| {
            let sequence = event.map_or(after, |_| state.taken);
            let mut answer = json!({"event": event, "sequence": named(sequence)});
            if demanded {
                answer["pending"] = json!(state.demand);
            }
            Look::Answer(Ok(answer))
        };
        if after > state.taken {
            return Look::Answer(Err(after_unknown(after)));
        }
        if !state.closed && after + 1 < state.taken {
            return Look::Answer(Err(after_passed(after, state.taken)));
        }
        if !state.closed && after < state.taken && state.current.is_some() {
            return answer(state, state.current.as_ref());
        }
        // Refused before it waits. Checked again with the event: two pulls may have waited for one unit.
        let unpaid = demanded && state.demand == 0 && !state.closed;
        if unpaid && !(state.done && state.events.is_empty()) {
            return Look::Answer(Err(super::invalid_argument(
                "no outstanding demand: request(n) with agent.stream.demand first",
            )));
        }
        match state.next() {
            Look::Wait => Look::Wait,
            Look::Answer(event) => {
                let event = event.unwrap_or_default();
                state.demand -= u64::from(demanded && event.is_some());
                state.take(event);
                answer(state, state.current.as_ref())
            }
        }
    })
}

/// `agent.stream.demand`: the consumer asks for `n` more events (a Reactive Streams `request(n)`).
fn demand(args: &Value) -> Result<Value, String> {
    let handle = stream_field(args)?;
    let requested = match args.get("n") {
        None => return Err(super::invalid_argument("agent.stream.demand requires n")),
        Some(n) => super::portable_helpers::positive_demand(n)?,
    };
    let stream = lookup(handle)?;
    let mut state = stream.state.lock();
    state.demand = state
        .demand
        .saturating_add(requested.unsigned_abs())
        .min(MAX_DEMAND);
    Ok(json!({"requested": requested, "pending": state.demand}))
}

/// A consumer that pulls the stream through a pump took `event` (`None`: it reached the end), as
/// `agent.stream.advance` would have.
pub(crate) fn take_current(handle: &str, event: Option<Value>) {
    if let Ok(stream) = lookup(handle) {
        let mut state = stream.state.lock();
        state.take(event);
        stream.wake(&mut state);
    }
}

/// A pump forwarding the stream to its host reached the end. Unlike `take_current(None)` the current
/// event stays: the host may still read the last event it took.
pub(crate) fn reach_end(handle: &str) {
    if let Ok(stream) = lookup(handle) {
        let mut state = stream.state.lock();
        state.ended = true;
        stream.wake(&mut state);
    }
}

fn current_event(args: &Value) -> Result<Value, String> {
    let stream = lookup(stream_field(args)?)?;
    let state = stream.state.lock();
    match &state.current {
        Some(event) => Ok(json!({ "event": event })),
        None => Err(super::invalid_argument("the stream has no current event")),
    }
}

fn result(args: &Value) -> Result<Value, String> {
    let handle = stream_field(args)?;
    let stream = lookup(handle)?;
    let mut state = stream.state.lock();
    // The result is the run's response: asked for before the stream's end, or of a stream no run ever took, there is none.
    if (!state.ended && !state.closed && state.outcome.is_none())
        || (state.closed && !state.attached)
    {
        return Err(super::coded_error(
            "stream_not_finished",
            "the stream has not finished: its result is available after the last event",
        ));
    }
    while state.outcome.is_none() && !state.released {
        stream.wait(&mut state, handle, None);
    }
    // The run's response itself: the stream's result is the `agent.run` response type, not a wrapper around it.
    match &state.outcome {
        Some(outcome) => outcome.clone(),
        None => Err(super::coded_error(
            "stream_closed",
            "the stream was released before its run recorded an outcome",
        )),
    }
}

std::thread_local! {
    /// The entry-point run going on on this thread ([`NamedStreams::run`]); 0 when none.
    static RUN_OWNER: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The agent streams a run request names, taken by its entry point when the run starts, and the run
/// they belong to. The run's outcome reaches a stream only when this run took it (or no run did), so
/// a second run that names a stream another run streams into fails without touching that run's
/// stream (its outcome and its cancellation watcher).
pub(crate) struct NamedStreams {
    owner: u64,
    streams: Vec<Arc<AgentStream>>,
}

impl NamedStreams {
    /// The streams `payload` names ([`streams_in`]).
    pub(crate) fn in_payload(payload: &str) -> Self {
        static NEXT_OWNER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            owner: NEXT_OWNER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            streams: streams_in(payload),
        }
    }

    /// No stream (a request that is not UTF-8 names none).
    pub(crate) fn none() -> Self {
        Self {
            owner: 0,
            streams: Vec::new(),
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Arc<AgentStream>> {
        self.streams.iter()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    /// Run `body` (the run, on this thread) as this run: a stream it attaches ([`attach`]) is its own.
    pub(crate) fn run<R>(&self, body: impl FnOnce() -> R) -> R {
        let previous = RUN_OWNER.with(|owner| owner.replace(self.owner));
        struct Restore(u64);
        impl Drop for Restore {
            fn drop(&mut self) {
                RUN_OWNER.with(|owner| owner.set(self.0));
            }
        }
        let _restore = Restore(previous);
        body()
    }

    /// Record the run's outcome (see `agent.stream.result`) on every stream this run took, and on one
    /// no run took (the run failed before it took it).
    pub(crate) fn record_outcome(&self, outcome: &Result<Value, String>) {
        for stream in &self.streams {
            let ours = {
                let state = stream.state.lock();
                !state.attached || (self.owner != 0 && state.owner == self.owner)
            };
            if ours {
                stream.record_outcome(outcome);
            }
        }
    }
}

/// A run refused before it started (its request does not parse, its entry point's arguments are
/// wrong): every stream it names that no run took is done at once with `error` as its outcome, so
/// its consumer does not wait for a run that never comes; a stream another run took is left alone.
pub(crate) fn refuse_run_in(payload: &str, error: &str) {
    for stream in abandon_unattached_in(payload) {
        stream.record_outcome(&Err(error.to_owned()));
    }
}

/// The stream a run request payload names: its own top-level `stream_handle` member, read from the
/// parsed request (a handle id quoted anywhere else, in a prompt say, names nothing). A payload that
/// does not parse is read for a `"stream_handle": "<id>"` member in its text, so the stream of a run
/// that failed on its own request still ends. An entry point takes it when the run starts and
/// records the outcome on it ([`NamedStreams::record_outcome`]), so a handle released meanwhile does
/// not lose it.
pub(crate) fn streams_in(payload: &str) -> Vec<Arc<AgentStream>> {
    // Most requests name no stream: without the member's name in the text, plain or with an escaped ASCII letter, none is read.
    if !payload.contains("stream_handle") && !payload.contains("\\u00") {
        return Vec::new();
    }
    let named = match serde_json::from_str::<StreamMember>(payload) {
        Ok(StreamMember(named)) => named,
        Err(_) => stream_member_in_text(payload),
    };
    named
        .filter(|handle| handle.starts_with(STREAM_HANDLE_PREFIX))
        .and_then(|handle| lookup(&handle).ok())
        .into_iter()
        .collect()
}

/// The top-level `stream_handle` string of a request, read without building the request: every value
/// is checked as parsing it into a [`Value`] would check it, and none other than that member is kept.
struct StreamMember(Option<String>);

impl<'de> serde::Deserialize<'de> for StreamMember {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Reader;
        impl<'de> serde::de::Visitor<'de> for Reader {
            type Value = StreamMember;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a JSON value")
            }

            fn visit_bool<E>(self, _: bool) -> Result<StreamMember, E> {
                Ok(StreamMember(None))
            }

            fn visit_i64<E>(self, _: i64) -> Result<StreamMember, E> {
                Ok(StreamMember(None))
            }

            fn visit_u64<E>(self, _: u64) -> Result<StreamMember, E> {
                Ok(StreamMember(None))
            }

            fn visit_f64<E>(self, _: f64) -> Result<StreamMember, E> {
                Ok(StreamMember(None))
            }

            fn visit_str<E>(self, _: &str) -> Result<StreamMember, E> {
                Ok(StreamMember(None))
            }

            fn visit_unit<E>(self) -> Result<StreamMember, E> {
                Ok(StreamMember(None))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut items: A,
            ) -> Result<StreamMember, A::Error> {
                while items.next_element::<StreamMember>()?.is_some() {}
                Ok(StreamMember(None))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut members: A,
            ) -> Result<StreamMember, A::Error> {
                let mut named = None;
                while let Some(key) = members.next_key::<String>()? {
                    // A repeated member: the last one counts, as in a `Value`.
                    if key == "stream_handle" {
                        named = members.next_value::<Value>()?.as_str().map(str::to_owned);
                    } else {
                        members.next_value::<StreamMember>()?;
                    }
                }
                Ok(StreamMember(named))
            }
        }
        deserializer.deserialize_any(Reader)
    }
}

/// The value of the first `"stream_handle": "<id>"` member written in `text` (a payload that is not
/// JSON). A quote escaped inside a JSON string (`\"stream_handle\"`) is not a member name.
fn stream_member_in_text(text: &str) -> Option<String> {
    const NAME: &str = "\"stream_handle\"";
    let mut from = 0;
    while let Some(offset) = text[from..].find(NAME) {
        let start = from + offset;
        from = start + NAME.len();
        if text[..start].ends_with('\\') {
            continue;
        }
        let rest = text[from..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let Some(value) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        let end = value
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            .count();
        if value[end..].starts_with('"') {
            return Some(value[..end].to_string());
        }
    }
    None
}

/// Parses one answer of a Rust pull stream, `{"events": [...], "done": bool}`: the shape
/// [`next`] returns and the one Rust expects from a host producer it pulls (the agent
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
                .unwrap_or("stream handler failed");
            Some(message.to_string())
        }
        Some(_) => return Err(super::invalid_type("failure must be an object {message}")),
    };
    let stream = lookup(handle)?;
    stream.close(failure);
    Ok(json!({"closed": true}))
}

/// `agent.stream.close` for a pump that stops forwarding the stream: the handle stays, so its host can
/// still ask for the run's result.
pub(crate) fn stop(handle: &str) {
    if let Ok(stream) = lookup(handle) {
        stream.close(None);
    }
}

/// The envelope `agent.stream.close` refuses the released stream `handle` with; nothing for any other handle.
pub(crate) fn close_refusal(handle: &str) -> Option<String> {
    let was_released = released().lock().0.contains(handle);
    was_released.then(|| {
        super::ish_invoke_json("agent.stream.close", &json!({"stream": handle}).to_string())
    })
}

/// `handle.close` of a stream handle: close the stream and release the handle.
pub(crate) fn close_handle(handle: &str) -> bool {
    // Removed and remembered under one lock: a racing call finds the stream or finds it released.
    let removed = {
        let mut open = streams().lock();
        let removed = open.remove(handle);
        if removed.is_some() {
            remember_released(handle);
        }
        removed
    };
    match removed {
        Some(stream) => {
            super::foreign_stream::forget(handle);
            stream.close(None);
            let mut state = stream.state.lock();
            state.released = true;
            stream.wake(&mut state);
            drop(state);
            super::uses::forget(handle);
            true
        }
        None => false,
    }
}

impl AgentStream {
    /// The stream changed: whoever waits on it looks again.
    fn wake(&self, state: &mut State) {
        super::loops::withdraw(state.waits.drain(..));
        self.changed.notify_all();
    }

    /// An operation on the stream `handle` waits for its next change, for `limit` at most.
    fn wait(
        &self,
        state: &mut MutexGuard<'_, State>,
        handle: &str,
        limit: Option<std::time::Duration>,
    ) {
        let behind = state.behind.clone();
        let waiting = super::loops::wait(
            super::loops::current(),
            &[handle],
            super::loops::Until::Answered,
            move || behind.as_ref().is_some_and(|behind| behind()),
        );
        state.waits.extend(waiting.id());
        match limit {
            None => self.changed.wait(state),
            Some(limit) => drop(self.changed.wait_for(state, limit)),
        }
        state.waits.retain(|id| Some(*id) != waiting.id());
    }

    /// The producer of an [`open_attached`] stream delivered what it had.
    pub(crate) fn delivered(&self) {
        self.wake(&mut self.state.lock());
    }

    fn close(&self, failure: Option<String>) {
        let mut state = self.state.lock();
        state.events.clear();
        state.demand = 0;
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
        for token in &state.linked {
            token.cancel();
        }
        self.wake(&mut state);
    }

    /// Closing the stream also cancels `token` (at once when it is closed already).
    pub(crate) fn link_cancellation(&self, token: CancellationToken) {
        let mut state = self.state.lock();
        if state.closed {
            token.cancel();
        } else {
            state.linked.push(token);
        }
    }

    /// Whether `close` was called.
    pub(crate) fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    /// Wait until the consumer pulls for the first time (or closes the stream, or the run's token fires).
    pub(crate) fn wait_started(&self) {
        let mut state = self.state.lock();
        while !state.started && !state.closed && !state.run_cancelled() {
            self.changed.wait(&mut state);
        }
    }

    /// Deliver one event; blocks while the buffer is full, until the run's token fires (a cancelled
    /// run is not held back: it is ending). Events after close are dropped.
    pub(crate) fn push(&self, event: Value) {
        let event = super::readable_arguments(event);
        let mut state = self.state.lock();
        while state.events.len() >= STREAM_CAPACITY && !state.closed && !state.run_cancelled() {
            self.changed.wait(&mut state);
        }
        if state.closed {
            return;
        }
        state.events.push_back(event);
        self.wake(&mut state);
    }

    /// Record the outcome of the run that took this stream (the first one recorded is kept).
    pub(crate) fn record_outcome(&self, outcome: &Result<Value, String>) {
        let mut state = self.state.lock();
        if state.outcome.is_none() {
            state.outcome = Some(outcome.clone());
            self.wake(&mut state);
        }
        self.watch.cancel();
    }

    /// The attached run ended.
    pub(crate) fn finish(&self) {
        let mut state = self.state.lock();
        state.done = true;
        self.wake(&mut state);
    }

    /// The attached run ended: mark the stream done, then wait until the consumer has taken every
    /// event and been told it is done, or closed the stream. The run's outcome is decided only
    /// then, so a consumer failure reported by `close` after the last event still ends the run
    /// with `stream_handler_failed`. A cancelled run does not wait for the consumer.
    pub(crate) fn finish_and_wait_drained(&self) {
        let mut state = self.state.lock();
        state.done = true;
        self.wake(&mut state);
        while !state.drained && !state.closed && !state.run_cancelled() {
            self.changed.wait(&mut state);
        }
    }
}

/// A run that names agent streams in its request but failed before it took one (a payload that
/// does not parse, say): every such stream that no run took is done at once, so its consumer's
/// `next` returns instead of waiting for a run that never starts. Answers the streams it ended.
pub(crate) fn abandon_unattached_in(payload: &str) -> Vec<Arc<AgentStream>> {
    let mut abandoned = Vec::new();
    for stream in streams_in(payload) {
        let mut state = stream.state.lock();
        if !state.attached {
            state.attached = true;
            // The run that failed on its request (if this is one) records its error on the stream.
            state.owner = RUN_OWNER.with(std::cell::Cell::get);
            state.done = true;
            stream.wake(&mut state);
            drop(state);
            abandoned.push(stream);
        }
    }
    abandoned
}

/// Ends the run of a stream on every path out of the code that runs it: when dropped the stream is
/// done, so its consumer's `next` returns, and a run that unwound (a panic) records `failure` as its
/// outcome, so `agent.stream.result` answers instead of waiting for an outcome no one records.
pub(crate) struct RunEnd {
    pub(crate) stream: Arc<AgentStream>,
    pub(crate) failure: &'static str,
}

impl Drop for RunEnd {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.stream.record_outcome(&Err(self.failure.to_string()));
        }
        self.stream.finish();
    }
}

/// For a test: returns once a run has attached to the stream, and fails after a minute without one.
#[cfg(test)]
pub(crate) fn wait_until_attached(handle: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !lookup(handle).is_ok_and(|stream| stream.state.lock().attached) {
        assert!(std::time::Instant::now() < deadline, "no run attached");
        std::thread::sleep(std::time::Duration::from_millis(5));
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
        state.owner = RUN_OWNER.with(std::cell::Cell::get);
        if let Some(failure) = state.failure.take() {
            run.failure.lock().get_or_insert(failure);
        }
        if state.closed {
            run.token.cancel();
        }
        state.run = Some(run.clone());
    }
    watch_cancellation(&stream, run.token.clone());
    Ok((stream, run))
}

/// Wake the stream's waiters (the run waiting for a pull, for room, for the drain) when the run's token
/// fires. The task holds the stream weakly and ends when the outcome is recorded or the stream is freed.
fn watch_cancellation(stream: &Arc<AgentStream>, token: CancellationToken) {
    let watched = Arc::downgrade(stream);
    let stop = stream.watch.clone();
    super::shared_ffi_runtime().spawn(async move {
        tokio::select! {
            () = token.cancelled() => {
                if let Some(stream) = watched.upgrade() {
                    let mut state = stream.state.lock();
                    stream.wake(&mut state);
                }
            }
            () = stop.cancelled() => {}
        }
    });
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
    fn starting_a_stream_attaches_its_handle_to_the_composed_request() {
        assert!(start_request(&Value::Null).is_err());
        let opened = super::open_member();
        assert_eq!(opened["member"], "stream_handle");
        assert!(opened.get("request").is_none());
        assert!(opened["stream"].is_string());
        let opened =
            start_request(&json!({"user_prompt": "hello", "stream_handle": "old"})).unwrap();
        let handle = opened["stream"].as_str().unwrap();
        assert_eq!(opened["request"]["stream_handle"], handle);
        assert_eq!(opened["request"]["user_prompt"], "hello");
        assert!(close_handle(handle));
    }

    #[test]
    fn advance_takes_one_current_event_and_result_waits_for_the_recorded_outcome() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&handle, None).unwrap();
        // Before the end there is no result (stream_not_finished) and no current event yet.
        let unfinished = call("agent.stream.result", json!({"stream": handle})).unwrap_err();
        assert!(unfinished.contains("stream_not_finished"), "{unfinished}");
        assert!(call("agent.stream.event", json!({"stream": handle})).is_err());
        let producer = {
            let stream = stream.clone();
            std::thread::spawn(move || {
                stream.wait_started();
                stream.push(json!({"event_type": "a"}));
                stream.push(json!({"event_type": "b"}));
                stream.finish_and_wait_drained();
                stream.record_outcome(&Ok(json!({"text": "done"})));
            })
        };
        for expected in ["a", "b"] {
            let taken = call("agent.stream.advance", behind(handle.clone())).unwrap();
            assert_eq!(taken["event"]["event_type"], expected);
            let current = call("agent.stream.event", json!({"stream": handle})).unwrap();
            assert_eq!(current["event"]["event_type"], expected);
        }
        assert_eq!(
            call("agent.stream.advance", behind(handle.clone())).unwrap()["event"],
            Value::Null
        );
        assert!(call("agent.stream.event", json!({"stream": handle})).is_err());
        let result = call("agent.stream.result", json!({"stream": handle})).unwrap();
        assert_eq!(result["text"], "done");
        producer.join().unwrap();
    }

    #[test]
    fn result_is_the_run_failure_and_an_early_stop_is_not_one() {
        let failed = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&failed, None).unwrap();
        stream.finish();
        stream.record_outcome(&Err("model failed".into()));
        assert_eq!(
            call("agent.stream.advance", behind(failed.clone())).unwrap()["event"],
            Value::Null
        );
        assert_eq!(
            call("agent.stream.result", json!({"stream": failed})).unwrap_err(),
            "model failed"
        );

        let stopped = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&stopped, None).unwrap();
        call("agent.stream.close", json!({"stream": stopped})).unwrap();
        stream.record_outcome(&Err(super::super::completion::CANCELLED.into()));
        stream.finish();
        // An early stop is the run's own cancellation.
        let cancelled = call("agent.stream.result", json!({"stream": stopped})).unwrap_err();
        assert_eq!(
            super::super::stable_error_code(&cancelled),
            Some("stream_cancelled")
        );

        // Closed before a run took it: the run never finished.
        let idle = open()["stream"].as_str().unwrap().to_string();
        call("agent.stream.close", json!({"stream": idle})).unwrap();
        let never = call("agent.stream.result", json!({"stream": idle})).unwrap_err();
        assert!(never.contains("stream_not_finished"), "{never}");
    }

    #[test]
    fn a_result_before_any_pull_does_not_start_the_run_and_neither_does_a_close() {
        let asked = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&asked, None).unwrap();
        assert!(!stream.state.lock().started);
        let asked_early = call("agent.stream.result", json!({"stream": asked})).unwrap_err();
        assert!(asked_early.contains("stream_not_finished"), "{asked_early}");
        assert!(!stream.state.lock().started);

        let closed = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&closed, None).unwrap();
        call("agent.stream.close", json!({"stream": closed})).unwrap();
        assert!(!stream.state.lock().started);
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
        while let Some(event) = next(&handle).unwrap() {
            assert_eq!(event, json!({ "n": seen }));
            seen += 1;
            // Back-pressure: never more than the capacity buffered.
            assert!(stream.state.lock().events.len() <= STREAM_CAPACITY);
        }
        producer.join().unwrap();
        assert_eq!(seen, STREAM_CAPACITY + 10);
        assert!(!run.token.is_cancelled());
        assert!(close_handle(&handle));
        assert!(next(&handle).is_err());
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
        assert_eq!(next(&handle).unwrap(), None);
        ender.join().unwrap();
        // The parent token cancels the run too.
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (_, run) = attach(&handle, Some(&parent)).unwrap();
        parent.token.cancel();
        assert!(run.token.is_cancelled());
        // A stream closed before any run: next is done at once; a later run starts cancelled.
        let handle = open()["stream"].as_str().unwrap().to_string();
        call("agent.stream.close", json!({"stream": handle})).unwrap();
        assert_eq!(next(&handle).unwrap(), None);
        let (_, run) = attach(&handle, None).unwrap();
        assert!(run.token.is_cancelled());
        assert!(call("agent.stream.advance", json!({})).is_err());
    }

    fn parent_token() -> RunCancellation {
        RunCancellation {
            token: tokio_util::sync::CancellationToken::new(),
            failure: Arc::new(ParkingMutex::new(None)),
        }
    }

    /// Runs `wait` on a thread; it must still be waiting after a moment and return once `cancel` ran.
    fn woken_by(wait: impl FnOnce() + Send + 'static, cancel: impl FnOnce()) {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            wait();
            let _ = done_tx.send(());
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(done_rx.try_recv().is_err(), "returned before the cancel");
        cancel();
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the run's cancellation did not wake the wait");
        waiter.join().unwrap();
    }

    #[test]
    fn cancelling_the_run_wakes_every_wait_of_a_stream_nobody_reads() {
        // Waiting for the first pull.
        let parent = parent_token();
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&handle, Some(&parent)).unwrap();
        let waiting = stream.clone();
        woken_by(move || waiting.wait_started(), || parent.token.cancel());

        // Waiting for room in a full buffer: once cancelled the run is no longer held back.
        let parent = parent_token();
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&handle, Some(&parent)).unwrap();
        stream.state.lock().started = true;
        for index in 0..STREAM_CAPACITY {
            stream.push(json!({"n": index}));
        }
        let waiting = stream.clone();
        woken_by(
            move || {
                waiting.push(json!({"n": "last"}));
                waiting.push(json!({"n": "after"}));
            },
            || parent.token.cancel(),
        );

        // Waiting for the consumer to take the end.
        let parent = parent_token();
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&handle, Some(&parent)).unwrap();
        stream.push(json!({"n": 1}));
        let waiting = stream.clone();
        woken_by(
            move || waiting.finish_and_wait_drained(),
            || parent.token.cancel(),
        );
        // The consumer still gets what was buffered, then the end.
        assert_eq!(next(&handle).unwrap(), Some(json!({"n": 1})));
        assert_eq!(next(&handle).unwrap(), None);
        assert!(close_handle(&handle));
    }

    #[test]
    fn releasing_a_stream_wakes_a_waiting_result_and_the_run_records_through_its_own_reference() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        // What an entry point takes when the run starts.
        let taken = NamedStreams::in_payload(&format!(r#"{{"stream_handle": "{handle}"}}"#));
        let (stream, _run) = taken.run(|| attach(&handle, None)).unwrap();
        stream.finish();
        assert_eq!(
            call("agent.stream.advance", behind(handle.clone())).unwrap()["event"],
            Value::Null
        );
        // A caller waits for the result; another thread releases the stream first.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let held = Arc::strong_count(&stream);
        let asked = handle.clone();
        let waiter = std::thread::spawn(move || {
            let _ = done_tx.send(call("agent.stream.result", json!({"stream": asked})));
        });
        // It waits once it has the stream: a caller that comes after the release is told something else.
        while Arc::strong_count(&stream) == held {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(close_handle(&handle));
        let answer = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("agent.stream.result waited forever on a released stream");
        waiter.join().unwrap();
        let error = answer.unwrap_err();
        assert!(
            error.contains("stream_closed") && error.contains("released before its run"),
            "{error}"
        );
        // The run's outcome still reaches the stream it took, although the handle is gone.
        taken.record_outcome(&Ok(json!({"content": "late"})));
        assert_eq!(
            stream.state.lock().outcome,
            Some(Ok(json!({"content": "late"})))
        );
        // A result asked after the release is `stream_closed` too.
        let error = call("agent.stream.result", json!({"stream": handle})).unwrap_err();
        assert!(error.contains("stream_closed"), "{error}");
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
        // The run already ended when the consumer takes the last event: that answer is not done,
        // so the consumer can still fail on the event and the run still sees the failure.
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, run) = attach(&handle, None).unwrap();
        stream.push(json!({"n": 2}));
        let ender = {
            let stream = stream.clone();
            std::thread::spawn(move || stream.finish_and_wait_drained())
        };
        while !stream.state.lock().done {
            std::thread::yield_now();
        }
        // `agent.stream.advance` hands over the last event without settling the run.
        let taken = call("agent.stream.advance", behind(handle.clone())).unwrap();
        assert_eq!(taken, json!({"event": {"n": 2}, "sequence": 1}));
        std::thread::sleep(Duration::from_millis(30));
        assert!(!ender.is_finished());
        call(
            "agent.stream.close",
            json!({"stream": handle, "failure": {"type": "Error", "message": "last"}}),
        )
        .unwrap();
        ender.join().unwrap();
        assert_eq!(run.failure.lock().as_deref(), Some("last"));
        // Draining to done releases the run too.
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _) = attach(&handle, None).unwrap();
        let ender = {
            let stream = stream.clone();
            std::thread::spawn(move || stream.finish_and_wait_drained())
        };
        assert_eq!(next(&handle).unwrap(), None);
        ender.join().unwrap();
        // A request naming a stream that failed before any run took it: the stream is done.
        let handle = open()["stream"].as_str().unwrap().to_string();
        abandon_unattached_in(&format!(r#"{{"stream_handle": "{handle}", "x": NaN}}"#));
        assert_eq!(next(&handle).unwrap(), None);
        assert!(attach(&handle, None).is_err());
    }

    /// A run request names its stream in its own `stream_handle` member: another stream's handle
    /// quoted in the request's text (a prompt that mentions it) does not link that stream to the run.
    #[test]
    fn a_run_request_names_only_its_own_stream_not_one_quoted_in_its_text() {
        let mine = open()["stream"].as_str().unwrap().to_string();
        let other = open()["stream"].as_str().unwrap().to_string();
        let request = json!({
            "user_prompt": format!("why did {other} stop? see \"stream_handle\": \"{other}\""),
            "tools": [{"name": "t", "base_payload": {"note": other}}],
            "stream_handle": mine,
        })
        .to_string();
        let named = streams_in(&request);
        assert_eq!(named.len(), 1);
        assert!(Arc::ptr_eq(&named[0], &lookup(&mine).unwrap()));
        // A request that names no stream names none, whatever its text quotes.
        let quoting = json!({"user_prompt": other.to_string()}).to_string();
        assert!(streams_in(&quoting).is_empty());
        // Only the top-level member names a stream, and the last of a repeated one.
        let nested = format!(r#"[{{"stream_handle": "{mine}"}}]"#);
        assert!(streams_in(&nested).is_empty());
        let nested = format!(r#"{{"a": {{"stream_handle": "{mine}"}}, "b": [1, -1, 1.5]}}"#);
        assert!(streams_in(&nested).is_empty());
        let repeated = format!(r#"{{"stream_handle": "{mine}", "stream_handle": null}}"#);
        assert!(streams_in(&repeated).is_empty());
        // An unparsable request is read for its `stream_handle` member only.
        let broken = format!(
            r#"{{"user_prompt": "see \"stream_handle\": \"{other}\"", "stream_handle": "{mine}", "x": NaN}}"#
        );
        let named = streams_in(&broken);
        assert_eq!(named.len(), 1);
        assert!(Arc::ptr_eq(&named[0], &lookup(&mine).unwrap()));
        // The member's name may be written with an escaped letter: the text does not hold "stream_handle".
        let escaped = format!(r#"{{"\u0073tream_handle": "{mine}"}}"#);
        assert!(!escaped.contains("stream_handle"));
        let named = streams_in(&escaped);
        assert_eq!(named.len(), 1);
        assert!(Arc::ptr_eq(&named[0], &lookup(&mine).unwrap()));
        // Recording a run's outcome reaches its own stream only.
        NamedStreams::in_payload(&request).record_outcome(&Err("model failed".into()));
        assert!(lookup(&other).unwrap().state.lock().outcome.is_none());
        assert!(close_handle(&mine));
        assert!(close_handle(&other));
    }

    /// A second run that names a stream another run streams into fails without touching that
    /// stream: the first run's outcome is still the one recorded and its cancellation watcher runs.
    #[test]
    fn a_second_run_naming_a_taken_stream_leaves_the_first_runs_outcome() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        let request = format!(r#"{{"stream_handle": "{handle}"}}"#);
        let first = NamedStreams::in_payload(&request);
        let (stream, _run) = first.run(|| attach(&handle, None)).unwrap();
        // The second run fails to take the stream, then records its failure as its outcome.
        let second = NamedStreams::in_payload(&request);
        let Err(refused) = second.run(|| attach(&handle, None)) else {
            panic!("a second run took the stream");
        };
        second.record_outcome(&Err(refused));
        // A third is refused before it starts.
        refuse_run_in(&request, "refused");
        assert!(stream.state.lock().outcome.is_none());
        assert!(
            !stream.watch.is_cancelled(),
            "the first run's watcher stopped"
        );
        first.record_outcome(&Ok(json!({"content": "first"})));
        assert_eq!(
            stream.state.lock().outcome,
            Some(Ok(json!({"content": "first"})))
        );
        assert!(close_handle(&handle));
    }

    #[test]
    fn demand_is_kept_in_rust_saturates_and_is_taken_one_unit_per_pull() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&handle, None).unwrap();
        // Nothing requested: a demanded pull is refused and takes no event.
        let error = call("agent.stream.advance", demanded(&handle, true)).unwrap_err();
        assert!(error.contains("no outstanding demand"), "{error}");
        assert_eq!(
            call("agent.stream.demand", json!({"stream": handle, "n": 2})).unwrap(),
            json!({"requested": 2, "pending": 2})
        );
        assert_eq!(
            call("agent.stream.demand", json!({"stream": handle, "n": 3})).unwrap(),
            json!({"requested": 3, "pending": 5})
        );
        stream.push(json!({"n": 1}));
        stream.push(json!({"n": 2}));
        assert_eq!(
            call("agent.stream.advance", demanded(&handle, true)).unwrap(),
            json!({"event": {"n": 1}, "sequence": 1, "pending": 4})
        );
        assert_eq!(
            call("agent.stream.advance", demanded(&handle, false)).unwrap(),
            json!({"event": {"n": 2}, "sequence": 2})
        );
        // Saturation at the largest signed 64-bit integer.
        assert_eq!(
            call(
                "agent.stream.demand",
                json!({"stream": handle, "n": i64::MAX})
            )
            .unwrap(),
            json!({"requested": i64::MAX, "pending": i64::MAX})
        );
        assert_eq!(
            call("agent.stream.demand", json!({"stream": handle, "n": 9})).unwrap()["pending"],
            json!(i64::MAX)
        );
        // An event answered again was paid for, and one event costs one unit however many pulls wait for it.
        let again = json!({"stream": handle, "after": 1, "demanded": true});
        assert_eq!(
            call("agent.stream.advance", again).unwrap(),
            json!({"event": {"n": 2}, "sequence": 2, "pending": i64::MAX})
        );
        // Close discards the demand; the end takes none.
        call("agent.stream.close", json!({"stream": handle})).unwrap();
        stream.finish();
        assert_eq!(
            call("agent.stream.advance", demanded(&handle, true)).unwrap(),
            json!({"event": null, "sequence": 2, "pending": 0})
        );
    }

    fn demanded(stream: &str, demanded: bool) -> Value {
        let mut pull = behind(stream);
        pull["demanded"] = json!(demanded);
        pull
    }

    /// The unit of a pull that took no event (its call was cancelled) is still there for the next one.
    #[test]
    fn a_cancelled_demanded_pull_takes_no_unit() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&handle, None).unwrap();
        call("agent.stream.demand", json!({"stream": handle, "n": 1})).unwrap();
        let token = CancellationToken::new();
        let puller = {
            let (handle, token) = (handle.clone(), token.clone());
            std::thread::spawn(move || {
                super::super::with_call_cancellation(Some(token), || {
                    call("agent.stream.advance", demanded(&handle, true))
                })
            })
        };
        stream.wait_started();
        token.cancel();
        assert_eq!(puller.join().unwrap().unwrap_err(), "operation cancelled");
        stream.push(json!({"n": 1}));
        assert_eq!(
            call("agent.stream.advance", demanded(&handle, true)).unwrap(),
            json!({"event": {"n": 1}, "sequence": 1, "pending": 0})
        );
    }

    /// A pull whose call was cancelled before it began answers cancelled and takes nothing.
    #[test]
    fn a_pull_under_a_cancelled_token_takes_no_event() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&handle, None).unwrap();
        stream.push(json!({"n": 1}));
        let token = CancellationToken::new();
        token.cancel();
        let refused = super::super::with_call_cancellation(Some(token), || {
            call("agent.stream.advance", behind(handle.as_str()))
        });
        assert_eq!(refused.unwrap_err(), "operation cancelled");
        assert_eq!(
            call("agent.stream.advance", behind(handle.as_str())).unwrap(),
            json!({"event": {"n": 1}, "sequence": 1})
        );
    }

    /// The core keeps the event it answered last: whatever became of the answer, a pull that does not name it in
    /// `after` gets it again, and the event behind it is never answered in its place.
    #[test]
    fn an_event_is_answered_until_a_pull_names_it() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&handle, None).unwrap();
        for n in 1..=2 {
            stream.push(json!({ "n": n }));
        }
        stream.finish();
        let pull = |after: Value| {
            call(
                "agent.stream.advance",
                json!({"stream": handle, "after": after}),
            )
        };
        let first = json!({"event": {"n": 1}, "sequence": 1});
        let second = json!({"event": {"n": 2}, "sequence": 2});
        assert_eq!(pull(Value::Null).unwrap(), first);
        assert_eq!(pull(Value::Null).unwrap(), first);
        assert_eq!(pull(json!(1)).unwrap(), second);
        // The run is over: its last event is still answered before the end.
        assert_eq!(pull(json!(1)).unwrap(), second);
        assert!(!stream.state.lock().ended);
        for after in [json!(3), json!(-1), json!("1")] {
            let refused = pull(after).unwrap_err();
            assert!(refused.contains("INVALID_ARGUMENT"), "{refused}");
        }
        // Event 1 was handed out long ago: answering event 2 for "nothing yet" would skip it.
        let refused = pull(Value::Null).unwrap_err();
        assert!(refused.contains("INVALID_ARGUMENT"), "{refused}");
        let end = json!({"event": null, "sequence": 2});
        assert_eq!(pull(json!(2)).unwrap(), end);
        assert_eq!(pull(json!(2)).unwrap(), end);
        // A closed stream answers nothing it kept.
        call("agent.stream.close", json!({"stream": handle})).unwrap();
        assert_eq!(
            pull(Value::Null).unwrap(),
            json!({"event": null, "sequence": null})
        );
    }

    /// Two pulls that wait for the same event both get it, and the one behind it stays.
    #[test]
    fn two_pulls_behind_the_same_event_take_one() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        let (stream, _run) = attach(&handle, None).unwrap();
        let pulls = [(); 2].map(|()| {
            let asked = json!({"stream": handle});
            std::thread::spawn(move || call("agent.stream.advance", asked).unwrap())
        });
        stream.wait_started();
        stream.push(json!({"n": 1}));
        stream.push(json!({"n": 2}));
        for pull in pulls {
            assert_eq!(
                pull.join().unwrap(),
                json!({"event": {"n": 1}, "sequence": 1})
            );
        }
        assert_eq!(stream.state.lock().events.len(), 1);
    }

    #[test]
    fn a_call_after_the_release_of_a_stream_is_stream_closed_not_an_unknown_handle() {
        // The race of a cancel: the host holds the id of a stream whose release has finished.
        let handle = open()["stream"].as_str().unwrap().to_string();
        assert!(close_handle(&handle));
        for op in [
            "agent.stream.advance",
            "agent.stream.result",
            "agent.stream.event",
            "agent.stream.close",
        ] {
            let error = call(op, json!({"stream": handle})).unwrap_err();
            assert!(
                error.contains("stream_closed") && error.contains("the stream is closed"),
                "{op}: {error}"
            );
        }
        let error = call("agent.stream.demand", json!({"stream": handle, "n": 1})).unwrap_err();
        assert!(error.contains("stream_closed"), "{error}");
        // A handle that never existed stays an invalid argument.
        let error = call("agent.stream.advance", behind("agent_stream_nope")).unwrap_err();
        assert!(error.contains("Invalid agent stream handle"), "{error}");
    }

    #[test]
    fn demand_refuses_what_is_not_positive_and_unknown_streams() {
        let handle = open()["stream"].as_str().unwrap().to_string();
        for n in [json!(0), json!(-1), json!("2"), json!(1.5), json!(null)] {
            let error = call("agent.stream.demand", json!({"stream": handle, "n": n})).unwrap_err();
            assert!(error.contains("request must be positive"), "{n}: {error}");
        }
        let error = call("agent.stream.demand", json!({"stream": handle})).unwrap_err();
        assert!(error.contains("requires n"), "{error}");
        assert!(call("agent.stream.demand", json!({"n": 1})).is_err());
        let error = call(
            "agent.stream.demand",
            json!({"stream": "agent_stream_nope", "n": 1}),
        )
        .unwrap_err();
        assert!(error.contains("Invalid agent stream handle"), "{error}");
        let error = call(
            "agent.stream.advance",
            json!({"stream": handle, "demanded": "yes"}),
        )
        .unwrap_err();
        assert!(error.contains("demanded must be a boolean"), "{error}");
        // A refused demand leaves none pending.
        assert!(call("agent.stream.advance", demanded(&handle, true))
            .unwrap_err()
            .contains("no outstanding demand"));
    }
}
