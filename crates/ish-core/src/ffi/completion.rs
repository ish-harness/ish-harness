//! Completion-based host callbacks.
//!
//! The synchronous callback mode (`IshToolCallCallback`) blocks the Rust thread inside a host
//! function pointer until the host returns a result. A host whose handlers are asynchronous
//! (Node.js through koffi, Python through ctypes and asyncio) cannot return synchronously, so its
//! handlers serialize and a handler that waits on another deadlocks.
//!
//! In completion mode Rust instead hands the host a pending request `(id, name, args_json)`
//! through a notify function pointer and waits on that id only. The host returns from the notify
//! at once and completes the id later, from any thread, with `ish_ffi_callback_complete`,
//! `ish_ffi_callback_fail` or `ish_ffi_callback_cancel`. Any number of requests of one run can be
//! outstanding at the same time.
//!
//! Ids are process-wide, start at 1 and are never reused. A request ends exactly once: by
//! completion, by cancellation of the run token, or by its deadline. Completing an id that is not
//! pending is a status code, never undefined behaviour.

use super::host_ops::HostCall;
use super::IshCompletionCallback;
use parking_lot::{Condvar, Mutex, MutexGuard, RwLock};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The completion was delivered to the waiting request.
pub const COMPLETION_OK: i32 = 0;
/// The id was never issued.
pub const COMPLETION_UNKNOWN_ID: i32 = 1;
/// The id was issued but already finished (completed, cancelled, timed out or abandoned).
pub const COMPLETION_ALREADY_COMPLETED: i32 = 2;
/// A required pointer was null or a string was not valid UTF-8.
pub const COMPLETION_INVALID_ARGUMENT: i32 = 3;
/// The failure was delivered and no error envelope will ever name it: its requester answers a handler
/// failure itself (a server's response, a fleet job's recorded error), so the host drops the error
/// object it kept for the request. Only a failure report (`ish_ffi_callback_fail`,
/// `ish_ffi_callback_reject_async`) answers it; a host keeps a failure's error object only after
/// [`COMPLETION_OK`].
pub const COMPLETION_FAILURE_ANSWERED: i32 = 4;
/// `ish_ffi_spawn_completion` and `ish_ffi_pump_spawn`: the host was quiesced, nothing was started.
pub const SPAWN_HOSTS_QUIESCED: i32 = 6;

/// Whether the host may proceed after a completion-bridge status.
pub(super) fn host_status(kind: &str, value: Value) -> Result<Value, String> {
    let status = value
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .ok_or("invalid status")?;
    let accepted = match kind {
        "on_loop" => super::c_api::host_completion_start(status),
        "placed" | "await" | "failure" | "spawn" | "chunk" => {
            super::c_api::host_completion_accepted(status)
        }
        _ => return Err("unknown completion status".into()),
    };
    let mut answer = json!({"accepted": accepted});
    // A refused chunk or start is the call's own error: Rust names it, the host raises it.
    let code = match kind {
        "chunk" => Some("chunk_refused"),
        "spawn" => Some("spawn_failed"),
        _ => None,
    };
    if let Some(code) = code.filter(|_| !accepted) {
        answer["failure"] =
            super::host_failure::checked_host_code_envelope(code, json!({"status": status}))?;
    }
    Ok(answer)
}

pub(crate) const CANCELLED: &str = "operation cancelled";
/// The error of a tool request whose run was cancelled before its function started.
pub(crate) const CANCELLED_BEFORE_START: &str = crate::engine::batch::CANCELLED_BEFORE_START;
/// Prefix of the error of a request that missed its deadline. Error code `handler_timeout`.
pub(crate) const HANDLER_TIMEOUT_PREFIX: &str = "HandlerTimeout:";
/// Prefix of the error of a run whose host reported a handler failure. Error code
/// `stream_handler_failed`.
pub(crate) const STREAM_HANDLER_FAILED_PREFIX: &str = "StreamHandlerFailed: ";
/// Reserved callback name Rust sends (with id 0) when it abandons a pending request.
pub(crate) const CANCEL_NOTICE: &str = "__ish_cancel";
/// How often a waiting request looks at its cancellation token. Completions wake it at once.
const POLL: Duration = Duration::from_millis(5);

thread_local! {
    /// Set on the host callback thread of a request the run awaits even after its token fired.
    pub(crate) static AWAITED_THROUGH_CANCEL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the last request of this thread was kept from starting by the cancel of its run: no function of the host
    /// ran. Its error text says the same, but a function that ran can fail with any text.
    static NEVER_STARTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Default)]
struct Slot {
    result: Mutex<Option<Result<String, String>>>,
    ready: Condvar,
    /// Set by the first completion, so a second one is `COMPLETION_ALREADY_COMPLETED` even after the waiter took
    /// the result out of `result`, and by whoever gives the request up.
    completed: std::sync::atomic::AtomicBool,
    /// Set by the host's completion alone: a request given up is owed its `__ish_cancel` notice while this is unset.
    answered: std::sync::atomic::AtomicBool,
    /// Partial output of a streaming request (`ish_ffi_callback_chunk`), when the waiting caller
    /// accepts it.
    chunks: Option<ChunkSink>,
    /// A blocking call asked: nothing can wait for a function that answers later ([`answers_later`]).
    blocking: bool,
    /// Set when the host failed the request (`ish_ffi_callback_fail`).
    host_failed: std::sync::atomic::AtomicBool,
    /// The requester answers a failure of this request itself and never names it
    /// ([`CompletionHost::answers_failures`]).
    failure_answered: bool,
    /// What the rule of a blocked event loop reads ([`super::loops`]).
    asked: Option<super::loops::Asked>,
    /// The tokens that keep the function of the host from starting ([`over_before_start`]): those of a plain tool
    /// request, which is awaited through a cancel only once its function runs.
    keeps_from_starting: Vec<CancellationToken>,
    /// Refused ([`refuse`]): a function of the host may still run, so its `__ish_cancel` notice is owed.
    refused: std::sync::atomic::AtomicBool,
    /// Ended by [`over_before_start`]: no function of the host ran for it.
    never_started: std::sync::atomic::AtomicBool,
}

/// Receiver of the partial output of one streaming request.
pub(crate) type ChunkSink = Arc<dyn Fn(String) + Send + Sync>;

std::thread_local! {
    /// Sink for the partial output of the next request issued on this thread (see [`with_chunk_sink`]).
    static CHUNK_SINK: std::cell::RefCell<Option<ChunkSink>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `body` so that a completion request it issues on this thread accepts partial output: each
/// `ish_ffi_callback_chunk(id, text)` for that request is sent to `sink`.
pub(crate) fn with_chunk_sink<R>(sink: ChunkSink, body: impl FnOnce() -> R) -> R {
    let previous = CHUNK_SINK.with(|slot| slot.borrow_mut().replace(sink));
    let result = body();
    CHUNK_SINK.with(|slot| *slot.borrow_mut() = previous);
    result
}

/// The `reason` of the host error `chunk_refused` for a non-zero `ish_ffi_callback_chunk` status: `unknown_request`
/// (1, the id was never issued), `request_finished` (2, the request already completed, failed, was cancelled, timed
/// out or was abandoned), `invalid_text` (3, the text was NULL or not UTF-8); any other status is `unknown_status`.
pub(crate) fn chunk_refusal_reason(status: i64) -> &'static str {
    match status {
        s if s == i64::from(COMPLETION_UNKNOWN_ID) => "unknown_request",
        s if s == i64::from(COMPLETION_ALREADY_COMPLETED) => "request_finished",
        s if s == i64::from(COMPLETION_INVALID_ARGUMENT) => "invalid_text",
        _ => "unknown_status",
    }
}

/// Whether the request `id` still waits for its answer.
pub(super) fn waiting(id: u64) -> bool {
    pending(id).is_ok()
}

/// Whether the request `id` was issued and ended: nobody waits for an answer of its function any more.
pub(super) fn over(id: u64) -> bool {
    pending(id).map_or_else(
        |status| status == COMPLETION_ALREADY_COMPLETED,
        |slot| slot.completed.load(Ordering::SeqCst),
    )
}

/// Whether the function of the request `id`, which has not started, must not start: the request is [`over`], or it
/// calls a tool of a run that was cancelled meanwhile. That request ends here, as one that never ran.
pub(super) fn over_before_start(id: u64) -> bool {
    let cancelled = pending(id).is_ok_and(|slot| {
        slot.keeps_from_starting
            .iter()
            .any(CancellationToken::is_cancelled)
    });
    if cancelled {
        if let Ok(slot) = pending(id) {
            slot.never_started.store(true, Ordering::SeqCst);
        }
        finish(id, Err(CANCELLED_BEFORE_START.into()));
    }
    over(id)
}

/// Deliver partial output to the pending request `id`. Returns a `COMPLETION_*` status; a request
/// that does not accept partial output ignores it (`COMPLETION_OK`).
pub(crate) fn chunk(id: u64, text: String) -> i32 {
    let slot = match pending(id) {
        Ok(slot) => slot,
        Err(status) => return status,
    };
    // The slot's own lock orders a chunk against the end of the request: the completion (and a
    // request given up) marks the slot `completed` under it, so no chunk reaches the sink after the
    // result, even one that arrives after the waiter took the result. The sink runs without the
    // lock of every pending request.
    let _result = slot.result.lock();
    if slot.completed.load(Ordering::SeqCst) {
        return COMPLETION_ALREADY_COMPLETED;
    }
    if let Some(sink) = &slot.chunks {
        sink(text);
    }
    COMPLETION_OK
}

struct Registry {
    next: AtomicU64,
    pending: Mutex<HashMap<u64, Arc<Slot>>>,
}

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| Registry {
        next: AtomicU64::new(1),
        pending: Mutex::new(HashMap::new()),
    })
}

/// A fresh id from the completion request counter (also the id of a failed classic callback, so
/// every host callback failure has a process-unique id).
pub(crate) fn allocate_id() -> u64 {
    registry().next.fetch_add(1, Ordering::SeqCst)
}

/// Deliver `outcome` to the request waiting on `id`. Returns a `COMPLETION_*` status.
pub(crate) fn finish(id: u64, outcome: Result<String, String>) -> i32 {
    finish_with(id, outcome, false, None).unwrap_or(COMPLETION_ALREADY_COMPLETED)
}

/// [`finish`] for a thread's teardown: it waits at most `wait` for each lock, and answers `None` with the request left as it
/// is when one stays taken (the thread that holds it may be gone).
pub(crate) fn finish_within(
    id: u64,
    outcome: Result<String, String>,
    wait: Duration,
) -> Option<i32> {
    finish_with(id, outcome, false, Some(wait))
}

/// The host completed request `id` with `text` (`ish_ffi_callback_complete`). An answer with a number no 64-bit float can hold
/// fails the request as Rust's own refusal. Returns a `COMPLETION_*` status.
pub(crate) fn complete(id: u64, text: String) -> i32 {
    let outcome = if super::answer_has_out_of_range_number(&text) {
        Err(super::out_of_range_answer())
    } else {
        Ok(text)
    };
    finish(id, outcome)
}

/// The host failed request `id` with `error` (`ish_ffi_callback_fail`): its error is a host callback
/// failure with that id. Returns a `COMPLETION_*` status.
pub(crate) fn fail(id: u64, error: String) -> i32 {
    finish_with(id, Err(error), true, None).unwrap_or(COMPLETION_ALREADY_COMPLETED)
}

/// The guard of `lock`, waited for at most `wait` (`None`: without a limit, so there is always one).
fn lock_within<T>(lock: &Mutex<T>, wait: Option<Duration>) -> Option<MutexGuard<'_, T>> {
    match wait {
        Some(wait) => lock.try_lock_for(wait),
        None => Some(lock.lock()),
    }
}

/// The pending request `id`, or the status of one that is not pending.
fn pending(id: u64) -> Result<Arc<Slot>, i32> {
    pending_in(&registry().pending.lock(), id)
}

fn pending_in(pending: &HashMap<u64, Arc<Slot>>, id: u64) -> Result<Arc<Slot>, i32> {
    match pending.get(&id) {
        Some(slot) => Ok(slot.clone()),
        None if id == 0 || id >= registry().next.load(Ordering::SeqCst) => {
            Err(COMPLETION_UNKNOWN_ID)
        }
        None => Err(COMPLETION_ALREADY_COMPLETED),
    }
}

/// What the rule of a blocked event loop reads of the pending request `id`, or the status of a request
/// that is over.
pub(super) fn asked(id: u64) -> Result<super::loops::Asked, i32> {
    let slot = pending(id)?;
    if slot.completed.load(Ordering::SeqCst) {
        return Err(COMPLETION_ALREADY_COMPLETED);
    }
    slot.asked.clone().ok_or(COMPLETION_ALREADY_COMPLETED)
}

/// Refuse the request `id`: its function answers later, and the operation that asked cannot wait for that (it blocks
/// the thread or the event loop that would serve it). The function may run already, so the host gets the request's
/// `__ish_cancel` notice. Returns a `COMPLETION_*` status.
pub(super) fn refuse(id: u64) -> i32 {
    if let Ok(slot) = pending(id) {
        slot.refused.store(true, Ordering::SeqCst);
    }
    fail(
        id,
        ish_data_plane::host_error::async_handler_in_sync_call_report(),
    )
}

/// The function the host has for the request `id` answers later. A blocking call cannot wait for that: the request is
/// refused ([`refuse`]). Returns `COMPLETION_OK` when the call waits for the answer, else the `COMPLETION_*` status of
/// a request that is over.
pub(super) fn answers_later(id: u64) -> i32 {
    match pending(id) {
        Err(status) => status,
        Ok(slot) if slot.completed.load(Ordering::SeqCst) => COMPLETION_ALREADY_COMPLETED,
        Ok(slot) if slot.blocking => {
            refuse(id);
            COMPLETION_ALREADY_COMPLETED
        }
        Ok(_) => COMPLETION_OK,
    }
}

fn finish_with(
    id: u64,
    outcome: Result<String, String>,
    host_failed: bool,
    wait: Option<Duration>,
) -> Option<i32> {
    let found = pending_in(&*lock_within(&registry().pending, wait)?, id);
    let slot = match found {
        Ok(slot) => slot,
        Err(status) => return Some(status),
    };
    #[cfg(test)]
    super::test_pause::at("completion.finish.slot", &id.to_string());
    // Taken without the lock of every pending request: the slot's lock is held while a chunk of
    // this request is delivered ([`chunk`]), and no other request waits for that.
    let mut result = lock_within(&slot.result, wait)?;
    if slot.completed.swap(true, Ordering::SeqCst) {
        return Some(COMPLETION_ALREADY_COMPLETED);
    }
    slot.answered.store(true, Ordering::SeqCst);
    slot.host_failed.store(host_failed, Ordering::SeqCst);
    *result = Some(outcome);
    slot.ready.notify_all();
    Some(if host_failed && slot.failure_answered {
        COMPLETION_FAILURE_ANSWERED
    } else {
        COMPLETION_OK
    })
}

/// Run `body` while this thread holds the lock of every pending request.
#[cfg(test)]
pub(crate) fn while_every_request_is_locked<R>(body: impl FnOnce() -> R) -> R {
    let _pending = registry().pending.lock();
    body()
}

/// Bit set in the `handlers` argument of `ish_ffi_spawn_completion` and `ish_ffi_pump_spawn` by a host's
/// blocking call (the caller waits for the result on its own thread). Rust then lets one handler of the call
/// run at a time ([`BLOCKING_HANDLER_BOUND`]); a call without the bit (an asynchronous call) is not bounded
/// by Rust. The bit is not one of the handler kinds and never reaches an entry point.
pub const SPAWN_BLOCKING_CALL: u32 = 1 << 31;
/// The most handlers of a blocking call that run at once: one, in every SDK.
pub const BLOCKING_HANDLER_BOUND: usize = 1;

/// Handler slots of one call: a request waits here until fewer than `limit` of its handlers are running.
pub(crate) struct HandlerGate {
    limit: usize,
    running: Mutex<usize>,
    freed: Condvar,
}

/// A slot of a [`HandlerGate`], released when dropped (the request completed, was cancelled or timed out).
pub(crate) struct HandlerSlot(Arc<HandlerGate>);

impl Drop for HandlerSlot {
    fn drop(&mut self) {
        *self.0.running.lock() -= 1;
        self.0.freed.notify_one();
    }
}

type GateKey = (usize, usize);

/// The gate of each `(notify, user_data)` pair and the bounded calls that share it.
type Gates = Mutex<HashMap<GateKey, (Arc<HandlerGate>, usize)>>;

fn gates() -> &'static Gates {
    static GATES: OnceLock<Gates> = OnceLock::new();
    GATES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Bounds the handlers a call serves through `notify`/`user_data` to `limit` until the returned guard drops.
/// Calls that serve through the same pair share one gate (the first call's limit), so a second call never
/// lifts the bound of the first.
pub(crate) fn bound_handlers(
    notify: IshCompletionCallback,
    user_data: usize,
    limit: usize,
) -> impl Drop {
    struct Release(GateKey);
    impl Drop for Release {
        fn drop(&mut self) {
            let mut gates = gates().lock();
            if let Some((_, calls)) = gates.get_mut(&self.0) {
                *calls -= 1;
                if *calls == 0 {
                    gates.remove(&self.0);
                }
            }
        }
    }
    let key = (notify as usize, user_data);
    let mut gates = gates().lock();
    let (_, calls) = gates.entry(key).or_insert_with(|| {
        (
            Arc::new(HandlerGate {
                limit,
                running: Mutex::new(0),
                freed: Condvar::new(),
            }),
            0,
        )
    });
    *calls += 1;
    Release(key)
}

impl HandlerGate {
    /// Waits for a free slot; `None` when `abandoned` turned true first.
    fn acquire(self: &Arc<Self>, abandoned: &dyn Fn() -> bool) -> Option<HandlerSlot> {
        let mut running = self.running.lock();
        while *running >= self.limit {
            if abandoned() {
                return None;
            }
            self.freed.wait_for(&mut running, POLL);
        }
        *running += 1;
        Some(HandlerSlot(self.clone()))
    }
}

/// Rust side of one completion-mode host.
pub(crate) struct CompletionHost {
    pub(crate) notify: IshCompletionCallback,
    pub(crate) user_data: usize,
    pub(crate) token: Option<CancellationToken>,
    pub(crate) timeout: Option<Duration>,
    /// Cancelled when the native call that owns this host returns: a Rust thread that outlived
    /// the call (an abandoned model or tool request) stops waiting at once.
    pub(crate) closed: CancellationToken,
    /// The requests of this host still waiting for a completion, and the gate that keeps `notify`
    /// from being called once [`CompletionHost::close`] returned.
    pub(crate) inflight: Inflight,
    /// Every handler failure of this host is answered by its requester (an HTTP server's response, a
    /// fleet job's recorded error) and never named by an error envelope: a failure report is
    /// answered [`COMPLETION_FAILURE_ANSWERED`].
    pub(crate) answers_failures: bool,
}

/// The requests of one [`CompletionHost`] still waiting for a completion.
///
/// Whoever abandons a request (its waiting thread, or [`CompletionHost::close`]) ends it, so that a
/// later completion is answered [`COMPLETION_ALREADY_COMPLETED`], and only then sends its
/// `__ish_cancel`, so the host gets one notice for every request Rust abandons. `close` ends every
/// request still waiting before it returns, also one whose waiting thread has not noticed yet: no
/// request is open once the notice that follows the close (`__ish_done`) is sent.
///
/// Every call of `notify` by a request is made while `closing` is read-held and false; `close` sets
/// it under the write lock before it takes the remaining ids. A request that checked the host was
/// open therefore finishes its call of `notify` before `close` returns, and a request that comes
/// later sees the host closed and never calls it: the host may release `notify` and its `user_data`
/// as soon as the owning call returned.
#[derive(Default)]
pub(crate) struct Inflight {
    /// Set once `close` started: no request calls `notify` again.
    closing: RwLock<bool>,
    ids: Mutex<HashMap<u64, Sent>>,
    /// When the host's requests stop being awaited after the run's token fired: one deadline for
    /// the whole cancelled run, set by the first request that saw the token fired.
    cancelled_run_deadline: Mutex<Option<Instant>>,
}

/// A request the host was asked and Rust still waits for.
struct Sent {
    slot: Arc<Slot>,
    /// The host already got this request's `__ish_cancel` and still completes it (a request awaited
    /// through a cancel).
    told: bool,
}

/// End request `id` without a result, unless it has one: from here on a completion or a chunk of it
/// is answered [`COMPLETION_ALREADY_COMPLETED`]. Answers whether its `__ish_cancel` notice is owed: it was ended
/// here, or refused.
fn abandon(id: u64, slot: &Slot) -> bool {
    registry().pending.lock().remove(&id);
    // Under the slot's lock: a chunk being delivered now is finished first.
    let _result = slot.result.lock();
    slot.completed.store(true, Ordering::SeqCst);
    !slot.answered.load(Ordering::SeqCst) || slot.refused.load(Ordering::SeqCst)
}

impl Inflight {
    /// The deadline of the cancelled run: [`crate::engine::batch::CANCELLED_CALL_GRACE`] after the
    /// first request of this host saw the run's token fired.
    fn cancelled_run_deadline(&self) -> Instant {
        *self
            .cancelled_run_deadline
            .lock()
            .get_or_insert_with(|| Instant::now() + crate::engine::batch::CANCELLED_CALL_GRACE)
    }

    fn cancelled_run_deadline_passed(&self) -> bool {
        self.cancelled_run_deadline
            .lock()
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

/// Allocations that Rust threads detached from a finished native call may still read for a
/// moment (a host whose `closed` token was just cancelled). They are freed after a grace period.
type Retired = (Instant, Box<dyn std::any::Any + Send>);

pub(crate) fn retire<T: Send + 'static>(value: Box<T>) {
    static RETIRED: OnceLock<Mutex<std::collections::VecDeque<Retired>>> = OnceLock::new();
    const GRACE: Duration = Duration::from_secs(30);
    let mut retired = RETIRED
        .get_or_init(|| Mutex::new(std::collections::VecDeque::new()))
        .lock();
    let now = Instant::now();
    while retired
        .front()
        .is_some_and(|(at, _)| now.duration_since(*at) >= GRACE)
    {
        retired.pop_front();
    }
    retired.push_back((now, value));
}

/// Set by [`quiesce_hosts`]: no host `notify` is called again in this process.
static HOSTS_QUIESCED: AtomicBool = AtomicBool::new(false);
/// Read-held during every call of a host's `notify`.
static NOTIFYING: RwLock<()> = RwLock::new(());

/// Call a host's `notify` through `call`, unless the hosts were quiesced ([`quiesce_hosts`]): then
/// nothing is called and `None` is answered. Every call of a `notify` pointer goes through here.
pub(super) fn notify_host<R>(call: impl FnOnce() -> R) -> Option<R> {
    // Recursive: a host may issue another request from inside `notify` while `quiesce_hosts` waits.
    let _notifying = NOTIFYING.read_recursive();
    // Read under the lock: `quiesce_hosts` sets it first and then waits for the lock.
    (!hosts_quiesced()).then(|| {
        super::host_threads::called();
        call()
    })
}

/// Whether [`quiesce_hosts`] was called: nothing that would call a host is started any more.
pub(crate) fn hosts_quiesced() -> bool {
    HOSTS_QUIESCED.load(Ordering::SeqCst)
}

/// The spawned calls whose `__ish_done` the host still waits for: its `notify` and `user_data`, by number.
static OPEN_CALLS: Mutex<BTreeMap<u64, (IshCompletionCallback, usize)>> =
    Mutex::new(BTreeMap::new());

/// A spawned call begins; the number [`end_call`] takes. `None` once the hosts were quiesced: the
/// call must not start, because nothing would tell its host that it ended.
pub(super) fn begin_call(notify: IshCompletionCallback, user_data: usize) -> Option<u64> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut open = OPEN_CALLS.lock();
    // Read under the lock [`quiesce_hosts`] takes the open calls with, after it set the flag.
    if hosts_quiesced() {
        return None;
    }
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    open.insert(number, (notify, user_data));
    Some(number)
}

/// Call `number` never started. False when [`quiesce_hosts`] already told its host that it ended.
pub(super) fn drop_call(number: u64) -> bool {
    OPEN_CALLS.lock().remove(&number).is_some()
}

/// Tells the host that call `number` ended with `response`. Once the hosts were quiesced nothing is
/// told: [`quiesce_hosts`] ends the calls that are still open.
pub(super) fn end_call(number: u64, response: &CStr) {
    notify_host(|| {
        let call = OPEN_CALLS.lock().remove(&number);
        if let Some((notify, user_data)) = call {
            notify_done(notify, user_data, response);
        }
    });
}

/// The `__ish_done` of a spawned call: through the pump a routed session's notices queue in, after the
/// ones the call itself queued there (`__ish_cancel`), never past them.
fn notify_done(notify: IshCompletionCallback, user_data: usize, response: &CStr) {
    let text = response.to_string_lossy();
    if !super::pump::routed(notify, user_data, 0, "__ish_done", &text) {
        // SAFETY: `user_data` is valid until the call's `__ish_done`, which is sent once: whoever
        // sends it took the call out of `OPEN_CALLS`.
        unsafe {
            notify(
                0,
                c"__ish_done".as_ptr(),
                response.as_ptr(),
                user_data as *mut c_void,
            );
        }
    }
}

/// The answer of a call that is still open when the hosts are quiesced: the error of a call that is
/// spawned after it.
fn refused_call() -> String {
    super::host_failure::checked_host_code_envelope(
        "spawn_failed",
        json!({"status": SPAWN_HOSTS_QUIESCED}),
    )
    .unwrap_or_else(super::error_envelope)
    .to_string()
}

/// Stop calling into the host, for a host runtime that is shutting down (`ish_ffi_host_quiesce`):
/// waits for every `notify` call running now, and none is made after this returns. A request Rust
/// would send from then on fails as cancelled and a notice is dropped, the queued ones included.
/// The last calls are made from here: every spawned call that is still open gets its `__ish_done`
/// with the error `spawn_failed`, so whoever waits for it at exit does not wait for good.
/// Only the calls already running are waited for: none starts once the flag is set, so calls that
/// keep coming cannot hold this up. A `notify` that waits for the thread that calls this never ends.
///
/// The host calls it while its runtime still works: Python from `atexit`, .NET from `ProcessExit`,
/// the JVM from a shutdown hook. An exit handler of this library would be too late: all three end
/// their runtime before the C library's `exit` runs, and a `notify` stuck in an ended runtime would
/// then hold the exit up for good. Go and Rust have no runtime that ends before the process does (their
/// code stays callable until the system ends every thread at once), so a late notice is harmless
/// there and neither calls this.
pub(crate) fn quiesce_hosts() {
    HOSTS_QUIESCED.store(true, Ordering::SeqCst);
    super::notifier::stop();
    drop(NOTIFYING.write());
    let open = std::mem::take(&mut *OPEN_CALLS.lock());
    let Ok(refused) = CString::new(refused_call()) else {
        return;
    };
    for (notify, user_data) in open.into_values() {
        notify_done(notify, user_data, &refused);
    }
    super::host_threads::wait_for_ending();
}

impl CompletionHost {
    /// Close the host when its native call returns: every request still waiting gets its
    /// `__ish_cancel` notice first (the host's `notify` is still valid), then waiting threads stop.
    pub(crate) fn close(&self) {
        // Waits for every request that is calling `notify` now; none calls it after this.
        let open: Vec<(u64, Sent)> = {
            let mut closing = self.inflight.closing.write();
            *closing = true;
            self.inflight.ids.lock().drain().collect()
        };
        // All end before the first notice: a host that answers another request from inside `notify`
        // is told that one is over too.
        let notify: Vec<u64> = open
            .into_iter()
            .filter_map(|(id, sent)| {
                super::test_pause::at("completion.close.taken", &id.to_string());
                (abandon(id, &sent.slot) && !sent.told).then_some(id)
            })
            .collect();
        for id in notify {
            let notice = json!({"id": id, "reason": "cancelled"}).to_string();
            let _ = self.send(0, CANCEL_NOTICE, &notice);
        }
        self.closed.cancel();
    }

    /// The host is told that the request `id` was refused while a function of its may still run.
    fn notice_refused(&self, id: u64) {
        let closing = self.inflight.closing.read_recursive();
        let owed = !*closing
            && self
                .inflight
                .ids
                .lock()
                .remove(&id)
                .is_some_and(|sent| !sent.told);
        if owed {
            let notice = json!({"id": id, "reason": "cancelled"}).to_string();
            let _ = self.send(0, CANCEL_NOTICE, &notice);
        }
    }

    pub(super) fn send(&self, id: u64, name: &str, args_json: &str) -> Result<(), String> {
        if super::pump::routed(self.notify, self.user_data, id, name, args_json) {
            return Ok(());
        }
        let c_name = CString::new(name).map_err(|error| error.to_string())?;
        let c_args = CString::new(args_json).map_err(|error| error.to_string())?;
        notify_host(|| {
            catch_unwind(AssertUnwindSafe(|| unsafe {
                (self.notify)(
                    id,
                    c_name.as_ptr(),
                    c_args.as_ptr(),
                    self.user_data as *mut c_void,
                )
            }))
            .map_err(|_| format!("completion callback for '{name}' panicked"))
        })
        .unwrap_or_else(|| Err(CANCELLED.into()))
    }

    /// Ask the host for `name(args)` and wait for its completion. Returns the raw result text.
    /// A request made with [`AWAITED_THROUGH_CANCEL`] set (a mutating or staged host tool, a host
    /// persistence hook) is not abandoned when the run's token fires: the host gets the request's
    /// `__ish_cancel` notice once (so the handler's cancellation fires and it can stop) and Rust keeps
    /// waiting for its completion, for at most [`crate::engine::batch::CANCELLED_CALL_GRACE`] (a shorter
    /// handler timeout still wins; closing the host ends the wait at once). A request made after the
    /// token fired (the `end_trace` that records a cancelled run) gets no notice. The grace is one
    /// deadline for the whole cancelled run, counted from the first request that saw the token fired:
    /// however many requests the run makes after the cancel, it waits at most the grace for them in
    /// all, and a request made once the deadline passed is not sent. A request the wait gave up on (or
    /// did not send) fails with "did not return after cancellation"; a late completion is answered
    /// `COMPLETION_ALREADY_COMPLETED` and ignored.
    ///
    /// All of that is for a function that runs. A tool's function that has not started when the token fires (its
    /// request waits for the running handler, or the host has not taken it yet) never starts: the request fails with
    /// [`CANCELLED_BEFORE_START`]. The requests Rust itself defines (`__ish_*`: a stage, a persistence hook) are made
    /// all the same, because they end what the cancelled run began.
    pub(crate) fn request_text(&self, name: &str, args: &Value) -> Result<String, String> {
        self.request_text_until(name, args, None, false)
    }

    /// [`Self::request_text`] for one request of a longer-lived host that `cancel` also cancels.
    /// When `cancel` fires the host gets the request's `__ish_cancel` notice; with `awaited` (a fleet
    /// job) Rust then keeps waiting for the host's completion, for at most
    /// [`crate::engine::batch::CANCELLED_CALL_GRACE`] from that notice, otherwise (an HTTP request)
    /// it abandons the request. Whoever joins the requesting thread therefore knows the handler has
    /// returned only when the request did not fail with "did not return after cancellation": after
    /// the grace the handler may still be running (and a fleet's close notice may reach the host
    /// before it returns). Closing the host or the handler timeout always abandons the request.
    pub(crate) fn request_text_until(
        &self,
        name: &str,
        args: &Value,
        cancel: Option<&CancellationToken>,
        awaited: bool,
    ) -> Result<String, String> {
        NEVER_STARTED.set(false);
        let never_started = || {
            NEVER_STARTED.set(true);
            Err(CANCELLED_BEFORE_START.into())
        };
        let through_cancel = AWAITED_THROUGH_CANCEL.with(std::cell::Cell::get);
        let follows_token = !through_cancel;
        let request_cancelled =
            || follows_token && cancel.is_some_and(CancellationToken::is_cancelled);
        // A request Rust keeps waiting for after a cancel: the host is still told, once.
        let run_token_fired = || self.token.as_ref().is_some_and(|t| t.is_cancelled());
        let cancelled_at_start = through_cancel
            && (run_token_fired() || cancel.is_some_and(CancellationToken::is_cancelled));
        let keeps_from_starting: Vec<CancellationToken> =
            if through_cancel && !name.starts_with(super::RESERVED_TOOL_PREFIX) {
                self.token.iter().chain(cancel).cloned().collect()
            } else {
                Vec::new()
            };
        let must_not_start = || {
            keeps_from_starting
                .iter()
                .any(CancellationToken::is_cancelled)
        };
        let awaited_cancel = || {
            (awaited && request_cancelled())
                || (through_cancel
                    && !cancelled_at_start
                    && (run_token_fired() || cancel.is_some_and(CancellationToken::is_cancelled)))
        };
        let cancelled = || {
            self.closed.is_cancelled()
                || (follows_token && self.token.as_ref().is_some_and(|t| t.is_cancelled()))
                || (!awaited && request_cancelled())
        };
        if cancelled() || request_cancelled() {
            return Err(CANCELLED.into());
        }
        // No host reads a number no 64-bit float can hold, a model's tool argument included.
        if super::has_out_of_range_number(args) {
            return Err(super::out_of_range_request());
        }
        if cancelled_at_start && run_token_fired() && self.inflight.cancelled_run_deadline_passed()
        {
            // The cancelled run's grace is spent: the host is not asked again.
            return Err(crate::engine::batch::did_not_return_after_cancellation(
                &format!("host callback '{name}'"),
            ));
        }
        // A bounded call (a blocking call) serves one handler at a time: the next request waits for the running one.
        let gate = gates()
            .lock()
            .get(&(self.notify as usize, self.user_data))
            .map(|(gate, _)| gate.clone());
        let handler_slot = match gate {
            Some(gate) => {
                match gate.acquire(&|| cancelled() || request_cancelled() || must_not_start()) {
                    Some(slot) => Some(slot),
                    None if must_not_start() => return never_started(),
                    None => return Err(CANCELLED.into()),
                }
            }
            None => None,
        };
        if must_not_start() {
            return never_started();
        }
        let registry = registry();
        let id = registry.next.fetch_add(1, Ordering::SeqCst);
        let slot = Arc::new(Slot {
            chunks: CHUNK_SINK.with(|sink| sink.borrow().clone()),
            blocking: handler_slot.is_some(),
            failure_answered: self.answers_failures,
            asked: Some(super::loops::Asked {
                host: (self.notify as usize, self.user_data),
                awaited: through_cancel || awaited,
                token: self.token.clone(),
                holds: super::loops::held(),
            }),
            keeps_from_starting,
            ..Slot::default()
        });
        let _asked = super::loops::Ended(id);
        registry.pending.lock().insert(id, slot.clone());
        let sent = {
            // Recursive: a host may issue another request from inside `notify` while `close` waits.
            let closing = self.inflight.closing.read_recursive();
            if !*closing {
                self.inflight.ids.lock().insert(
                    id,
                    Sent {
                        slot: slot.clone(),
                        told: false,
                    },
                );
                Some(self.send(id, name, &args.to_string()))
            } else {
                None
            }
        };
        match sent {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                registry.pending.lock().remove(&id);
                self.inflight.ids.lock().remove(&id);
                return Err(error);
            }
            None => {
                registry.pending.lock().remove(&id);
                return Err(CANCELLED.into());
            }
        }
        let deadline = self.timeout.map(|timeout| Instant::now() + timeout);
        // A request awaited through a cancel is waited for at most the grace period after the cancel
        // (from its start when it was made after the cancel); a shorter handler timeout still wins.
        // The grace of the run's own token is one deadline for every request of the cancelled run
        // (a run that makes several requests after the cancel waits at most the grace in all); the
        // grace of a request's own `cancel` (a fleet job) is the request's.
        let grace = crate::engine::batch::CANCELLED_CALL_GRACE;
        let start_grace = || {
            if run_token_fired() {
                self.inflight.cancelled_run_deadline()
            } else {
                Instant::now() + grace
            }
        };
        let mut grace_deadline = cancelled_at_start.then(start_grace);
        let mut cancel_sent = false;
        loop {
            {
                let mut result = slot.result.lock();
                if result.is_none() {
                    let next = match (deadline, grace_deadline) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    let step = next
                        .map(|d| d.saturating_duration_since(Instant::now()).min(POLL))
                        .unwrap_or(POLL);
                    slot.ready.wait_for(&mut result, step);
                }
                if let Some(outcome) = result.take() {
                    drop(result);
                    super::test_pause::at("completion.result_taken", name);
                    registry.pending.lock().remove(&id);
                    if slot.refused.load(Ordering::SeqCst) {
                        self.notice_refused(id);
                        super::test_pause::at("completion.refused_told", name);
                    }
                    self.inflight.ids.lock().remove(&id);
                    if outcome.is_err() && slot.host_failed.load(Ordering::SeqCst) {
                        // The callback this thread reports next is request `id`.
                        super::host_failure::mark_pending(id);
                    }
                    // Last: the notice above may have made a request of its own on this thread.
                    NEVER_STARTED.set(slot.never_started.load(Ordering::SeqCst));
                    return outcome;
                }
            }
            if !cancel_sent && awaited_cancel() && !cancelled() {
                // The host cancels its handler and still completes the request; keep waiting.
                // The request is marked told, so `close` and the abandon below send no second notice.
                cancel_sent = true;
                grace_deadline.get_or_insert_with(start_grace);
                let closing = self.inflight.closing.read_recursive();
                let owed = !*closing
                    && !self.closed.is_cancelled()
                    && self
                        .inflight
                        .ids
                        .lock()
                        .get_mut(&id)
                        .is_some_and(|sent| !std::mem::replace(&mut sent.told, true));
                if owed {
                    let notice = json!({"id": id, "reason": "cancelled"}).to_string();
                    let _ = self.send(0, CANCEL_NOTICE, &notice);
                }
            }
            let reason = if cancelled() {
                Some("cancelled")
            } else if deadline.is_some_and(|d| Instant::now() >= d) {
                Some("timeout")
            } else if grace_deadline.is_some_and(|d| Instant::now() >= d) {
                Some("grace")
            } else {
                None
            };
            if let Some(reason) = reason {
                super::test_pause::at("completion.giving_up", name);
                // After removal nobody can complete the id; a completion that raced in first wins.
                registry.pending.lock().remove(&id);
                // Once the owning call has returned the host may have released `notify` (koffi
                // invalidates it when its environment is torn down): a closed host is never called.
                // `close` sends the notice of an id it removed; an id removed here while the host
                // is open gets its notice before `close` can return.
                let closing = self.inflight.closing.read_recursive();
                let notify_host = self
                    .inflight
                    .ids
                    .lock()
                    .remove(&id)
                    .is_some_and(|sent| !sent.told)
                    && !*closing
                    && !self.closed.is_cancelled();
                let outcome = {
                    let mut result = slot.result.lock();
                    // A request given up takes no more partial output.
                    slot.completed.store(true, Ordering::SeqCst);
                    result.take()
                };
                let refused = slot.refused.load(Ordering::SeqCst);
                if (outcome.is_none() || refused) && notify_host {
                    let reason = if reason == "grace" {
                        "cancelled"
                    } else {
                        reason
                    };
                    let notice = json!({"id": id, "reason": reason}).to_string();
                    let _ = self.send(0, CANCEL_NOTICE, &notice);
                }
                drop(closing);
                if let Some(outcome) = outcome {
                    // A completion that raced the timeout or the cancel: its host failure is
                    // named as in the normal branch.
                    if outcome.is_err() && slot.host_failed.load(Ordering::SeqCst) {
                        super::host_failure::mark_pending(id);
                    }
                    return outcome;
                }
                return Err(if reason == "cancelled" {
                    CANCELLED.to_string()
                } else if reason == "grace" {
                    crate::engine::batch::did_not_return_after_cancellation(&format!(
                        "host callback '{name}'"
                    ))
                } else {
                    format!(
                        "{HANDLER_TIMEOUT_PREFIX} host callback '{name}' did not complete within {} ms",
                        self.timeout.map_or(0, |t| t.as_millis())
                    )
                });
            }
        }
    }
}

impl HostCall for CompletionHost {
    fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
        let text = self
            .request_text(name, args)
            .map_err(|error| super::host_failure::record("handler", Some(name), error))?;
        super::parse_host_json(&text).map_err(|error| {
            let reason = super::json_reason(&error);
            format!("host handler '{name}' returned invalid JSON: {reason}")
        })
    }

    fn cancelled(&self) -> bool {
        self.closed.is_cancelled() || self.token.as_ref().is_some_and(|t| t.is_cancelled())
    }
}

/// Reserved name (id 0) sent once when a fleet of `ish_ffi_async_jobs_open_fleet_completion` is
/// closed and its job threads are joined, so the host can release its handlers and `notify`.
pub(crate) const FLEET_CLOSED_NOTICE: &str = "__ish_fleet_closed";

/// Reserved name (id 0) sent once when a host callback of `ish_ffi_host_callback_open_completion`
/// is released (its owner closed or the callback replaced, and its last call returned).
pub(crate) const HOST_CALLBACK_CLOSED_NOTICE: &str = "__ish_host_callback_closed";

/// Reserved name (id 0) sent once when the functions of `ish_ffi_agent_host_open_completion` are
/// released (their handle closed and the last session or server using them gone).
pub(crate) const AGENT_HOST_CLOSED_NOTICE: &str = "__ish_agent_host_closed";

/// The subagent handlers of a completion-mode async delegation fleet. A job is one request whose
/// wait the job's cancellation token abandons (the host receives the `__ish_cancel` notice with
/// its id); the fleet's own `__ish_cancel` call therefore needs no host round trip.
pub(crate) struct FleetCompletionHost(pub(crate) CompletionHost);

impl FleetCompletionHost {
    fn parse(name: &str, text: String) -> Result<Value, String> {
        super::parse_host_json(&text).map_err(|error| {
            let reason = super::json_reason(&error);
            format!("host handler '{name}' returned invalid JSON: {reason}")
        })
    }
}

impl HostCall for FleetCompletionHost {
    fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
        if name == CANCEL_NOTICE {
            return Ok(Value::Null);
        }
        let text = self
            .0
            .request_text(name, args)
            .map_err(|error| super::host_failure::record("handler", Some(name), error))?;
        Self::parse(name, text)
    }

    fn call_cancelable(
        &self,
        name: &str,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        let text = self
            .0
            .request_text_until(name, args, Some(cancel), false)
            .map_err(|error| super::host_failure::record("handler", Some(name), error))?;
        Self::parse(name, text)
    }

    fn call_cancelable_awaited(
        &self,
        name: &str,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        let text = self
            .0
            .request_text_until(name, args, Some(cancel), true)
            .map_err(|error| super::host_failure::record("handler", Some(name), error))?;
        Self::parse(name, text)
    }
}

/// Reserved name (id 0) sent once when the last sandbox made with an application's functions is gone.
pub(crate) const SANDBOX_CLOSED_NOTICE: &str = "__ish_sandbox_closed";

/// Send the reserved notice `name` (id 0, `{}`) through `notify`; a panicking host is ignored.
pub(super) fn send_notice(notify: IshCompletionCallback, user_data: usize, name: &str) {
    let host = CompletionHost {
        notify,
        user_data,
        token: None,
        timeout: None,
        closed: CancellationToken::new(),
        inflight: Inflight::default(),
        answers_failures: false,
    };
    // First: once the notice is out the host may use `user_data` for another session.
    super::uses::served((notify as usize, user_data));
    let _ = host.send(0, name, "{}");
}

/// The status with which [`tool_trampoline`] reports a call that was kept from starting ([`NEVER_STARTED`]). It means that
/// only when that trampoline answers it: from a callback of the host it is a failure like every other nonzero status.
pub(super) const TOOL_NEVER_STARTED: i32 = 2;

/// Tool-shaped trampoline that lets agent entry points drive a [`CompletionHost`]: `user_data`
/// is a `*const CompletionHost` that outlives the run.
pub(super) unsafe extern "C" fn tool_trampoline(
    name: *const c_char,
    args: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    if name.is_null() || args.is_null() || result.is_null() || user_data.is_null() {
        return 1;
    }
    let host = &*(user_data as *const CompletionHost);
    let name = std::ffi::CStr::from_ptr(name)
        .to_string_lossy()
        .into_owned();
    let args = std::ffi::CStr::from_ptr(args)
        .to_string_lossy()
        .into_owned();
    let args = serde_json::from_str(&args).unwrap_or(Value::String(args));
    let (status, text) = match host.request_text(&name, &args) {
        Ok(text) => (0, text),
        Err(text) if NEVER_STARTED.get() => (TOOL_NEVER_STARTED, failure_report(text)),
        Err(text) => (1, failure_report(text)),
    };
    let text = CString::new(text).unwrap_or_else(|_| CString::new("invalid result").unwrap());
    *result = text.into_raw();
    status
}

/// Whether `callback` (a callback's address) is one of the trampolines through which completion mode
/// serves the classic callback slots. Their `user_data` is Rust's own and outlives the run, so a run
/// need not wait for their threads before it returns.
pub(super) fn is_rust_trampoline(callback: usize) -> bool {
    [
        tool_trampoline as *const () as usize,
        lifecycle_trampoline as *const () as usize,
        model_trampoline as *const () as usize,
        draft_model_trampoline as *const () as usize,
    ]
    .contains(&callback)
}

pub(super) unsafe extern "C" fn tool_trampoline_release(result: *const c_char, _: *mut c_void) {
    if !result.is_null() {
        drop(CString::from_raw(result as *mut c_char));
    }
}

/// Names of the extra handler kinds the completion-mode agent entry points can route to the host
/// (`ish_ffi_agent_*_completion_v2`). Each is requested exactly like a tool: `notify(id, name,
/// request_json)` and a completion carrying the JSON result.
pub(crate) const POLICY_DECISION_HANDLER: &str = "__ish_policy_decision";
pub(crate) const LIFECYCLE_HANDLER: &str = "__ish_lifecycle";
pub(crate) const MODEL_HANDLER: &str = "__ish_model";
/// Draft model of speculative decoding (`speculative_draft_model: {"host": true}`); the request and
/// result are those of [`MODEL_HANDLER`].
pub(crate) const DRAFT_MODEL_HANDLER: &str = "__ish_draft_model";

/// Bit set in the `handlers` mask of the v2 entry points: route policy decisions to the host.
pub const HANDLER_POLICY_DECISION: u32 = 1;
/// Route lifecycle events to the host.
pub const HANDLER_LIFECYCLE: u32 = 2;
/// Route model calls to the host.
pub const HANDLER_MODEL: u32 = 4;
/// Route the stages of `"staged": true` host tools to the host (`__ish_tool_stage`).
pub const HANDLER_TOOL_STAGES: u32 = 8;
/// Route the speculative-decoding draft model (`speculative_draft_model: {"host": true}`) to the
/// host (`__ish_draft_model`).
pub const HANDLER_DRAFT_MODEL: u32 = 16;
/// Route the run's stream events to the host (`__ish_event`), one request per event: the run waits
/// for each completion; a failed one ends the run with `stream_handler_failed`, whose error names
/// that request (`details.callback_id`).
pub const HANDLER_EVENT: u32 = 32;
/// Route model calls to the host, from an `async_model_handler` (the same route as [`HANDLER_MODEL`]). A run takes one model
/// handler: both bits together are `invalid_argument`.
pub const HANDLER_ASYNC_MODEL: u32 = 64;
/// The callback kinds a host's `handlers` mask announces, with [`HANDLER_ASYNC_MODEL`] folded into
/// [`HANDLER_MODEL`]. Refuses an unknown bit and both kinds of model handler together.
pub(super) fn handler_kinds(handlers: u32) -> Result<u32, String> {
    let known = HANDLER_POLICY_DECISION
        | HANDLER_LIFECYCLE
        | HANDLER_MODEL
        | HANDLER_TOOL_STAGES
        | HANDLER_DRAFT_MODEL
        | HANDLER_EVENT
        | HANDLER_ASYNC_MODEL;
    if handlers & !known != 0 {
        return Err(super::invalid_argument(format!(
            "unknown completion handler bits in {handlers:#x}"
        )));
    }
    if handlers & HANDLER_MODEL != 0 && handlers & HANDLER_ASYNC_MODEL != 0 {
        return Err(super::invalid_argument(
            "model_handler and async_model_handler were both given: an agent takes one model handler",
        ));
    }
    Ok(if handlers & HANDLER_ASYNC_MODEL != 0 {
        handlers & !HANDLER_ASYNC_MODEL | HANDLER_MODEL
    } else {
        handlers
    })
}

/// Reserved name of a stream event requested from the host ([`HANDLER_EVENT`]); its arguments are
/// the event, its completion text is ignored.
pub(crate) const EVENT_HANDLER: &str = "__ish_event";

/// One completion-mode agent run: the host plus the event callback the host registered. Policy,
/// lifecycle and model trampolines receive a pointer to this as their `user_data`.
pub(super) struct CompletionRun {
    pub(super) host: CompletionHost,
    pub(super) on_event: Option<super::IshStreamEventCallback>,
    pub(super) event_user_data: usize,
    /// Set with [`HANDLER_EVENT`]: events are requested through `host`; a failed request records
    /// its failure here and cancels the run.
    pub(super) events: Option<super::RunCancellation>,
}

impl CompletionRun {
    /// Ask the host's event function ([`HANDLER_EVENT`]) to handle `event` and wait for it. A failure
    /// is recorded and cancels the run; a cancelled run delivers nothing.
    pub(super) fn deliver_event(&self, event: &Value) {
        let Some(cancellation) = &self.events else {
            return;
        };
        if cancellation.token.is_cancelled() {
            return;
        }
        if let Err(error) = self.host.request_text(EVENT_HANDLER, event) {
            if error != CANCELLED {
                let message = super::host_failure::record("handler", Some(EVENT_HANDLER), error);
                cancellation.failure.lock().get_or_insert(message);
                cancellation.token.cancel();
            }
        }
    }
}

pub(super) unsafe extern "C" fn run_event_trampoline(event: *const c_char, user_data: *mut c_void) {
    if event.is_null() || user_data.is_null() {
        return;
    }
    let run = &*(user_data as *const CompletionRun);
    if run.events.is_some() {
        let text = std::ffi::CStr::from_ptr(event).to_string_lossy();
        run.deliver_event(&serde_json::from_str(&text).unwrap_or(Value::Null));
    } else if let Some(callback) = run.on_event {
        callback(event, run.event_user_data as *mut c_void);
    }
}

unsafe fn forward(
    name: &str,
    request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> (i32, Option<String>) {
    if request.is_null() || result.is_null() || user_data.is_null() {
        return (1, None);
    }
    let run = &*(user_data as *const CompletionRun);
    let request = std::ffi::CStr::from_ptr(request)
        .to_string_lossy()
        .into_owned();
    let args = serde_json::from_str(&request).unwrap_or(Value::String(request));
    match run.host.request_text(name, &args) {
        Ok(text) => (0, Some(text)),
        Err(text) => (1, Some(failure_report(text))),
    }
}

/// The failure text of a request that did not complete: a request cancelled (abandoned because the
/// run's token fired, or cancelled by the host with `ish_ffi_callback_cancel`) is reported as a
/// cancellation (code `stream_cancelled`), never as an ordinary callback failure; other texts (the
/// host's own report, a missed deadline) are unchanged.
pub(crate) fn failure_report(text: String) -> String {
    if text == CANCELLED || text == CANCELLED_BEFORE_START {
        json!({"type": "Cancelled", "message": text, "code": "stream_cancelled"}).to_string()
    } else {
        text
    }
}

unsafe fn write_result(result: *mut *const c_char, text: String) {
    let text = CString::new(text).unwrap_or_else(|_| CString::new("invalid result").unwrap());
    *result = text.into_raw();
}

pub(super) unsafe extern "C" fn policy_decision_trampoline(
    request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    match forward(POLICY_DECISION_HANDLER, request, result, user_data) {
        (0, Some(text)) => {
            write_result(result, text);
            0
        }
        (_, Some(text)) => {
            // The host's failure report: the policy fails closed with its message.
            write_result(result, text);
            1
        }
        _ => 1,
    }
}

/// A completion of `null` (or an empty text) means "no change", the classic status `1`; a host
/// failure fails the run.
pub(super) unsafe extern "C" fn lifecycle_trampoline(
    request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    match forward(LIFECYCLE_HANDLER, request, result, user_data) {
        (0, Some(text)) if text.trim().is_empty() || text.trim() == "null" => 1,
        (0, Some(text)) => {
            write_result(result, text);
            0
        }
        (_, Some(text)) => {
            write_result(result, text);
            2
        }
        _ => 2,
    }
}

pub(super) unsafe extern "C" fn model_trampoline(
    request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    model_forward(MODEL_HANDLER, request, result, user_data)
}

pub(super) unsafe extern "C" fn draft_model_trampoline(
    request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    model_forward(DRAFT_MODEL_HANDLER, request, result, user_data)
}

unsafe fn model_forward(
    name: &str,
    request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    match forward(name, request, result, user_data) {
        (0, Some(text)) => {
            write_result(result, text);
            0
        }
        (_, Some(text)) => {
            write_result(result, text);
            1
        }
        _ => 1,
    }
}

/// Reserved name of storage-connector requests of `ish_ffi_persistence_open_connector_completion`.
pub(crate) const STORAGE_HANDLER: &str = super::host_storage::STORAGE;
/// Reserved name of the request sent once when such a connector is closed and dropped: the host
/// closes its store and completes it, or fails it with what went wrong.
pub(crate) const STORAGE_CLOSE_HANDLER: &str = super::host_storage::CLOSE;
/// Reserved name (id 0) sent once after that request was answered, so the host can release its
/// handlers and `notify`.
pub(crate) const STORAGE_CLOSED_NOTICE: &str = super::host_storage::CLOSED;

pub(super) unsafe extern "C" fn storage_trampoline(
    request: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    if request.is_null() || result.is_null() || user_data.is_null() {
        return 1;
    }
    let host = &*(user_data as *const CompletionHost);
    let request = std::ffi::CStr::from_ptr(request)
        .to_string_lossy()
        .into_owned();
    let args = serde_json::from_str(&request).unwrap_or(Value::String(request));
    let (status, text) = match host.request_text(STORAGE_HANDLER, &args) {
        Ok(text) => (0, text),
        Err(text) => (1, storage_failure_json(failure_report(text))),
    };
    write_result(result, text);
    status
}

/// A failed storage request carries its error as `{"error": text}`, the classic storage-callback
/// failure response, so the connector reports the host's message (text that already has that
/// shape is kept).
fn storage_failure_json(text: String) -> String {
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.get("error").is_some_and(Value::is_string) => text,
        _ => json!({ "error": text }).to_string(),
    }
}

/// Drops the leaked [`CompletionHost`] of a storage connector once its last reference is gone. The
/// host answers the close when it can, so only a `handle.close` waits for it: for any other drop the
/// request is made on a thread of its own, since the dropping thread may be the one that answers.
pub(super) unsafe extern "C" fn storage_close(user_data: *mut c_void) {
    drop_connector_host(user_data, true);
}

/// [`storage_close`] for a connector opened with `close_function: false`: its host has nothing to do at the close, so
/// no request is sent, the close is done at once and only the closed notice follows.
pub(super) unsafe extern "C" fn storage_close_unasked(user_data: *mut c_void) {
    drop_connector_host(user_data, false);
}

unsafe fn drop_connector_host(user_data: *mut c_void, asks: bool) {
    if user_data.is_null() {
        return;
    }
    let mut host = Box::from_raw(user_data as *mut CompletionHost);
    if super::host_storage::nobody_waits() {
        host.answers_failures = true;
        super::handles::close_off_thread(move || close_storage(&host, asks));
    } else {
        close_storage(&host, asks);
    }
}

fn close_storage(host: &CompletionHost, asks: bool) {
    let answer = asks.then(|| host.request_text(STORAGE_CLOSE_HANDLER, &json!({})));
    // A quiesced host is not asked: its request is cancelled on purpose, and the store is closed.
    let not_asked =
        |text: &str| hosts_quiesced() && (text == CANCELLED || text == CANCELLED_BEFORE_START);
    if let Some(Err(text)) = answer.filter(|answer| !matches!(answer, Err(text) if not_asked(text)))
    {
        let error = super::host_failure::record("storage_close", None, failure_report(text));
        // A host that is shutting down was told to expect no request: the store is closed.
        if hosts_quiesced() || host.answers_failures {
            super::host_storage::warn_close_failure(&error);
        } else {
            super::host_storage::keep_close_failure(error);
        }
    }
    // First: once the notice is out the host may use `user_data` for another session.
    super::uses::served((host.notify as usize, host.user_data));
    let _ = host.send(0, STORAGE_CLOSED_NOTICE, "{}");
}

pub(super) unsafe extern "C" fn json_result_release(result: *const c_char, _: *mut c_void) {
    if !result.is_null() {
        drop(CString::from_raw(result as *mut c_char));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    /// Notices the test notify received, in arrival order: (id, name, args).
    static NOTICES: Mutex<Vec<(u64, String, String)>> = Mutex::new(Vec::new());
    static SERIAL: Mutex<()> = Mutex::new(());

    unsafe extern "C" fn record(id: u64, name: *const c_char, args: *const c_char, _: *mut c_void) {
        let name = std::ffi::CStr::from_ptr(name)
            .to_string_lossy()
            .into_owned();
        let args = std::ffi::CStr::from_ptr(args)
            .to_string_lossy()
            .into_owned();
        NOTICES.lock().push((id, name, args));
    }

    fn host(timeout: Option<Duration>, token: Option<CancellationToken>) -> CompletionHost {
        CompletionHost {
            notify: record,
            user_data: 0,
            token,
            timeout,
            closed: CancellationToken::new(),
            inflight: Inflight::default(),
            answers_failures: false,
        }
    }

    #[test]
    fn chunks_reach_the_waiting_streaming_request_until_it_completes() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(None, None));
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink: ChunkSink = {
            let received = received.clone();
            Arc::new(move |text: String| received.lock().push(text))
        };
        let waiter = {
            let host = host.clone();
            std::thread::spawn(move || {
                with_chunk_sink(sink, || host.request_text("chunk_stream", &json!({})))
            })
        };
        let id = id_of("chunk_stream");
        assert_eq!(chunk(id, "Hel".into()), COMPLETION_OK);
        assert_eq!(chunk(id, "lo".into()), COMPLETION_OK);
        assert_eq!(finish(id, Ok("\"done\"".into())), COMPLETION_OK);
        assert_eq!(waiter.join().unwrap().unwrap(), "\"done\"");
        assert_eq!(*received.lock(), vec!["Hel".to_string(), "lo".to_string()]);
        assert_eq!(chunk(id, "late".into()), COMPLETION_ALREADY_COMPLETED);
        assert_eq!(chunk(u64::MAX, "x".into()), COMPLETION_UNKNOWN_ID);

        // A request issued without a sink ignores chunks.
        let plain = {
            let host = host.clone();
            std::thread::spawn(move || host.request_text("chunk_plain", &json!({})))
        };
        let id = id_of("chunk_plain");
        assert_eq!(chunk(id, "ignored".into()), COMPLETION_OK);
        assert_eq!(finish(id, Ok("null".into())), COMPLETION_OK);
        assert_eq!(plain.join().unwrap().unwrap(), "null");
    }

    /// A notification Rust cannot route (`HostNotify`) fails its request; one for a request that is
    /// over, or for nobody's, changes nothing.
    #[test]
    fn an_unroutable_request_ends_its_waiting_call_once_with_that_error() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(None, None));
        let ask = |name: &'static str| {
            let host = host.clone();
            std::thread::spawn(move || host.request_text(name, &json!({})))
        };
        let unroutable =
            |id: u64| crate::ffi::host_notify::command(json!({"id": id, "closed": []}));

        let waiter = ask("unroutable");
        let id = id_of("unroutable");
        let refused = unroutable(id).unwrap_err();
        let error = waiter.join().unwrap().unwrap_err();
        assert!(error.contains(&refused), "{error}");
        assert!(unroutable(id).is_err());
        assert_eq!(fail(id, "again".into()), COMPLETION_ALREADY_COMPLETED);

        let waiter = ask("answered");
        let id = id_of("answered");
        assert_eq!(finish(id, Ok("\"done\"".into())), COMPLETION_OK);
        assert!(unroutable(id).is_err());
        assert_eq!(waiter.join().unwrap().unwrap(), "\"done\"");

        assert!(unroutable(u64::MAX).is_err());
        assert_eq!(fail(u64::MAX, "nobody".into()), COMPLETION_UNKNOWN_ID);
    }

    /// The id of the request notice for `name` that already arrived.
    fn arrived_id(name: &str) -> u64 {
        NOTICES
            .lock()
            .iter()
            .find(|notice| notice.1 == name)
            .map(|notice| notice.0)
            .expect("the request's notice")
    }

    /// The handlers running under the gate of `key`, when it has one.
    fn gate_running(key: GateKey) -> Option<usize> {
        let gate = gates().lock().get(&key).map(|(gate, _)| gate.clone());
        gate.map(|gate| *gate.running.lock())
    }

    #[test]
    fn a_chunk_after_the_waiter_took_the_result_is_refused() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(None, None));
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink: ChunkSink = {
            let received = received.clone();
            Arc::new(move |text: String| received.lock().push(text))
        };
        // The waiter took the result and has not yet removed the request: a chunk arrives.
        let late = Arc::new(Mutex::new(None));
        let status = late.clone();
        crate::ffi::test_pause::set("completion.result_taken", "chunk_late", move || {
            *status.lock() = Some(chunk(arrived_id("chunk_late"), "late".into()));
        });
        let waiter = {
            let host = host.clone();
            std::thread::spawn(move || {
                with_chunk_sink(sink, || host.request_text("chunk_late", &json!({})))
            })
        };
        let id = id_of("chunk_late");
        assert_eq!(finish(id, Ok("\"done\"".into())), COMPLETION_OK);
        let result = waiter.join().unwrap();
        crate::ffi::test_pause::clear("chunk_late");
        assert_eq!(result.unwrap(), "\"done\"");
        assert_eq!(*late.lock(), Some(COMPLETION_ALREADY_COMPLETED));
        assert!(received.lock().is_empty(), "{:?}", received.lock());
    }

    /// The call returns (its `__ish_done` follows) while the thread waiting on an abandoned request
    /// has not noticed yet: `close` has ended the request before it returns.
    #[test]
    fn a_request_is_over_once_the_host_closed_under_it() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(None, None));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        // The waiting thread is held before it gives the request up itself.
        crate::ffi::test_pause::set("completion.giving_up", "closed_under", move || {
            let _ = release_rx.lock().recv_timeout(Duration::from_secs(20));
        });
        let waiter = {
            let host = host.clone();
            std::thread::spawn(move || host.request_text("closed_under", &json!({})))
        };
        let id = id_of("closed_under");
        host.close();
        let answered = finish(id, Ok("1".into()));
        let chunked = chunk(id, "late".into());
        let _ = release_tx.send(());
        assert_eq!(waiter.join().unwrap().unwrap_err(), CANCELLED);
        crate::ffi::test_pause::clear("closed_under");
        assert_eq!(answered, COMPLETION_ALREADY_COMPLETED);
        assert_eq!(chunked, COMPLETION_ALREADY_COMPLETED);
    }

    /// While a chunk of one request is being delivered (a sink that waits, as a full stream makes it),
    /// that request's completion waits for the chunk and every other request goes on.
    #[test]
    fn a_chunk_being_delivered_holds_up_no_other_request() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(None, None));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let sink: ChunkSink = Arc::new(move |_text: String| {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().recv_timeout(Duration::from_secs(20));
        });
        let slow = {
            let host = host.clone();
            std::thread::spawn(move || {
                with_chunk_sink(sink, || host.request_text("chunk_slow", &json!({})))
            })
        };
        let other = {
            let host = host.clone();
            std::thread::spawn(move || host.request_text("chunk_other", &json!({})))
        };
        let (slow_id, other_id) = (id_of("chunk_slow"), id_of("chunk_other"));
        let delivering = std::thread::spawn(move || chunk(slow_id, "partial".into()));
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the chunk never reached the sink");
        // The slow request's completion arrives while its chunk is still being delivered.
        let (at_slot_tx, at_slot_rx) = mpsc::channel();
        let at_slot_tx = Mutex::new(at_slot_tx);
        crate::ffi::test_pause::set("completion.finish.slot", &slow_id.to_string(), move || {
            let _ = at_slot_tx.lock().send(());
        });
        let completing = std::thread::spawn(move || finish(slow_id, Ok("1".into())));
        at_slot_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the completion waits behind the chunk's delivery for every request");
        // Another request completes meanwhile.
        let (done_tx, done_rx) = mpsc::channel();
        let completing_other = std::thread::spawn(move || {
            let _ = done_tx.send(finish(other_id, Ok("2".into())));
        });
        let status = done_rx.recv_timeout(Duration::from_secs(10));
        release_tx.send(()).unwrap();
        crate::ffi::test_pause::clear(&slow_id.to_string());
        assert_eq!(
            status.expect("another request's completion waited for the chunk"),
            COMPLETION_OK
        );
        completing_other.join().unwrap();
        assert_eq!(other.join().unwrap().unwrap(), "2");
        assert_eq!(delivering.join().unwrap(), COMPLETION_OK);
        assert_eq!(completing.join().unwrap(), COMPLETION_OK);
        assert_eq!(slow.join().unwrap().unwrap(), "1");
    }

    #[test]
    fn a_host_failure_that_races_the_timeout_is_still_named() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(Some(Duration::from_millis(20)), None));
        // The request timed out; the host's failure lands before the waiter gives it up.
        crate::ffi::test_pause::set("completion.giving_up", "race_timeout_fail", || {
            assert_eq!(
                fail(arrived_id("race_timeout_fail"), "boom".into()),
                COMPLETION_OK
            );
        });
        let (error, pending) = std::thread::spawn(move || {
            let error = host
                .request_text("race_timeout_fail", &json!({}))
                .unwrap_err();
            (error, super::super::host_failure::take_pending())
        })
        .join()
        .unwrap();
        crate::ffi::test_pause::clear("race_timeout_fail");
        assert_eq!(error, "boom");
        assert_eq!(pending, Some(arrived_id("race_timeout_fail")));
    }

    #[test]
    fn two_bounded_calls_through_one_notify_pair_share_the_handler_bound() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let user_data = 0x6a7e;
        let key = (record as *const () as usize, user_data);
        let first = bound_handlers(record, user_data, BLOCKING_HANDLER_BOUND);
        let mut bounded = host(None, None);
        bounded.user_data = user_data;
        let bounded = Arc::new(bounded);
        let running = {
            let host = bounded.clone();
            std::thread::spawn(move || host.request_text("bound_first", &json!({})))
        };
        let id = id_of("bound_first");
        // A second blocking call through the same pair starts while the first call's handler runs.
        let second = bound_handlers(record, user_data, BLOCKING_HANDLER_BOUND);
        assert_eq!(
            gate_running(key),
            Some(1),
            "the second call lifted the bound"
        );
        drop(first);
        assert_eq!(gate_running(key), Some(1), "the second call lost its bound");
        assert_eq!(finish(id, Ok("1".into())), COMPLETION_OK);
        assert_eq!(running.join().unwrap().unwrap(), "1");
        drop(second);
        assert_eq!(gate_running(key), None);
    }

    /// Wait until a notice for `name` arrived and return its id.
    fn id_of(name: &str) -> u64 {
        for _ in 0..2500 {
            if let Some((id, ..)) = NOTICES.lock().iter().find(|n| n.1 == name) {
                return *id;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("no notice for {name}");
    }

    #[test]
    fn concurrent_callbacks_complete_out_of_order_from_other_threads() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(None, None));
        let (tx, rx) = mpsc::channel();
        for name in ["cc_a", "cc_b", "cc_c"] {
            let host = host.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                tx.send((name, host.call(name, &json!({"n": name}))))
                    .unwrap();
            });
        }
        let ids: Vec<(u64, &str)> = ["cc_a", "cc_b", "cc_c"]
            .into_iter()
            .map(|n| (id_of(n), n))
            .collect();
        // All three are outstanding at once; complete in reverse order from other threads.
        let completers: Vec<_> = ids
            .iter()
            .rev()
            .map(|&(id, name)| {
                std::thread::spawn(move || {
                    let text = json!({"from": name}).to_string();
                    assert_eq!(finish(id, Ok(text)), COMPLETION_OK);
                })
            })
            .collect();
        for completer in completers {
            completer.join().unwrap();
        }
        for _ in 0..3 {
            let (name, result) = rx.recv().unwrap();
            assert_eq!(result.unwrap(), json!({"from": name}));
        }
    }

    #[test]
    fn a_handler_can_wait_on_another_handlers_completion() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(Some(Duration::from_secs(10)), None));
        let outer = {
            let host = host.clone();
            std::thread::spawn(move || host.call("wait_outer", &json!({})))
        };
        let outer_id = id_of("wait_outer");
        // The outer handler is itself blocked until the inner one completes.
        let outer_done = Arc::new(AtomicUsize::new(0));
        let waiter = {
            let host = host.clone();
            let outer_done = outer_done.clone();
            std::thread::spawn(move || {
                let inner = host.call("wait_inner", &json!({}));
                outer_done.store(1, Ordering::SeqCst);
                finish(outer_id, Ok(inner.unwrap().to_string()))
            })
        };
        let inner_id = id_of("wait_inner");
        assert_eq!(outer_done.load(Ordering::SeqCst), 0);
        assert_eq!(finish(inner_id, Ok("\"inner\"".into())), COMPLETION_OK);
        assert_eq!(waiter.join().unwrap(), COMPLETION_OK);
        assert_eq!(outer.join().unwrap().unwrap(), json!("inner"));
    }

    #[test]
    fn a_failed_storage_request_keeps_the_host_message() {
        let wrapped: Value =
            serde_json::from_str(&storage_failure_json("disk full".into())).unwrap();
        assert_eq!(wrapped, json!({"error": "disk full"}));
        let shaped = r#"{"error":"already shaped"}"#.to_string();
        assert_eq!(storage_failure_json(shaped.clone()), shaped);
    }

    #[test]
    fn unknown_and_double_completion_are_status_codes() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        assert_eq!(finish(u64::MAX, Ok("1".into())), COMPLETION_UNKNOWN_ID);
        assert_eq!(finish(0, Ok("1".into())), COMPLETION_UNKNOWN_ID);
        let host = Arc::new(host(None, None));
        let call = {
            let host = host.clone();
            std::thread::spawn(move || host.call("dc_once", &json!({})))
        };
        let id = id_of("dc_once");
        assert_eq!(finish(id, Ok("1".into())), COMPLETION_OK);
        assert_eq!(call.join().unwrap().unwrap(), json!(1));
        assert_eq!(finish(id, Ok("2".into())), COMPLETION_ALREADY_COMPLETED);
        assert_eq!(finish(id, Err("late".into())), COMPLETION_ALREADY_COMPLETED);
    }

    #[test]
    fn a_failed_handler_and_a_per_request_cancel_report_their_errors() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(None, None));
        let failing = {
            let host = host.clone();
            std::thread::spawn(move || host.call("fl_fail", &json!({})))
        };
        assert_eq!(finish(id_of("fl_fail"), Err("boom".into())), COMPLETION_OK);
        assert_eq!(failing.join().unwrap().unwrap_err(), "boom");
        let cancelled = {
            let host = host.clone();
            std::thread::spawn(move || host.call("fl_cancel", &json!({})))
        };
        let id = id_of("fl_cancel");
        assert_eq!(finish(id, Err(CANCELLED.into())), COMPLETION_OK);
        assert_eq!(cancelled.join().unwrap().unwrap_err(), CANCELLED);
    }

    #[test]
    fn cancelling_the_token_abandons_pending_requests_and_notifies_the_host() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let token = CancellationToken::new();
        let host = Arc::new(host(None, Some(token.clone())));
        let call = {
            let host = host.clone();
            std::thread::spawn(move || host.call("tk_wait", &json!({})))
        };
        let id = id_of("tk_wait");
        token.cancel();
        assert_eq!(call.join().unwrap().unwrap_err(), CANCELLED);
        let notice = NOTICES
            .lock()
            .iter()
            .find(|n| n.1 == CANCEL_NOTICE)
            .cloned()
            .expect("cancel notice");
        assert_eq!(notice.0, 0);
        assert_eq!(
            serde_json::from_str::<Value>(&notice.2).unwrap(),
            json!({"id": id, "reason": "cancelled"})
        );
        // The abandoned id can no longer be completed, and a cancelled token starts no new call.
        assert_eq!(finish(id, Ok("1".into())), COMPLETION_ALREADY_COMPLETED);
        assert_eq!(host.call("tk_never", &json!({})).unwrap_err(), CANCELLED);
        assert!(!NOTICES.lock().iter().any(|n| n.1 == "tk_never"));
    }

    #[test]
    fn a_missed_deadline_is_a_handler_timeout() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = host(Some(Duration::from_millis(30)), None);
        let error = host.call("to_slow", &json!({})).unwrap_err();
        assert!(error.starts_with(HANDLER_TIMEOUT_PREFIX), "{error}");
        let id = id_of("to_slow");
        assert_eq!(finish(id, Ok("1".into())), COMPLETION_ALREADY_COMPLETED);
        let notice = NOTICES
            .lock()
            .iter()
            .find(|n| n.1 == CANCEL_NOTICE)
            .cloned();
        assert!(notice.unwrap().2.contains("timeout"));
    }

    #[test]
    fn a_host_closed_under_a_pending_request_is_never_called_again() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(None, None));
        let call = {
            let host = host.clone();
            std::thread::spawn(move || host.call("cl_wait", &json!({})))
        };
        let id = id_of("cl_wait");
        // The owning native call returned while a detached thread still waits on its request.
        host.closed.cancel();
        assert_eq!(call.join().unwrap().unwrap_err(), CANCELLED);
        assert_eq!(finish(id, Ok("1".into())), COMPLETION_ALREADY_COMPLETED);
        assert_eq!(host.call("cl_never", &json!({})).unwrap_err(), CANCELLED);
        let names: Vec<String> = NOTICES.lock().iter().map(|n| n.1.clone()).collect();
        assert_eq!(
            names,
            ["cl_wait"],
            "a closed host must not receive __ish_cancel"
        );
    }

    /// Set once `close` returned: the host's `notify` may then be gone, so a call after it is a use after free.
    static CLOSE_RETURNED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    /// Calls `notify` received after `close` returned.
    static LATE_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn answer_unless_closed(
        id: u64,
        _: *const c_char,
        _: *const c_char,
        _: *mut c_void,
    ) {
        if CLOSE_RETURNED.load(Ordering::SeqCst) {
            LATE_CALLS.fetch_add(1, Ordering::SeqCst);
        }
        if id != 0 {
            finish(id, Ok("null".into()));
        }
    }

    #[test]
    fn a_closed_host_is_never_called_by_a_request_that_raced_its_close() {
        let _serial = SERIAL.lock();
        LATE_CALLS.store(0, Ordering::SeqCst);
        for _ in 0..300 {
            CLOSE_RETURNED.store(false, Ordering::SeqCst);
            let host = Arc::new(CompletionHost {
                notify: answer_unless_closed,
                ..host(None, None)
            });
            // Rust threads that outlived their call keep issuing requests while the call returns.
            let requesters: Vec<_> = (0..2)
                .map(|_| {
                    let host = host.clone();
                    std::thread::spawn(
                        move || while host.request_text("race", &json!({})).is_ok() {},
                    )
                })
                .collect();
            std::thread::yield_now();
            host.close();
            CLOSE_RETURNED.store(true, Ordering::SeqCst);
            for requester in requesters {
                requester.join().unwrap();
            }
        }
        assert_eq!(
            LATE_CALLS.load(Ordering::SeqCst),
            0,
            "notify was called after close returned"
        );
    }

    #[test]
    fn closing_a_host_notifies_each_pending_request_once() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let host = Arc::new(host(None, None));
        let call = {
            let host = host.clone();
            std::thread::spawn(move || host.call("cn_wait", &json!({})))
        };
        let id = id_of("cn_wait");
        // The native call returns before the waiting thread polled: close sends the notice.
        host.close();
        assert_eq!(call.join().unwrap().unwrap_err(), CANCELLED);
        let notices: Vec<(String, String)> = NOTICES
            .lock()
            .iter()
            .filter(|n| n.1 == CANCEL_NOTICE)
            .map(|n| (n.1.clone(), n.2.clone()))
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].1.contains(&format!("\"id\":{id}")),
            "{notices:?}"
        );
    }

    /// A tool that may change something is awaited through a cancel once it runs. One whose request still waits for the
    /// handler before it, or that the host has not started, never starts; a stage of a running call still does.
    #[test]
    fn a_tool_that_has_not_started_at_the_cancel_never_starts() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let user_data = 9_400_001;
        let _bound = bound_handlers(record, user_data, BLOCKING_HANDLER_BOUND);
        let token = CancellationToken::new();
        let ask = |name: &'static str| {
            let mut host = host(None, Some(token.clone()));
            host.user_data = user_data;
            std::thread::spawn(move || {
                AWAITED_THROUGH_CANCEL.with(|flag| flag.set(true));
                host.request_text(name, &json!({}))
            })
        };
        let running = ask("ns_running");
        let first = id_of("ns_running");
        assert_eq!(super::super::loops::place(first, 0), COMPLETION_OK);
        let queued = ask("ns_queued");
        std::thread::sleep(Duration::from_millis(50));
        token.cancel();
        // It does not wait for the running one to end.
        assert_eq!(queued.join().unwrap().unwrap_err(), CANCELLED_BEFORE_START);
        assert_eq!(finish(first, Ok("1".into())), COMPLETION_OK);
        assert_eq!(running.join().unwrap().unwrap(), "1");
        assert_eq!(
            ask("ns_late").join().unwrap().unwrap_err(),
            CANCELLED_BEFORE_START
        );
        let stage = ask("__ish_ns_stage");
        let id = id_of("__ish_ns_stage");
        assert_eq!(super::super::loops::place(id, 0), COMPLETION_OK);
        assert_eq!(finish(id, Ok("2".into())), COMPLETION_OK);
        assert_eq!(stage.join().unwrap().unwrap(), "2");
        assert!(!NOTICES
            .lock()
            .iter()
            .any(|n| n.1 == "ns_queued" || n.1 == "ns_late"));
    }

    /// The host asks before it starts the function: after the cancel the answer is that it is over.
    #[test]
    fn a_tool_the_host_is_about_to_start_after_the_cancel_is_refused() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let token = CancellationToken::new();
        let host = host(None, Some(token.clone()));
        let call = std::thread::spawn(move || {
            AWAITED_THROUGH_CANCEL.with(|flag| flag.set(true));
            host.request_text("ns_asked", &json!({}))
        });
        let id = id_of("ns_asked");
        token.cancel();
        assert_eq!(
            super::super::loops::place(id, 0),
            COMPLETION_ALREADY_COMPLETED
        );
        assert_eq!(call.join().unwrap().unwrap_err(), CANCELLED_BEFORE_START);
    }

    #[test]
    fn a_request_awaited_through_cancel_outlives_the_runs_token() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let token = CancellationToken::new();
        let host = Arc::new(host(None, Some(token.clone())));
        let call = {
            let host = host.clone();
            std::thread::spawn(move || {
                AWAITED_THROUGH_CANCEL.with(|flag| flag.set(true));
                host.call("aw_mutating", &json!({}))
            })
        };
        let id = id_of("aw_mutating");
        token.cancel();
        // The host is told once, so the handler's cancellation fires; Rust keeps waiting for it.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !NOTICES.lock().iter().any(|n| n.1 == CANCEL_NOTICE) {
            assert!(
                Instant::now() < deadline,
                "an awaited request never got its cancel notice"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(!call.is_finished());
        assert_eq!(finish(id, Ok("7".into())), 0);
        assert_eq!(call.join().unwrap().unwrap(), json!(7));
        // Closing the host afterwards sends no second notice.
        host.close();
        let notices: Vec<_> = NOTICES
            .lock()
            .iter()
            .filter(|n| n.1 == CANCEL_NOTICE)
            .cloned()
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(
            serde_json::from_str::<Value>(&notices[0].2).unwrap(),
            json!({"id": id, "reason": "cancelled"})
        );
    }

    /// `close` owes the notice of a request it took: one whose own thread gives up in between is told too.
    #[test]
    fn a_request_given_up_while_its_host_closes_gets_its_cancel_notice() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let token = CancellationToken::new();
        let closing = Arc::new(host(None, Some(token.clone())));
        let (over, ended) = std::sync::mpsc::channel();
        let call = {
            let host = closing.clone();
            std::thread::spawn(move || {
                let answer = host.call("cl_waits", &json!({}));
                over.send(()).unwrap();
                answer
            })
        };
        let id = id_of("cl_waits");
        let ended = Mutex::new(ended);
        super::super::test_pause::set("completion.close.taken", &id.to_string(), move || {
            token.cancel();
            ended.lock().recv_timeout(Duration::from_secs(30)).unwrap();
        });
        closing.close();
        super::super::test_pause::clear(&id.to_string());
        assert_eq!(call.join().unwrap(), Err(CANCELLED.to_string()));
        let notices = NOTICES
            .lock()
            .iter()
            .filter(|n| n.1 == CANCEL_NOTICE && n.2.contains(&format!("\"id\":{id}")))
            .count();
        assert_eq!(notices, 1);
    }

    /// Rust decides whether a call waits for a function that answers later: only one that is not blocking does.
    #[test]
    fn a_function_that_answers_later_is_refused_in_a_blocking_call_only() {
        use crate::ffi::{ish_ffi_callback_answers_later, ish_ffi_callback_complete};
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        assert_eq!(
            ish_ffi_callback_answers_later(u64::MAX),
            COMPLETION_UNKNOWN_ID
        );
        for (name, user_data, blocking) in
            [("al_waits", 0x6a81, false), ("al_blocks", 0x6a82, true)]
        {
            let _bound =
                blocking.then(|| bound_handlers(record, user_data, BLOCKING_HANDLER_BOUND));
            let mut asked = host(None, None);
            asked.user_data = user_data;
            let call = std::thread::spawn(move || asked.request_text(name, &json!({})));
            let id = id_of(name);
            let status = if blocking {
                COMPLETION_ALREADY_COMPLETED
            } else {
                COMPLETION_OK
            };
            assert_eq!(ish_ffi_callback_answers_later(id), status, "{name}");
            // A refused request takes no later answer.
            let late = unsafe { ish_ffi_callback_complete(id, c"1".as_ptr()) };
            assert_eq!(late == COMPLETION_OK, !blocking, "{name}");
            let answer = call.join().unwrap();
            assert_eq!(answer.is_err(), blocking, "{name}: {answer:?}");
            if let Err(error) = answer {
                assert!(
                    error.contains("pending awaitable during a blocking call"),
                    "{error}"
                );
            }
        }
    }

    /// A refused request is told once that it is over, also when its host closes or its deadline passes before the
    /// thread that waits for it reads the refusal.
    #[test]
    fn a_refused_request_is_told_once_whoever_ends_it() {
        use crate::ffi::{ish_ffi_callback_reject_async, test_pause};
        let _serial = SERIAL.lock();
        for (name, point) in [
            ("rf_waits", None),
            ("rf_closes", Some("completion.result_taken")),
            ("rf_told", Some("completion.refused_told")),
            ("rf_late", Some("completion.giving_up")),
        ] {
            NOTICES.lock().clear();
            let timeout = (name == "rf_late").then(|| Duration::from_millis(50));
            let refused = Arc::new(host(timeout, None));
            let (go, gone) = std::sync::mpsc::channel::<()>();
            let (reached, there) = std::sync::mpsc::channel::<()>();
            let (gone, reached) = (Mutex::new(gone), Mutex::new(reached));
            if let Some(point) = point {
                test_pause::set(point, name, move || {
                    let _ = reached.lock().send(());
                    let _ = gone.lock().recv_timeout(Duration::from_secs(30));
                });
            }
            let call = {
                let host = refused.clone();
                std::thread::spawn(move || host.call(name, &json!({})))
            };
            let id = id_of(name);
            if name == "rf_late" {
                there.recv_timeout(Duration::from_secs(30)).unwrap();
            }
            assert_eq!(ish_ffi_callback_reject_async(id), COMPLETION_OK);
            if matches!(name, "rf_closes" | "rf_told") {
                there.recv_timeout(Duration::from_secs(30)).unwrap();
                refused.close();
            }
            let _ = go.send(());
            let error = call.join().unwrap().unwrap_err();
            test_pause::clear(name);
            assert!(
                error.contains("pending awaitable during a blocking call"),
                "{error}"
            );
            refused.close();
            let told = NOTICES
                .lock()
                .iter()
                .filter(|n| n.1 == CANCEL_NOTICE && n.2.contains(&format!("\"id\":{id}")))
                .count();
            assert_eq!(told, 1, "{name}");
        }
    }

    #[test]
    fn an_awaited_request_that_never_returns_after_a_cancel_is_given_up_after_the_grace_period() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let token = CancellationToken::new();
        let stuck = Arc::new(host(None, Some(token.clone())));
        let call = {
            let host = stuck.clone();
            std::thread::spawn(move || {
                AWAITED_THROUGH_CANCEL.with(|flag| flag.set(true));
                host.call("gr_stuck", &json!({}))
            })
        };
        let id = id_of("gr_stuck");
        token.cancel();
        let cancelled_at = Instant::now();
        let error = call.join().unwrap().unwrap_err();
        let took = cancelled_at.elapsed();
        let grace = crate::engine::batch::CANCELLED_CALL_GRACE;
        assert!(
            took >= grace - Duration::from_millis(100) && took < grace + Duration::from_secs(5),
            "{took:?}"
        );
        assert!(
            error.contains("did not return after cancellation"),
            "{error}"
        );
        // One notice in all; the late completion is answered and ignored.
        let notices = NOTICES
            .lock()
            .iter()
            .filter(|n| n.1 == CANCEL_NOTICE && n.2.contains(&format!("\"id\":{id}")))
            .count();
        assert_eq!(notices, 1);
        assert_eq!(finish(id, Ok("late".into())), COMPLETION_ALREADY_COMPLETED);
        // A shorter handler timeout still wins.
        let token = CancellationToken::new();
        let quick = Arc::new(host(Some(Duration::from_millis(300)), Some(token.clone())));
        let call = {
            let host = quick.clone();
            std::thread::spawn(move || {
                AWAITED_THROUGH_CANCEL.with(|flag| flag.set(true));
                host.call("gr_quick", &json!({}))
            })
        };
        id_of("gr_quick");
        token.cancel();
        let error = call.join().unwrap().unwrap_err();
        assert!(error.starts_with(HANDLER_TIMEOUT_PREFIX), "{error}");
    }

    #[test]
    fn a_request_made_after_the_cancel_is_given_up_after_the_grace_period_too() {
        // The `end_trace` of a cancelled run, served by a host that never answers it.
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let token = CancellationToken::new();
        token.cancel();
        let host = Arc::new(host(None, Some(token)));
        let started = Instant::now();
        let error = {
            let host = host.clone();
            std::thread::spawn(move || {
                AWAITED_THROUGH_CANCEL.with(|flag| flag.set(true));
                host.call("__ish_end_trace", &json!({}))
            })
        }
        .join()
        .unwrap()
        .unwrap_err();
        let grace = crate::engine::batch::CANCELLED_CALL_GRACE;
        assert!(started.elapsed() >= grace - Duration::from_millis(100));
        assert!(
            error.contains("did not return after cancellation"),
            "{error}"
        );
        let id = id_of("__ish_end_trace");
        assert_eq!(finish(id, Ok("late".into())), COMPLETION_ALREADY_COMPLETED);
    }

    /// The grace of a cancelled run is one deadline for all its requests: a run that makes several
    /// requests after the cancel to a host that answers none of them waits the grace once, not once
    /// per request, and a request made after the deadline is not sent.
    #[test]
    fn a_cancelled_run_waits_the_grace_once_for_all_its_requests() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let token = CancellationToken::new();
        let host = Arc::new(host(None, Some(token.clone())));
        let call = |name: &'static str| {
            let host = host.clone();
            std::thread::spawn(move || {
                AWAITED_THROUGH_CANCEL.with(|flag| flag.set(true));
                host.call(name, &json!({}))
            })
        };
        // A mutating tool running when the run is cancelled, then the run's `end_trace` and a
        // persistence hook, one after the other, none of them answered.
        let tool = call("go_tool");
        id_of("go_tool");
        token.cancel();
        let cancelled_at = Instant::now();
        let mut errors = vec![tool.join().unwrap().unwrap_err()];
        for name in ["go_end_trace", "go_save"] {
            errors.push(call(name).join().unwrap().unwrap_err());
        }
        let took = cancelled_at.elapsed();
        let grace = crate::engine::batch::CANCELLED_CALL_GRACE;
        assert!(
            took >= grace - Duration::from_millis(100) && took < grace + Duration::from_secs(3),
            "the cancelled run waited {took:?} for its host"
        );
        for error in &errors {
            assert!(
                error.contains("did not return after cancellation"),
                "{error}"
            );
        }
        // The requests made once the grace was spent never reached the host.
        let notices = NOTICES.lock();
        assert!(
            !notices
                .iter()
                .any(|n| n.1 == "go_end_trace" || n.1 == "go_save"),
            "{notices:?}"
        );
    }

    #[test]
    fn an_awaited_request_cancelled_while_the_host_closes_is_told_once() {
        let _serial = SERIAL.lock();
        NOTICES.lock().clear();
        let token = CancellationToken::new();
        let closing = Arc::new(host(None, Some(token.clone())));
        let call = {
            let host = closing.clone();
            std::thread::spawn(move || {
                AWAITED_THROUGH_CANCEL.with(|flag| flag.set(true));
                host.call("aw_closing", &json!({}))
            })
        };
        let id = id_of("aw_closing");
        token.cancel();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !NOTICES.lock().iter().any(|n| n.1 == CANCEL_NOTICE) {
            assert!(Instant::now() < deadline, "no cancel notice");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The owning call returns while the handler still runs: the request is abandoned, not told again.
        closing.close();
        assert_eq!(call.join().unwrap().unwrap_err(), CANCELLED);
        let count = NOTICES
            .lock()
            .iter()
            .filter(|n| n.1 == CANCEL_NOTICE && n.2.contains(&format!("\"id\":{id}")))
            .count();
        assert_eq!(count, 1);

        // A request made after the token fired (the `end_trace` of a cancelled run) gets no notice.
        NOTICES.lock().clear();
        let later = Arc::new(host(None, Some(token.clone())));
        let late = {
            let host = later.clone();
            std::thread::spawn(move || {
                AWAITED_THROUGH_CANCEL.with(|flag| flag.set(true));
                host.call("__ish_end_trace", &json!({}))
            })
        };
        let id = id_of("__ish_end_trace");
        std::thread::sleep(Duration::from_millis(30));
        assert!(!NOTICES.lock().iter().any(|n| n.1 == CANCEL_NOTICE));
        assert_eq!(finish(id, Ok("1".into())), COMPLETION_OK);
        assert_eq!(late.join().unwrap().unwrap(), json!(1));
    }

    /// The notices host-callbacks.json publishes are the ones Rust sends.
    #[test]
    fn the_published_notices_are_the_constants_rust_sends() {
        let spec: Value =
            serde_json::from_str(include_str!("../../schemas/host-callbacks.json")).unwrap();
        let notices = &spec["notices"];
        assert_eq!(notices["cancel"]["name"], CANCEL_NOTICE);
        let mut closed: Vec<&str> = notices["closed"]["names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        closed.sort_unstable();
        let mut sent = vec![
            AGENT_HOST_CLOSED_NOTICE,
            FLEET_CLOSED_NOTICE,
            HOST_CALLBACK_CLOSED_NOTICE,
            SANDBOX_CLOSED_NOTICE,
            STORAGE_CLOSED_NOTICE,
            super::super::http_listener::CLOSED_NOTICE,
        ];
        sent.sort_unstable();
        assert_eq!(closed, sent);
        assert!(closed.iter().all(|name| name.ends_with("_closed")));
        assert_eq!(notices["done"]["names"], serde_json::json!(["__ish_done"]));
    }
}

#[cfg(test)]
mod host_status_tests {
    use super::*;

    #[test]
    fn completion_statuses_only_accept_success() {
        for kind in ["on_loop", "await", "failure", "spawn", "chunk"] {
            for status in [
                COMPLETION_OK,
                COMPLETION_UNKNOWN_ID,
                COMPLETION_ALREADY_COMPLETED,
                COMPLETION_INVALID_ARGUMENT,
                COMPLETION_FAILURE_ANSWERED,
                SPAWN_HOSTS_QUIESCED,
            ] {
                assert_eq!(
                    host_status(kind, json!(status)).unwrap()["accepted"],
                    if kind == "on_loop" {
                        status != COMPLETION_ALREADY_COMPLETED
                    } else {
                        status == COMPLETION_OK
                    }
                );
            }
        }
        assert_eq!(
            host_status("on_loop", json!(COMPLETION_UNKNOWN_ID)).unwrap()["accepted"],
            true
        );
        assert_eq!(
            host_status("placed", json!(COMPLETION_UNKNOWN_ID)).unwrap()["accepted"],
            false
        );
        // Rust names a refused chunk and a refused start; every other refusal is the host's own to act on.
        for (kind, code) in [("chunk", "chunk_refused"), ("spawn", "spawn_failed")] {
            let answer = host_status(kind, json!(SPAWN_HOSTS_QUIESCED)).unwrap();
            assert_eq!(answer["failure"]["code"], code, "{answer}");
            assert_eq!(answer["failure"]["details"]["status"], SPAWN_HOSTS_QUIESCED);
            assert!(host_status(kind, json!(COMPLETION_OK)).unwrap()["failure"].is_null());
        }
        assert!(host_status("await", json!(COMPLETION_UNKNOWN_ID)).unwrap()["failure"].is_null());
        assert!(host_status("unknown", json!(0)).is_err());
        assert!(host_status("await", json!(null)).is_err());
    }
}
