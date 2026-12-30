//! Delivery cursors for stream consumers across the C ABI.
//!
//! The stream retains the last answer until the host acknowledges delivery.
//! A cancelled or abandoned call never acknowledges its answer. Concurrent
//! callers may have asked with the same cursor; only one may claim that answer.
use parking_lot::{Condvar, Mutex};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::thread::ThreadId;
use std::time::Duration;

#[derive(Default)]
struct Cursor {
    after: Option<u64>,
    ended: bool,
    /// The host cancelled its subscription: nothing more is handed to it.
    cancelled: bool,
}

#[derive(Default)]
struct Cursors(Mutex<HashMap<String, Cursor>>);

struct Answer {
    sequence: Option<u64>,
    event: Value,
}

impl Answer {
    fn read(value: &Value) -> Result<Self, String> {
        if !value.is_object() {
            return Err("the answer must be an object".into());
        }
        let sequence =
            serde_json::from_value(value["sequence"].clone()).map_err(|e| e.to_string())?;
        Ok(Self {
            sequence,
            event: value["event"].clone(),
        })
    }
}

impl Cursors {
    fn request(&self, stream: &str, live: impl FnOnce() -> bool) -> Value {
        let mut cursors = self.0.lock();
        let after = live()
            .then(|| cursors.entry(stream.to_owned()).or_default().after)
            .flatten();
        match after {
            Some(after) => json!({"stream": stream, "after": after}),
            None => json!({"stream": stream}),
        }
    }

    fn receive(&self, stream: &str, asked: Option<u64>, answer: Answer) -> bool {
        let mut cursors = self.0.lock();
        match cursors.get_mut(stream) {
            Some(cursor) if cursor.after == asked => {
                cursor.after = answer.sequence;
                cursor.ended = answer.event.is_null();
                true
            }
            Some(_) => false,
            // The handle was released while the call was returning. There is
            // no future pull to update, but the answer still belongs to it.
            None => true,
        }
    }

    /// [`pull`] left unreceived: the request made and its answer, which the host receives once it has it.
    fn ask(
        &self,
        stream: &str,
        live: impl Fn() -> bool,
        advance: impl Fn(&str) -> String,
    ) -> Result<Value, String> {
        let request = self.request(stream, &live);
        let answer = advance(&request.to_string());
        let mut answer: Value = serde_json::from_str(&answer).map_err(|e| e.to_string())?;
        if answer["ok"] == true {
            let data = answer["data"].take();
            answer["data"] = json!({"receive": {"action": "receive", "stream": stream, "request": request, "answer": data}});
        }
        Ok(answer)
    }

    /// [`pull`] with the stream's liveness and its advance given.
    fn pull(
        &self,
        stream: &str,
        live: impl Fn() -> bool,
        advance: impl Fn(&str) -> String,
    ) -> Result<Value, String> {
        loop {
            let request = self.request(stream, &live);
            let answer = advance(&request.to_string());
            let mut answer: Value = serde_json::from_str(&answer).map_err(|e| e.to_string())?;
            if answer["ok"] != true {
                return Ok(answer);
            }
            let received = Answer::read(&answer["data"])?;
            if self.receive(stream, request["after"].as_u64(), received) {
                if let Some(data) = answer["data"].as_object_mut() {
                    data.retain(|name, value| name != "event" || !value.is_null());
                }
                return Ok(answer);
            }
        }
    }

    fn cancel(&self, stream: &str, live: impl FnOnce() -> bool) -> bool {
        let mut cursors = self.0.lock();
        if !live() {
            return false;
        }
        let cursor = cursors.entry(stream.to_owned()).or_default();
        cursor.cancelled = true;
        !std::mem::replace(&mut cursor.ended, true)
    }

    fn cancelled(&self, stream: &str) -> bool {
        self.0
            .lock()
            .get(stream)
            .is_some_and(|cursor| cursor.cancelled)
    }

    fn ended(&self, stream: &str) -> bool {
        self.0.lock().get(stream).is_some_and(|cursor| cursor.ended)
    }

    fn forget(&self, stream: &str) {
        self.0.lock().remove(stream);
    }
}

/// How a wait for a turn ended.
#[derive(Debug, PartialEq, Eq)]
enum Waited {
    /// The turn is the caller's (or its call was cancelled, which the pull then reports).
    Turn,
    /// The stream is closed.
    Closed,
    /// An earlier pull of the caller's own thread holds the turn and the wait blocks that thread.
    Behind,
}

/// Tickets order host pulls without retaining a host future or cancellation token.
#[derive(Default)]
struct Turns {
    /// Each stream's tickets in order, with the host thread that entered each.
    queues: Mutex<HashMap<String, VecDeque<(u64, ThreadId)>>>,
    changed: Condvar,
    next: AtomicU64,
}

impl Turns {
    fn enter(&self, stream: &str, live: impl FnOnce() -> bool) -> Option<(u64, bool)> {
        let mut queues = self.queues.lock();
        if !live() {
            return None;
        }
        let ticket = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let queue = queues.entry(stream.to_owned()).or_default();
        queue.push_back((ticket, std::thread::current().id()));
        Some((ticket, queue.len() == 1))
    }

    fn leave(&self, stream: &str, ticket: u64) {
        let mut queues = self.queues.lock();
        if let Some(queue) = queues.get_mut(stream) {
            queue.retain(|&(entry, _)| entry != ticket);
            if queue.is_empty() {
                queues.remove(stream);
            }
        }
        self.changed.notify_all();
    }

    fn forget(&self, stream: &str) {
        self.queues.lock().remove(stream);
        self.changed.notify_all();
    }

    /// Wait until `ticket` is first or `cancelled` says so. A caller that `blocks` the event loop of the
    /// thread it entered from is refused at once behind a turn of that same thread: that turn ends only on
    /// the loop (or further up the stack) that this wait holds.
    fn wait(
        &self,
        stream: &str,
        ticket: u64,
        blocks: bool,
        cancelled: impl Fn() -> bool,
    ) -> Waited {
        let mut queues = self.queues.lock();
        loop {
            let Some((queue, place)) = queues.get(stream).and_then(|queue| {
                let place = queue.iter().position(|&(entry, _)| entry == ticket)?;
                Some((queue, place))
            }) else {
                return Waited::Closed;
            };
            if place == 0 || cancelled() {
                return Waited::Turn;
            }
            let (_, caller) = queue[place];
            if blocks
                && queue
                    .iter()
                    .take(place)
                    .any(|&(_, thread)| thread == caller)
            {
                return Waited::Behind;
            }
            self.changed
                .wait_for(&mut queues, Duration::from_millis(10));
        }
    }
}

fn turns() -> &'static Turns {
    static TURNS: OnceLock<Turns> = OnceLock::new();
    TURNS.get_or_init(Turns::default)
}

/// The refusal of a blocking pull that could only wait for itself.
pub(super) const BEHIND: &str =
    "a blocking pull cannot wait for an earlier pull of the same stream \
     that needs this thread: await that pull first";

/// What the types of a stream wait's members do not say: the ticket and the handle cell are not negative, and a
/// `command` goes alone.
pub(super) fn check(input: &Value) -> Result<(), String> {
    let given = |name: &str| input.get(name).filter(|value| !value.is_null());
    if given("command").is_some() {
        let beside = ["stream", "ticket", "operation", "cell", "receipt"]
            .into_iter()
            .find(|name| given(name).is_some());
        return beside.map_or(Ok(()), |name| {
            Err(super::invalid_argument(format!(
                "command goes alone: {name} cannot be given with it"
            )))
        });
    }
    for name in ["ticket", "cell"] {
        if given(name).is_some_and(|value| value.as_u64().is_none()) {
            return Err(super::invalid_argument(format!(
                "{name} must be a non-negative integer"
            )));
        }
    }
    Ok(())
}

/// Wait for a host pull's turn under the call's cancellation token.
pub(super) fn wait(input: &Value) -> Result<Value, String> {
    let stream = input["stream"]
        .as_str()
        .ok_or_else(|| super::invalid_argument("ish_ffi_host_stream_wait requires stream"))?;
    let ticket = input["ticket"]
        .as_u64()
        .ok_or_else(|| super::invalid_argument("ish_ffi_host_stream_wait requires ticket"))?;
    let cancellation = super::call_cancellation();
    match turns().wait(stream, ticket, super::loops::blocks_its_loop(), || {
        cancellation
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
    }) {
        Waited::Turn => Ok(json!({})),
        Waited::Closed => Err(super::coded_error("stream_closed", "the stream is closed")),
        Waited::Behind => Err(super::invalid_argument(BEHIND)),
    }
}

/// The advance `operation` of a stream behind its cursor, taken in Rust: the request, the call and the receipt, made
/// again when another pull of the stream took that event first, so a host never sees a refused one. The answer is the
/// operation's envelope; at the end of the stream it has no `event`.
///
/// `cell` is the handle cell of an iteration's pull: a failure closes it here ([`failed_iteration`]). With
/// `host_receipt` the answer is not received yet and comes with its request, for a host that can abandon a call
/// (the next pull then takes the same event): it sends both back as `receive` once it has them.
pub(super) fn pull(
    stream: &str,
    operation: &str,
    cell: Option<u64>,
    host_receipt: bool,
) -> Result<Value, String> {
    let live = || is_live(stream);
    let advance = |request: &str| super::ish_invoke_json_from_host(operation, request);
    // A pull of a cancelled loop takes no event, and one that the cancel's close cut off is cancelled too.
    let cancelled = || cell.is_some_and(super::host_handle::iteration_cancelled);
    if cancelled() {
        return Err(super::host_handle::cancelled_iteration());
    }
    let mut answer = if host_receipt {
        cursors().ask(stream, live, advance)?
    } else {
        cursors().pull(stream, live, advance)?
    };
    if answer["ok"] != true && cancelled() {
        return Err(super::host_handle::cancelled_iteration());
    }
    if let Some(cell) = cell {
        failed_iteration(&mut answer, || {
            close_cell(cell).map_err(|failed| failed["error"].as_str().unwrap_or_default().into())
        });
    }
    Ok(answer)
}

/// A pull whose call itself failed in the host, as the envelope [`loop_envelope`] reads: the stream is closed after it too.
pub fn failed_call(
    message: &str,
    code: Option<&str>,
    details: &serde_json::Map<String, serde_json::Value>,
) -> String {
    serde_json::json!({"ok": false, "error": message, "code": code, "details": details}).to_string()
}

/// A loop's pull answered in this process: the envelope `raw`, as [`failed_iteration`] leaves it.
pub fn loop_envelope(raw: Option<&str>, close: impl FnOnce() -> Result<(), String>) -> String {
    let mut answer = super::normalize_envelope(raw);
    failed_iteration(&mut answer, close);
    answer.to_string()
}

/// What follows an event of a loop's pull that the host could not decode, the same for every host: the stream is closed as
/// after a failed pull ([`failed_iteration`]). The host raises its own `decode_failed`, so a close that failed has no
/// caller: `close` answers its report, which goes to the warnings ([`super::c_api::unheard`]).
pub fn undecoded_event(close: impl FnOnce() -> Result<(), String>) {
    if super::stream_cursor::disposition("iteration_error").unwrap_or_default()["close"] == true {
        if let Err(report) = close() {
            super::c_api::unheard(&report);
        }
    }
}

/// Closes the handle cell of a stream, answering the failure envelope of a close that failed.
pub(super) fn close_cell(cell: u64) -> Result<(), Value> {
    let close = json!({"action": "close_native", "id": cell});
    let envelope: Value = match super::host_handle::host_handle_command(close) {
        Ok(envelope) => {
            serde_json::from_str(envelope.as_str().unwrap_or_default()).unwrap_or_default()
        }
        Err(error) => super::error_envelope(error),
    };
    if envelope["ok"] == false {
        return Err(envelope);
    }
    Ok(())
}

/// What follows a failed pull of an iteration, the same for every host: the stream is closed
/// ([`super::stream_cursor::disposition`]) and the host gets one failure, the close's failure as its cause.
/// `answer` is the pull's envelope; `close` closes the stream and answers the message of a close that failed.
fn failed_iteration(answer: &mut Value, close: impl FnOnce() -> Result<(), String>) {
    if answer["ok"] == true
        || super::stream_cursor::disposition("iteration_error").unwrap_or_default()["close"] != true
    {
        return;
    }
    if let Err(error) = close() {
        answer["cause"] = error.into();
    }
}

fn cursors() -> &'static Cursors {
    static CURSORS: OnceLock<Cursors> = OnceLock::new();
    CURSORS.get_or_init(Cursors::default)
}

/// Remove a delivery cursor when its stream is released.
pub(super) fn forget(stream: &str) {
    cursors().forget(stream);
    turns().forget(stream);
}

/// The host's request, or its acknowledgement of an answer. The owning
/// stream's release removes its cursor even if a call is still in flight.
/// One subscriber of a stream that pulls on demand: how many events it still asks for, and whether a pull is under way.
struct Subscription {
    stream: String,
    demand: u64,
    pulling: bool,
}

/// The subscribers Rust decides the pulls of, by id.
#[derive(Default)]
struct Subscriptions {
    live: Mutex<HashMap<u64, Subscription>>,
    next: AtomicU64,
}

fn subscriptions() -> &'static Subscriptions {
    static SUBSCRIPTIONS: OnceLock<Subscriptions> = OnceLock::new();
    SUBSCRIPTIONS.get_or_init(Subscriptions::default)
}

/// `demand` (`n` more events are asked for; a count below one is refused), `arrived` (a pull brought an event) and `delivered`
/// (that event was dealt with) answer what the host does next: `pull` one event, `emit` the one that arrived, `complete`
/// the subscriber (its stream ended or was closed), or `idle`.
fn flow(input: &Value) -> Result<Value, String> {
    let held = subscriptions();
    if input["action"] == "subscribe" {
        // a closed stream has no handle: its subscriber pulls once and is told what the pull answers
        let stream = input["stream"].as_str().unwrap_or_default();
        let id = held.next.fetch_add(1, Ordering::Relaxed) + 1;
        let subscription = Subscription {
            stream: stream.to_owned(),
            demand: 0,
            pulling: false,
        };
        held.live.lock().insert(id, subscription);
        return Ok(json!({ "subscription": id }));
    }
    let id = input["subscription"]
        .as_u64()
        .ok_or("missing subscription")?;
    let mut live = held.live.lock();
    if input["action"] == "unsubscribe" {
        live.remove(&id);
        return Ok(json!({}));
    }
    // A subscriber that was let go has nothing more to do.
    let Some(subscription) = live.get_mut(&id) else {
        return Ok(json!({"next": "idle"}));
    };
    let stream = subscription.stream.as_str();
    let open = is_live(stream);
    let cancelled = cursors().cancelled(stream);
    let next = match input["action"].as_str() {
        Some("demand") => {
            let more = input["n"].as_i64().and_then(|n| u64::try_from(n).ok());
            let Some(more) = more.filter(|more| *more > 0) else {
                return Err(super::invalid_argument("demand must be positive"));
            };
            subscription.demand = subscription.demand.saturating_add(more);
            // a closed stream is pulled once too, so that the pull's answer reaches the subscriber
            let start = !subscription.pulling;
            subscription.pulling = true;
            if start {
                "pull"
            } else {
                "idle"
            }
        }
        Some("arrived") => {
            if cancelled {
                "idle"
            } else {
                "emit"
            }
        }
        _ => {
            subscription.demand = subscription.demand.saturating_sub(1);
            subscription.pulling = open && !cancelled && subscription.demand > 0;
            match (open && !cancelled, subscription.pulling) {
                (false, _) => "complete",
                (true, true) => "pull",
                (true, false) => "idle",
            }
        }
    };
    Ok(json!({ "next": next }))
}

/// Stops the subscription to `stream`; whether the caller closes it (the first cancel of one that had not ended).
pub(super) fn cancel(stream: &str) -> bool {
    cursors().cancel(stream, || is_live(stream))
}

fn is_live(stream: &str) -> bool {
    super::stream::cursor_live(stream) || super::sessions::cursor_live(stream)
}

/// Whether a loop left now closes `stream`: it is live and Rust has not stopped it.
pub(super) fn unstopped(stream: &str) -> bool {
    is_live(stream) && !cursors().ended(stream)
}

/// The refusal of a pull of a closed stream.
fn closed() -> String {
    super::coded_error("stream_closed", "the stream is closed")
}

pub(super) fn command(input: Value) -> Result<Value, String> {
    if matches!(
        input["action"].as_str(),
        Some("subscribe" | "demand" | "arrived" | "delivered" | "unsubscribe")
    ) {
        return flow(&input);
    }
    if input["action"] == "open" {
        return Ok(super::stream::open_member());
    }
    if input["action"] == "start" {
        return super::stream::start_request(&input["request"]);
    }
    // A pull brought an event the host could not decode: a loop's pull names its cell ([`undecoded_event`]).
    if input["action"] == "undecoded" {
        if let Some(cell) = input["cell"].as_u64() {
            undecoded_event(|| close_cell(cell).map_err(|failed| failed.to_string()));
        }
        return Ok(json!({}));
    }
    // what a host does after an outcome of its stream
    if input["action"] == "disposition" {
        return super::stream_cursor::requested_disposition(&input["outcome"]);
    }
    // A closed stream has no handle: cancelling a subscription of it closes nothing.
    if input["action"] == "cancel" && input["stream"].is_null() {
        return Ok(json!({"close": false}));
    }
    let stream = input["stream"].as_str().ok_or("stream must be text")?;
    match input["action"].as_str() {
        // For a host that takes its turns from its own cursor (the Rust SDK): the refusal `enter` answers.
        Some("live") if is_live(stream) => Ok(json!({})),
        Some("live") => Err(closed()),
        Some("enter") => {
            let (ticket, ready) = turns()
                .enter(stream, || is_live(stream))
                .ok_or_else(closed)?;
            Ok(json!({"ticket": ticket, "ready": ready}))
        }
        Some("leave") => {
            let ticket = input["ticket"]
                .as_u64()
                .ok_or("ticket must be an integer")?;
            turns().leave(stream, ticket);
            Ok(json!({}))
        }
        // A subscription the host cancels stops at once, before its close is served; only the first cancel closes.
        Some("cancel") => Ok(json!({"close": cancel(stream)})),
        Some("ended") => Ok(json!({"ended": cursors().ended(stream)})),
        Some("request") => Ok(cursors().request(stream, || {
            super::stream::cursor_live(stream) || super::sessions::cursor_live(stream)
        })),
        Some("receive") => {
            let asked = serde_json::from_value(input["request"]["after"].clone())
                .map_err(|e| e.to_string())?;
            let answer = Answer::read(&input["answer"])?;
            let accepted = cursors().receive(stream, asked, answer);
            if !accepted {
                return Err(super::invalid_argument(
                    "stream cursor has already advanced",
                ));
            }
            let mut reply = json!({"accepted": accepted, "answer": input["answer"]});
            // Absent at the end of the stream, so a host reads no nullness of its own.
            if !input["answer"]["event"].is_null() {
                reply["event"] = input["answer"]["event"].clone();
            }
            Ok(reply)
        }
        _ => Err("unknown stream cursor action".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pull_records_its_delivery_and_is_made_again_when_another_pull_took_the_event() {
        let cursors = Cursors::default();
        let asked = Mutex::new(Vec::new());
        let advance = |request: &str| {
            let request: Value = serde_json::from_str(request).unwrap();
            asked.lock().push(request["after"].as_u64());
            let sequence = asked.lock().len();
            // Another pull of the stream takes the second event while this one is being made.
            if sequence == 2 {
                let other = Answer::read(&json!({"sequence": 9, "event": 7})).unwrap();
                assert!(cursors.receive("s", request["after"].as_u64(), other));
            }
            json!({"ok": true, "data": {"sequence": sequence, "event": 7}}).to_string()
        };
        assert_eq!(
            cursors.pull("s", || true, advance).unwrap()["data"]["sequence"],
            1
        );
        assert_eq!(
            cursors.pull("s", || true, advance).unwrap()["data"]["sequence"],
            3
        );
        assert_eq!(*asked.lock(), [None, Some(1), Some(9)]);
    }

    #[test]
    fn turns_are_ordered_and_a_cancelled_wait_can_leave() {
        let turns = Turns::default();
        let (first, ready) = turns.enter("s", || true).unwrap();
        assert!(ready);
        let (second, ready) = turns.enter("s", || true).unwrap();
        assert!(!ready);
        let (third, ready) = turns.enter("s", || true).unwrap();
        assert!(!ready);
        let observed = std::sync::atomic::AtomicBool::new(false);
        let waited = turns.wait("s", second, false, || {
            observed.store(true, Ordering::Relaxed);
            true
        });
        assert_eq!(waited, Waited::Turn);
        assert!(observed.load(Ordering::Relaxed));
        turns.leave("s", second);
        assert_eq!(turns.queues.lock()["s"][0].0, first);
        turns.leave("s", first);
        assert_eq!(turns.wait("s", third, false, || false), Waited::Turn);
        turns.leave("s", third);
        assert!(turns.queues.lock().is_empty());
    }

    #[test]
    fn closing_a_stream_wakes_its_waiters_without_granting_a_turn() {
        let turns = Turns::default();
        let _first = turns.enter("s", || true).unwrap();
        let (second, _) = turns.enter("s", || true).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| send.send(turns.wait("s", second, false, || false)).unwrap());
            assert!(receive.recv_timeout(Duration::from_millis(30)).is_err());
            turns.forget("s");
            assert_eq!(
                receive.recv_timeout(Duration::from_secs(1)).unwrap(),
                Waited::Closed
            );
        });
    }

    #[test]
    fn a_cancelled_subscription_stops_once() {
        let cursors = Cursors::default();
        assert!(!cursors.cancelled("s"));
        assert!(cursors.cancel("s", || true));
        assert!(cursors.ended("s") && cursors.cancelled("s"));
        assert!(!cursors.cancel("s", || true));
        cursors.forget("s");
        assert!(!cursors.cancel("s", || false));
    }

    #[test]
    fn an_abandoned_answer_is_replayed_and_only_one_caller_can_claim_it() {
        let cursors = Cursors::default();
        let request = cursors.request("s", || true);
        assert_eq!(request, json!({"stream": "s"}));
        assert_eq!(cursors.request("s", || true), request);
        assert!(cursors.receive(
            "s",
            None,
            Answer {
                sequence: Some(1),
                event: json!({})
            }
        ));
        assert!(!cursors.receive(
            "s",
            None,
            Answer {
                sequence: Some(1),
                event: json!({})
            }
        ));
        assert_eq!(
            cursors.request("s", || true),
            json!({"stream": "s", "after": 1})
        );
        assert!(cursors.receive(
            "s",
            Some(1),
            Answer {
                sequence: Some(2),
                event: json!({})
            }
        ));
        assert!(!cursors.ended("s"));
        assert!(cursors.receive(
            "s",
            Some(2),
            Answer {
                sequence: Some(2),
                event: Value::Null
            }
        ));
        assert!(cursors.ended("s"));
        cursors.forget("s");
        assert!(!cursors.ended("s"));
        assert!(cursors.receive(
            "s",
            Some(2),
            Answer {
                sequence: Some(3),
                event: json!({})
            }
        ));
        assert_eq!(cursors.request("s", || false), json!({"stream": "s"}));
    }

    /// A wait spawned as the host's thread makes it: `handlers` says whether the call blocks that thread.
    fn spawned_wait(stream: &str, ticket: u64, handlers: u32) -> std::sync::mpsc::Receiver<Value> {
        use std::ffi::{c_char, c_void, CStr, CString};
        unsafe extern "C" fn told(
            _: u64,
            name: *const c_char,
            args: *const c_char,
            user: *mut c_void,
        ) {
            if CStr::from_ptr(name).to_bytes() == b"__ish_done" {
                let answer = serde_json::from_slice(CStr::from_ptr(args).to_bytes()).unwrap();
                let sender = &*(user as *const std::sync::mpsc::Sender<Value>);
                let _ = sender.send(answer);
            }
        }
        let (sender, answer) = std::sync::mpsc::channel::<Value>();
        let entry = CString::new("ish_ffi_host_stream_wait").unwrap();
        let payload =
            CString::new(json!({"stream": stream, "ticket": ticket}).to_string()).unwrap();
        // Kept for the life of the test process: each call has its own.
        let user = Box::into_raw(Box::new(sender)) as *mut c_void;
        let status = unsafe {
            crate::ffi::c_api::ish_ffi_spawn_completion(
                entry.as_ptr(),
                payload.as_ptr(),
                None,
                Some(told),
                user,
                0,
                0,
                handlers,
            )
        };
        assert_eq!(status, 0);
        answer
    }

    fn entered(stream: &str) -> u64 {
        command(json!({"action": "enter", "stream": stream})).unwrap()["ticket"]
            .as_u64()
            .unwrap()
    }

    /// A blocking pull on an event loop's thread behind a pull of that thread would never get its turn.
    #[test]
    fn a_blocking_wait_behind_a_pull_of_its_own_loop_is_refused() {
        use crate::ffi::completion::SPAWN_BLOCKING_CALL;
        let limit = Duration::from_secs(20);
        let stream = crate::ffi::stream::dispatch("agent.stream.open", &json!({}))
            .unwrap()
            .unwrap()["stream"]
            .as_str()
            .unwrap()
            .to_owned();
        crate::ffi::c_api::ish_ffi_thread_loop(9_101);
        let held = entered(&stream);
        let blocked = entered(&stream);
        let answer = spawned_wait(&stream, blocked, SPAWN_BLOCKING_CALL)
            .recv_timeout(limit)
            .expect("the blocking wait never ends");
        assert_eq!(answer["ok"], false, "{answer}");
        assert!(
            answer.to_string().contains("await that pull first"),
            "{answer}"
        );
        turns().leave(&stream, blocked);
        // An asynchronous wait, a blocking one on a thread without a loop, and a blocking one behind
        // another thread's pull wait for their turn.
        let queued = entered(&stream);
        let asynchronous = spawned_wait(&stream, queued, 0);
        crate::ffi::c_api::ish_ffi_thread_loop(0);
        let without_loop = spawned_wait(&stream, queued, SPAWN_BLOCKING_CALL);
        crate::ffi::c_api::ish_ffi_thread_loop(9_101);
        let other = {
            let stream = stream.clone();
            std::thread::spawn(move || {
                crate::ffi::c_api::ish_ffi_thread_loop(9_102);
                let ticket = entered(&stream);
                spawned_wait(&stream, ticket, SPAWN_BLOCKING_CALL)
            })
            .join()
            .unwrap()
        };
        for waiting in [&asynchronous, &without_loop, &other] {
            assert!(waiting.recv_timeout(Duration::from_millis(100)).is_err());
        }
        turns().leave(&stream, held);
        for waiting in [&asynchronous, &without_loop] {
            assert_eq!(waiting.recv_timeout(limit).unwrap()["ok"], true);
        }
        turns().leave(&stream, queued);
        assert_eq!(other.recv_timeout(limit).unwrap()["ok"], true);
        crate::ffi::c_api::ish_ffi_thread_loop(0);
        crate::ffi::stream::close_handle(&stream);
    }

    /// Every pull queues: one that names no turn is refused, so no host can pull past an earlier pull.
    #[test]
    fn a_pull_without_a_ticket_is_refused() {
        let request = std::ffi::CString::new(
            json!({"stream": "s", "operation": "agent.stream.advance"}).to_string(),
        )
        .unwrap();
        let answer = unsafe {
            let raw = crate::ffi::c_api::ish_ffi_host_stream_wait(
                request.as_ptr(),
                None,
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            let answer: Value =
                serde_json::from_slice(std::ffi::CStr::from_ptr(raw).to_bytes()).unwrap();
            crate::ffi::c_api::ish_ffi_free(raw);
            answer
        };
        assert_eq!(answer["ok"], false, "{answer}");
        assert!(answer.to_string().contains("ticket"), "{answer}");
    }

    #[test]
    fn an_answer_left_to_the_host_to_receive_is_asked_for_again_until_it_is() {
        let cursors = Cursors::default();
        let advance = |request: &str| {
            let request: Value = serde_json::from_str(request).unwrap();
            let sequence = request["after"].as_u64().unwrap_or(0) + 1;
            json!({"ok": true, "data": {"sequence": sequence, "event": sequence}}).to_string()
        };
        let asked = cursors.ask("s", || true, advance).unwrap()["data"]["receive"].clone();
        assert_eq!(asked["stream"], "s");
        assert_eq!(asked["answer"]["event"], 1);
        // Its caller never had it: the next pull takes the same event.
        assert_eq!(
            cursors.ask("s", || true, advance).unwrap()["data"]["receive"],
            asked
        );
        let answer = Answer::read(&asked["answer"]).unwrap();
        assert!(cursors.receive("s", asked["request"]["after"].as_u64(), answer));
        let next = cursors.ask("s", || true, advance).unwrap();
        assert_eq!(next["data"]["receive"]["answer"]["event"], 2);
    }

    #[test]
    fn a_failed_pull_of_an_iteration_is_one_failure_with_the_closes_failure_as_its_cause() {
        let failed = || json!({"ok": false, "error": "the pull failed"});
        let mut answer = failed();
        failed_iteration(&mut answer, || Err("the close failed".into()));
        assert_eq!(answer["error"], "the pull failed");
        assert_eq!(answer["cause"], "the close failed");
        let mut answer = failed();
        failed_iteration(&mut answer, || Ok(()));
        assert_eq!(answer, failed());
        let mut answer = json!({"ok": true, "data": {}});
        failed_iteration(&mut answer, || {
            panic!("a pull that succeeded closes nothing")
        });
    }

    #[test]
    fn a_cancelled_loop_is_refused_as_cancelled_not_ended() {
        let handle = super::super::host_handle::host_handle_command;
        // A closed handle has no stream to cancel.
        let gone = json!({"action": "new", "owned": true});
        let gone = handle(gone).unwrap()["id"].as_u64().unwrap();
        let cancel = json!({"action": "cancel_iteration", "id": gone});
        assert_eq!(handle(cancel).unwrap(), json!({"close": false}));
        let cell = json!({"action": "new", "handle": "no-such-stream", "owned": true});
        let cell = handle(cell).unwrap()["id"].as_u64().unwrap();
        super::super::host_handle::cancel_for_test(cell);
        let refused = pull("no-such-stream", "agent.stream.advance", Some(cell), false);
        assert!(refused.unwrap_err().contains("stream_cancelled"));
        let read = json!({"action": "read", "id": cell, "subject": "stream"});
        assert!(handle(read).unwrap_err().contains("stream_cancelled"));
        // What only asks about the handle still reads it, and it still closes.
        assert!(handle(json!({"action": "read", "id": cell})).is_ok());
    }

    #[test]
    fn a_left_loop_closes_nothing_of_a_stream_that_is_not_live() {
        let handle = super::super::host_handle::host_handle_command;
        let new = json!({"action": "new", "handle": "no-such-stream", "owned": true});
        let cell = handle(new).unwrap()["id"].as_u64().unwrap();
        let left = handle(json!({"action": "leave", "id": cell})).unwrap();
        let left: serde_json::Value = serde_json::from_str(left.as_str().unwrap()).unwrap();
        assert_eq!(left["data"], json!({"closed": false}));
        assert_eq!(
            handle(json!({"action": "closed", "id": cell})).unwrap(),
            false
        );
    }

    /// A stream that is open in Rust, and a host cell that owns its handle.
    fn open_in_a_cell() -> (String, u64) {
        let stream = crate::ffi::stream::dispatch("agent.stream.open", &json!({}))
            .unwrap()
            .unwrap()["stream"]
            .as_str()
            .unwrap()
            .to_owned();
        let new = json!({"action": "new", "handle": stream, "owned": true});
        let cell = super::super::host_handle::host_handle_command(new).unwrap();
        (stream, cell["id"].as_u64().unwrap())
    }

    /// The data a left loop is answered with for `cell`.
    fn left(cell: u64) -> Value {
        let leave = json!({"action": "leave", "id": cell});
        let left = super::super::host_handle::host_handle_command(leave).unwrap();
        let left: Value = serde_json::from_str(left.as_str().unwrap()).unwrap();
        assert_eq!(left["ok"], true, "{left}");
        left["data"].clone()
    }

    #[test]
    fn a_left_loop_closes_a_live_stream_once() {
        let handle = super::super::host_handle::host_handle_command;
        let (stream, cell) = open_in_a_cell();
        let warnings = crate::ffi::log_capture::Warnings::default();
        let _log = tracing::subscriber::set_default(warnings.clone());
        assert!(crate::ffi::stream::cursor_live(&stream));
        assert_eq!(left(cell), json!({"closed": true}));
        assert!(!crate::ffi::stream::cursor_live(&stream));
        assert_eq!(
            handle(json!({"action": "closed", "id": cell})).unwrap(),
            true
        );
        assert_eq!(left(cell), json!({"closed": false}));
        assert_eq!(warnings.fields(), Vec::<String>::new());
    }

    #[test]
    fn a_left_loop_keeps_the_handle_of_a_stream_that_ended_or_was_cancelled() {
        let handle = super::super::host_handle::host_handle_command;
        let kept = |stream: &str, cell: u64| {
            assert_eq!(left(cell), json!({"closed": false}));
            assert!(crate::ffi::stream::cursor_live(stream));
            let read = handle(json!({"action": "read", "id": cell})).unwrap();
            assert_eq!(read, json!({"handle": stream}));
        };

        // Ended: the pull that answered no event was received.
        let (stream, cell) = open_in_a_cell();
        command(json!({"action": "request", "stream": stream})).unwrap();
        let answer = json!({"sequence": 1, "event": null});
        command(json!({"action": "receive", "stream": stream, "request": {}, "answer": answer}))
            .unwrap();
        assert_eq!(
            command(json!({"action": "ended", "stream": stream})).unwrap(),
            json!({"ended": true})
        );
        kept(&stream, cell);
        handle(json!({"action": "close_native", "id": cell})).unwrap();

        // Cancelled: the close that follows the cancel has not run yet.
        let (stream, cell) = open_in_a_cell();
        let cancel = json!({"action": "cancel_iteration", "id": cell});
        assert_eq!(handle(cancel).unwrap(), json!({"close": true}));
        kept(&stream, cell);
        handle(json!({"action": "close_native", "id": cell})).unwrap();
    }

    #[test]
    fn the_cell_of_a_failed_iteration_pull_is_closed_by_the_pull() {
        let handle = super::super::host_handle::host_handle_command;
        let open = || {
            let new = json!({"action": "new", "handle": "no-such-stream", "owned": true});
            handle(new).unwrap()["id"].as_u64().unwrap()
        };
        let closed = |id: u64| handle(json!({"action": "closed", "id": id})).unwrap();
        // A pull a host makes itself leaves the handle; an iteration's pull closes it.
        let cell = open();
        let answer = pull("no-such-stream", "agent.stream.advance", None, false).unwrap();
        assert_eq!(answer["ok"], false);
        assert_eq!(closed(cell), false);
        let answer = pull("no-such-stream", "agent.stream.advance", Some(cell), false).unwrap();
        assert_eq!(answer["ok"], false);
        assert_eq!(closed(cell), true);
    }
}

#[cfg(test)]
mod demand_tests {
    use super::command;
    use serde_json::json;

    #[test]
    fn cancelling_the_subscription_of_a_closed_stream_closes_nothing() {
        assert_eq!(
            command(json!({"action": "cancel", "stream": null})).unwrap(),
            json!({"close": false})
        );
    }

    #[test]
    fn demand_saturates_and_refuses_what_is_not_positive() {
        let id =
            command(json!({"action":"subscribe","stream":"s"})).unwrap()["subscription"].clone();
        let ask = |n: i64| command(json!({"action":"demand","subscription":id,"n":n}));
        assert_eq!(ask(i64::MAX).unwrap()["next"], "pull");
        assert_eq!(ask(i64::MAX).unwrap()["next"], "idle");
        assert_eq!(ask(i64::MAX).unwrap()["next"], "idle");
        assert!(ask(0).unwrap_err().contains("demand must be positive"));
        assert!(ask(-5).is_err());
    }
}

#[cfg(test)]
mod failed_call_tests {
    #[test]
    fn a_pull_whose_call_failed_closes_the_stream_and_carries_a_failed_close() {
        let mut closed = 0;
        let raw = super::failed_call("lost", Some("native_call_failed"), &Default::default());
        let answer = super::loop_envelope(Some(&raw), || {
            closed += 1;
            Err("close refused".into())
        });
        assert_eq!(closed, 1);
        assert!(
            answer.contains("lost") && answer.contains("close refused"),
            "{answer}"
        );
    }
}
