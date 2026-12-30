//! Blocked event loops: a host thread that runs an event loop makes a blocking operation, and a function
//! of the host that needs that same loop has to answer before the operation can end. Neither ever would,
//! so the function's request is refused (`async_handler_in_sync_call`).
//!
//! The host tells Rust two things: which loop a thread runs (`ish_ffi_thread_loop`) and which loop serves
//! a request (`ish_ffi_callback_on_loop`). An operation says here when it starts to wait and when it stops
//! ([`wait`]), at the place where it waits: an operation that ends by itself never refuses anything. Both
//! sides are looked at under one lock, so it does not matter which comes first. Whether a wait
//! needs a request is the rule of [`super::uses::needed`].

use super::completion::{COMPLETION_ALREADY_COMPLETED, COMPLETION_OK};
use super::uses::{self, Host};
use parking_lot::Mutex;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;

thread_local! {
    /// The event loop whose thread waits for what this thread does (0: none): the loop the thread runs
    /// itself, or, on the thread of a spawned call, the loop of the host thread that blocks on the call.
    static LOOP: Cell<u64> = const { Cell::new(0) };
    /// The thread runs a spawned call whose host thread waits for its result.
    static BLOCKING_CALL: Cell<bool> = const { Cell::new(false) };
    /// The loop that is blocked until the requests this thread makes are answered (0: none).
    static HELD: Cell<u64> = const { Cell::new(0) };
}

/// Requests of this thread hold `event_loop`, until this is dropped.
pub(super) struct Holding(u64);

/// What this thread asks the host from here on is waited for by the thread of `event_loop` (0:
/// none): such a request served on that loop is refused.
pub(super) fn holding(event_loop: u64) -> Holding {
    Holding(HELD.replace(event_loop))
}

impl Drop for Holding {
    fn drop(&mut self) {
        HELD.set(self.0);
    }
}

/// The loop the requests of this thread hold (0: none).
pub(super) fn held() -> u64 {
    HELD.get()
}

/// The calling thread runs a spawned call that the host's thread waits for.
pub(super) fn set_blocking_call() {
    BLOCKING_CALL.with(|blocking| blocking.set(true));
}

/// Whether the host thread waits for this spawned call and runs an event loop, which is blocked with it.
pub(super) fn blocks_its_loop() -> bool {
    BLOCKING_CALL.with(Cell::get) && current() != 0
}

/// The loop that is blocked while the calling thread waits (0: none).
pub(super) fn current() -> u64 {
    LOOP.with(Cell::get)
}

/// What the calling thread does from here on blocks the event loop `event_loop` (0: none).
pub(super) fn set_current(event_loop: u64) {
    LOOP.with(|current| current.set(event_loop));
}

/// A request of the host, as far as the rule reads it.
#[derive(Clone)]
pub(super) struct Asked {
    pub(super) host: Host,
    /// Rust waits for the answer also after the request was cancelled.
    pub(super) awaited: bool,
    pub(super) token: Option<CancellationToken>,
    /// The loop whose thread waits for this very request (0: none, see [`holding`]).
    pub(super) holds: u64,
}

/// What a waiting operation waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Until {
    /// Something the requests lead to: an event, an outcome.
    Answered,
    /// The end of what the operation cancels: a request that is given up on a cancel holds nothing up.
    Cancelled,
}

/// Whether what an operation waits for is on its way already.
type Ready = Box<dyn Fn() -> bool + Send>;

struct Waiting {
    event_loop: u64,
    names: Vec<String>,
    until: Until,
    ready: Ready,
}

#[derive(Default)]
struct Table {
    next: u64,
    waits: HashMap<u64, Waiting>,
    /// The pending requests served on an event loop, by id.
    placed: HashMap<u64, (u64, Asked)>,
}

fn table() -> &'static Mutex<Table> {
    static TABLE: OnceLock<Mutex<Table>> = OnceLock::new();
    TABLE.get_or_init(Mutex::default)
}

impl Waiting {
    /// Whether this operation cannot end before the request `asked`, served on `event_loop`, is answered,
    /// which that loop cannot do before this operation ends.
    fn blocks(&self, event_loop: u64, asked: &Asked) -> bool {
        let cancelled = self.until == Until::Cancelled
            || asked
                .token
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled);
        self.event_loop == event_loop
            && (asked.awaited || !cancelled)
            && uses::needed(&self.names, asked.host)
            && !(self.ready)()
    }
}

/// An operation that waits, until this is dropped.
#[must_use]
pub(super) struct Wait(Option<u64>);

impl Wait {
    pub(super) fn id(&self) -> Option<u64> {
        self.0
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        withdraw(self.0);
    }
}

/// The operations `waits` wait no more: what they waited for has come.
pub(super) fn withdraw(waits: impl IntoIterator<Item = u64>) {
    // Dropped outside the lock: `ready` may hold the last share of a session.
    let mut waits = waits.into_iter().peekable();
    let _gone: Vec<Waiting> = match waits.peek() {
        None => return,
        Some(_) => {
            let mut table = table().lock();
            waits.filter_map(|id| table.waits.remove(&id)).collect()
        }
    };
}

/// An operation that blocks `event_loop` (0: none, nothing happens) starts to wait for what the handles
/// `names` lead to. Every request on that loop it cannot end without is refused, now and
/// until the answer is dropped, unless `ready` says that the operation is about to end.
pub(super) fn wait(
    event_loop: u64,
    names: &[&str],
    until: Until,
    ready: impl Fn() -> bool + Send + 'static,
) -> Wait {
    if event_loop == 0 {
        return Wait(None);
    }
    let waiting = Waiting {
        event_loop,
        names: names.iter().map(|name| (*name).to_owned()).collect(),
        until,
        ready: Box::new(ready),
    };
    let (id, refused) = {
        let mut table = table().lock();
        let refused: Vec<u64> = table
            .placed
            .iter()
            .filter(|(_, (on, asked))| waiting.blocks(*on, asked))
            .map(|(id, _)| *id)
            .collect();
        table.next += 1;
        let id = table.next;
        table.waits.insert(id, waiting);
        (id, refused)
    };
    for request in refused {
        super::completion::refuse(request);
    }
    Wait(Some(id))
}

/// The host serves the pending request `id` on the event loop `event_loop` (0: on none). Answers a
/// `COMPLETION_*` status: `COMPLETION_ALREADY_COMPLETED` also when an operation that blocks that loop
/// cannot end without the answer, and the request was refused for it.
/// On no loop the function is about to start, so one that must not any more is refused too
/// ([`super::completion::over_before_start`]).
pub(super) fn place(id: u64, event_loop: u64) -> i32 {
    if event_loop == 0 && super::completion::over_before_start(id) {
        return COMPLETION_ALREADY_COMPLETED;
    }
    {
        let mut table = table().lock();
        table.placed.remove(&id);
        // Looked up under the table's lock: a request that ends later is taken out by `Ended`.
        let asked = match super::completion::asked(id) {
            Ok(asked) => asked,
            Err(status) => return status,
        };
        if event_loop == 0 {
            return COMPLETION_OK;
        }
        let blocked = asked.holds == event_loop
            || table
                .waits
                .values()
                .any(|waiting| waiting.blocks(event_loop, &asked));
        if !blocked {
            table.placed.insert(id, (event_loop, asked));
            return COMPLETION_OK;
        }
    }
    super::completion::refuse(id);
    COMPLETION_ALREADY_COMPLETED
}

/// Takes a request out of the table when its requester is done with it.
pub(super) struct Ended(pub(super) u64);

impl Drop for Ended {
    fn drop(&mut self) {
        table().lock().placed.remove(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::c_api::{ish_ffi_callback_on_loop, ish_ffi_thread_loop};
    use crate::ffi::completion::{self, CompletionHost, AWAITED_THROUGH_CANCEL, CANCEL_NOTICE};
    use crate::ffi::stream;
    use serde_json::{json, Value};
    use std::ffi::{c_char, c_void, CStr};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::time::Duration;

    const LIMIT: Duration = Duration::from_secs(20);

    unsafe extern "C" fn told(
        id: u64,
        name: *const c_char,
        args: *const c_char,
        user: *mut c_void,
    ) {
        let text = |text| CStr::from_ptr(text).to_string_lossy().into_owned();
        let _ =
            (*(user as *const Sender<(u64, String, String)>)).send((id, text(name), text(args)));
    }

    /// A host whose session serves `handle`, with one request pending.
    struct Pending {
        id: u64,
        notices: Receiver<(u64, String, String)>,
        answer: Receiver<Result<String, String>>,
    }

    fn pending(handle: &str, awaited: bool, token: CancellationToken) -> Pending {
        let (sender, notices) = channel();
        let user = Box::into_raw(Box::new(sender)) as usize;
        uses::serves((told as *const () as usize, user), vec![handle.to_owned()]);
        let (answered, answer) = channel();
        std::thread::spawn(move || {
            AWAITED_THROUGH_CANCEL.with(|flag| flag.set(awaited));
            let host = CompletionHost {
                notify: told,
                user_data: user,
                token: Some(token),
                timeout: None,
                closed: CancellationToken::new(),
                inflight: Default::default(),
                answers_failures: false,
            };
            let _ = answered.send(host.request_text("tool", &json!({})));
        });
        let (id, _, _) = notices.recv_timeout(LIMIT).expect("the host is asked");
        Pending {
            id,
            notices,
            answer,
        }
    }

    impl Pending {
        fn new(handle: &str) -> Self {
            pending(handle, false, CancellationToken::new())
        }

        /// The request was refused, and the host told that it is over.
        fn refused(&self) {
            let error = self
                .answer
                .recv_timeout(LIMIT)
                .expect("the request still waits")
                .unwrap_err();
            assert!(error.contains("async_handler_in_sync_call"), "{error}");
            let (_, name, args) = self.notices.recv_timeout(LIMIT).expect("no notice");
            assert_eq!(name, CANCEL_NOTICE);
            let notice: Value = serde_json::from_str(&args).unwrap();
            assert_eq!(notice["id"], self.id);
            assert_eq!(
                ish_ffi_callback_on_loop(self.id, 1),
                COMPLETION_ALREADY_COMPLETED
            );
        }

        /// The request was not refused: the host's answer is the one its requester gets.
        fn answered(&self) {
            assert_eq!(
                completion::finish(self.id, Ok("done".into())),
                COMPLETION_OK
            );
            assert_eq!(self.answer.recv_timeout(LIMIT).unwrap().unwrap(), "done");
        }
    }

    fn waits(event_loop: u64, name: &str) -> Wait {
        wait(event_loop, &[name], Until::Answered, || false)
    }

    /// The rule does not depend on which comes first, the wait or the request.
    #[test]
    fn a_request_on_the_loop_an_operation_blocks_is_refused_in_either_order() {
        let first = Pending::new("loops_order");
        let wait = waits(7_001, "loops_order");
        assert_eq!(
            ish_ffi_callback_on_loop(first.id, 7_001),
            COMPLETION_ALREADY_COMPLETED
        );
        first.refused();
        drop(wait);
        let second = Pending::new("loops_order");
        assert_eq!(ish_ffi_callback_on_loop(second.id, 7_001), COMPLETION_OK);
        let _wait = waits(7_001, "loops_order");
        second.refused();
    }

    /// Another loop, a handle that does not lead to the host, what is on its way already, a wait that is over, a
    /// request taken off the loop: the operation can end without the answer.
    #[test]
    fn an_operation_that_can_end_without_the_answer_refuses_nothing() {
        let request = Pending::new("loops_free");
        let _elsewhere = waits(7_003, "loops_free");
        let _none = waits(0, "loops_free");
        let _unrelated = waits(7_002, "loops_other");
        let _coming = wait(7_002, &["loops_free"], Until::Answered, || true);
        drop(waits(7_002, "loops_free"));
        assert_eq!(ish_ffi_callback_on_loop(request.id, 7_002), COMPLETION_OK);
        drop(wait(7_002, &["loops_free"], Until::Answered, || true));
        drop(waits(7_002, "loops_other"));
        assert_eq!(ish_ffi_callback_on_loop(request.id, 0), COMPLETION_OK);
        drop(waits(7_002, "loops_free"));
        request.answered();
        assert_eq!(
            ish_ffi_callback_on_loop(request.id, 7_002),
            COMPLETION_ALREADY_COMPLETED
        );
        assert_eq!(
            ish_ffi_callback_on_loop(u64::MAX, 7_002),
            completion::COMPLETION_UNKNOWN_ID
        );
    }

    /// An operation that cancels what it waits for is held up only by a request Rust awaits through the cancel.
    #[test]
    fn a_close_refuses_only_what_a_cancel_does_not_end() {
        let given_up = Pending::new("loops_close");
        let awaited = pending("loops_close", true, CancellationToken::new());
        for request in [&given_up, &awaited] {
            assert_eq!(ish_ffi_callback_on_loop(request.id, 7_004), COMPLETION_OK);
        }
        let _wait = wait(7_004, &["loops_close"], Until::Cancelled, || false);
        awaited.refused();
        given_up.answered();
    }

    fn call(operation: &str, stream: &str) -> Value {
        let answer = crate::ffi::ish_invoke_json(operation, &stream::behind(stream).to_string());
        serde_json::from_str(&answer).unwrap()
    }

    /// The pull and the result of a stream: an event that is there, or on its way, is taken and nothing is
    /// refused; the pull and the result that would wait for the request end because it is refused.
    #[test]
    fn a_stream_operation_on_the_loop_refuses_the_request_it_waits_for() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let ahead = Arc::new(AtomicBool::new(true));
        let behind = ahead.clone();
        let (handle, producer) = stream::open_attached(move || behind.load(Ordering::SeqCst));
        ish_ffi_thread_loop(7_005);
        let served = Pending::new(&handle);
        assert_eq!(ish_ffi_callback_on_loop(served.id, 7_005), COMPLETION_OK);
        producer.push(json!({"n": 1}));
        assert_eq!(
            call("agent.stream.advance", &handle)["data"]["event"]["n"],
            1
        );
        // Nothing buffered, but the producer has an event it has not delivered yet.
        let (late, name) = (producer.clone(), handle.clone());
        let delivering = std::thread::spawn(move || {
            while !waiting_on(&name) {
                std::thread::yield_now();
            }
            late.push(json!({"n": 2}));
        });
        assert_eq!(
            call("agent.stream.advance", &handle)["data"]["event"]["n"],
            2
        );
        delivering.join().unwrap();
        served.answered();

        ahead.store(false, Ordering::SeqCst);
        for operation in ["agent.stream.advance", "agent.stream.result"] {
            let request = Pending::new(&handle);
            assert_eq!(ish_ffi_callback_on_loop(request.id, 7_005), COMPLETION_OK);
            let turn = producer.clone();
            let ended = std::thread::spawn(move || {
                request.refused();
                match operation {
                    "agent.stream.advance" => turn.finish(),
                    _ => turn.record_outcome(&Ok(json!({}))),
                }
            });
            assert_eq!(call(operation, &handle)["ok"], true, "{operation}");
            ended.join().unwrap();
        }
        ish_ffi_thread_loop(0);
        assert!(stream::close_handle(&handle));
    }

    fn waiting_on(name: &str) -> bool {
        let table = table().lock();
        let found = table
            .waits
            .values()
            .any(|waiting| waiting.names.iter().any(|known| known == name));
        found
    }

    /// The thread of a blocking call holds its caller's loop; the thread of an asynchronous one holds none.
    #[test]
    fn a_blocking_spawned_call_holds_the_loop_of_the_thread_that_made_it() {
        use crate::ffi::c_api::ish_ffi_spawn_completion;
        for (handlers, blocks) in [(completion::SPAWN_BLOCKING_CALL, true), (0, false)] {
            let (handle, producer) = stream::open_attached(|| false);
            let request = Pending::new(&handle);
            assert_eq!(ish_ffi_callback_on_loop(request.id, 7_006), COMPLETION_OK);
            let (sender, done) = channel::<(u64, String, String)>();
            let user = Box::into_raw(Box::new(sender)) as *mut c_void;
            let payload = std::ffi::CString::new(
                json!({"operation": "agent.stream.advance", "payload": {"stream": handle}})
                    .to_string(),
            )
            .unwrap();
            ish_ffi_thread_loop(7_006);
            let status = unsafe {
                ish_ffi_spawn_completion(
                    c"ish_ffi_call".as_ptr(),
                    payload.as_ptr(),
                    None,
                    Some(told),
                    user,
                    0,
                    0,
                    handlers,
                )
            };
            ish_ffi_thread_loop(0);
            assert_eq!(status, 0);
            if blocks {
                request.refused();
            } else {
                request.answered();
            }
            producer.push(json!({"n": 1}));
            assert_eq!(done.recv_timeout(LIMIT).unwrap().1, "__ish_done");
        }
    }
}
