//! Async delegation fleet: Rust owns the job threads, cancellation and drain.
//!
//! `AsyncDelegationFleet` used to be host code in every SDK: a name-to-handler map, one
//! goroutine/task/thread per job, a cancel map, `async_jobs.callback_result` reporting and a
//! drain on close. The fleet now lives here once. The host supplies only the named subagent
//! handlers, through the [`HostCall`] trait: the C ABI entry point
//! `ish_ffi_async_jobs_open_fleet` implements it over a tool-shaped callback
//! `(handler_name, args_json) -> result_json` that stays registered until the fleet is closed.
//!
//! The callback is called on Rust-owned threads, possibly several at once:
//!
//! * `<subagent name>` with `{"job_id", "prompt", "delegation"}` runs one job on its own thread and must
//!   return the subagent output as a JSON string. `delegation` is the job's usage scope: a handler that
//!   forwards it unchanged as `delegation` on its nested `agent.run` counts that run's usage as the
//!   job's (`AsyncJob.usage`) and, while the launching run lasts, in that run's totals and budgets. A failing handler (nonzero status) fails the job; if a
//!   cancel was requested first, the job counts as cancelled instead.
//! * `__ish_cancel` with `{"job_id"}` asks the host to stop that job's handler; the handler is
//!   expected to return soon afterwards. The host answers `false` when that job's handler is not
//!   running on its side (yet): Rust asks again until it is delivered or the job finished, so the
//!   host keeps no cancel bookkeeping of its own. Any other answer ends the request. A failure (nonzero
//!   status), like a cancel Rust could not send, is the error of the `cancel` call that asked; the job
//!   stays recorded as cancelled. A close has no error to give: it only tries again while no thread can
//!   be started to send the cancel from.
//!
//! Each job also carries a cancellation token passed to [`HostCall::call_cancelable`]: the
//! completion form `ish_ffi_async_jobs_open_fleet_completion` stops waiting for the job's request
//! when it is cancelled and tells the host with the generic `__ish_cancel` notice (id 0, the
//! request id), so asynchronous hosts cancel the job's task like any abandoned request.
//!
//! Job state transitions are the Rust-owned ones of `async_jobs.tool_action` and
//! `async_jobs.callback_result`; this module only schedules and cancels the host work.

use super::async_jobs;
use super::handles::UniversalHandleRegistry;
use super::host_ops::HostCall;
use super::next_handle;
use crate::engine::subagents::{
    check_recursion_guard, current_delegation, delegation_refusal, DelegationState,
    DEFAULT_MAX_DEPTH,
};
use crate::engine::usage_scopes::JobUsageScope;
use crate::protocols::AsyncJobStore;
use parking_lot::{Condvar, Mutex};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::thread::ThreadId;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Reserved handler name that asks the host to cancel one running job.
pub(crate) const CANCEL_HANDLER: &str = "__ish_cancel";
const CLOSED_ERROR: &str = "AsyncDelegationFleet is closed";
const INVALID_HANDLE: &str = "Invalid async fleet handle";
const DEFAULT_DRAIN_SECONDS: f64 = 30.0;
/// First and longest wait between two `__ish_cancel` calls the host answered `false`.
const CANCEL_RETRY_START: Duration = Duration::from_micros(100);
const CANCEL_RETRY_MAX: Duration = Duration::from_millis(5);
/// The thread a `__ish_cancel` is sent from.
const CANCEL_THREAD: &str = "ish-async-fleet-cancel";

/// Why the host was not told to cancel a job.
#[derive(Debug)]
enum CancelFailure {
    /// No thread could be started to call the host from: nothing was sent.
    NotSent(String),
    /// The host's `__ish_cancel` failed or panicked.
    Failed(String),
}

impl std::fmt::Display for CancelFailure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent(error) | Self::Failed(error) => out.write_str(error),
        }
    }
}

/// Run `send` on a thread of its own, which keeps the host callback out of any Tokio context of the
/// caller.
fn on_cancel_thread(
    send: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), CancelFailure> {
    #[cfg(test)]
    if super::test_pause::thread_refused(CANCEL_THREAD) {
        return Err(CancelFailure::NotSent(format!(
            "failed to start {CANCEL_THREAD} thread: refused"
        )));
    }
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran = started.clone();
    super::run_on_host_callback_thread_sync(CANCEL_THREAD, move || {
        ran.store(true, std::sync::atomic::Ordering::SeqCst);
        send()
    })
    .and_then(|sent| sent)
    .map_err(|error| {
        if started.load(std::sync::atomic::Ordering::SeqCst) {
            CancelFailure::Failed(error)
        } else {
            CancelFailure::NotSent(error)
        }
    })
}

/// The job threads of a fleet, with their ids (a close never joins its own thread).
type JobThreads = Vec<(ThreadId, super::host_threads::HostThread<()>)>;

/// One job between `start` and the end of its thread.
struct RunningJob {
    /// Cancelled once a cancel was requested for the job.
    token: CancellationToken,
    /// True once the host handler was called: only then does a cancel reach the host.
    host_called: bool,
}

struct FleetState {
    closed: bool,
    /// Running jobs, by job id.
    running: HashMap<String, RunningJob>,
    /// Job threads currently inside the host handler (bounded by `max_concurrency`).
    active: usize,
    threads: JobThreads,
    /// `__ish_cancel` helper threads that have not finished yet. `shutdown` waits for them so the
    /// host callback is never released while one of them can still call it.
    pending_cancels: usize,
    /// The number of jobs the close cancelled, set once the close has finished (`on_close` ran). A close that
    /// finds the fleet closing waits for it and answers the same.
    closed_with: Option<usize>,
    /// The same number, set when the close starts (a close that does not wait answers it).
    closing_with: Option<usize>,
}

thread_local! {
    /// The fleets (`FleetInner` addresses) with a `__ish_cancel` helper that waits for this thread: on a
    /// helper thread its own fleet, after those of the helpers it was started from (a cancel handler that
    /// closes another fleet). A close must not wait for those helpers. Empty on other threads.
    static CANCEL_WAITERS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The fleet (`FleetInner` address) whose job or cancel-helper thread this is, or 0. A close that arrives
    /// on such a thread while the fleet closes must not wait: the close is waiting for that thread.
    static FLEET_THREAD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The jobs cancelled by a close this thread's handler made, to be ended once the handler returned.
    static CLOSE_AT_END: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The number of `fleet`'s `__ish_cancel` helpers that wait for the calling thread.
fn cancel_waiters(fleet: usize) -> usize {
    CANCEL_WAITERS.with(|waiters| waiters.borrow().iter().filter(|own| **own == fleet).count())
}

/// Marks one `__ish_cancel` helper as finished, even on a panic.
struct CancelGuard(Arc<FleetInner>);

impl Drop for CancelGuard {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.pending_cancels -= 1;
        self.0.cancels_done.notify_all();
    }
}

struct FleetInner {
    store: AsyncJobStore,
    store_handle: String,
    /// Subagent names the fleet serves; `async_fleet.register_subagent` appends to it.
    subagents: Mutex<Vec<String>>,
    host: Arc<dyn HostCall + Send>,
    on_close: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    state: Mutex<FleetState>,
    idle: Condvar,
    cancels_done: Condvar,
    /// Signalled when a close finished (`FleetState::closed_with` is set).
    close_done: Condvar,
    /// Most job handlers running at once; `None` (the default) is unbounded.
    max_concurrency: Option<usize>,
    /// Wakes job threads waiting for a free handler slot.
    slots: Condvar,
    /// The handles the fleet's options name, open while the fleet is.
    _pins: super::handles::Pins,
    /// The usage scope of each job this fleet launched, by job id, kept after the job ends.
    usages: Mutex<HashMap<String, JobUsageScope>>,
}

/// A delegation fleet. Dropping the last reference closes it like a release of its handle, without
/// waiting for its handlers.
pub(crate) struct AsyncFleet {
    inner: Arc<FleetInner>,
}

impl Drop for AsyncFleet {
    fn drop(&mut self) {
        self.inner.close_in_background();
    }
}

/// Ends the job's usage scope when dropped: the job keeps its numbers, and the runs it was launched
/// under are let go. `start` makes one with the scope and the job's thread owns it, so it also ends for a
/// thread that never started.
struct EndUsage {
    inner: Arc<FleetInner>,
    job_id: String,
}

impl Drop for EndUsage {
    fn drop(&mut self) {
        if let Some(usage) = self.inner.usages.lock().get(&self.job_id) {
            usage.end();
        }
    }
}

/// Removes a finished job from the running table and wakes drain waiters, even on a panic.
struct JobGuard {
    inner: Arc<FleetInner>,
    job_id: String,
    usage: Option<EndUsage>,
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        // Before the job leaves the table: whoever saw the fleet idle reads an ended job.
        self.usage.take();
        let mut state = self.inner.state.lock();
        state.running.remove(&self.job_id);
        if state.running.is_empty() {
            self.inner.idle.notify_all();
        }
    }
}

impl FleetInner {
    fn ensure_open(&self) -> Result<(), String> {
        if self.state.lock().closed {
            Err(CLOSED_ERROR.into())
        } else {
            Ok(())
        }
    }

    /// Ask the host to cancel the job's handler. Does nothing for a job that is not running; a job
    /// whose handler was not called yet is cancelled in Rust without a host notice.
    fn cancel_job(self: &Arc<Self>, job_id: &str) -> Result<(), CancelFailure> {
        {
            let mut state = self.state.lock();
            let Some(job) = state.running.get(job_id) else {
                return Ok(());
            };
            // The token fires under the lock: `run_job` decides under it whether to call the handler, so
            // it either sees the token cancelled, or has set `host_called` and the host is told below.
            job.token.cancel();
            if !job.host_called {
                drop(state);
                super::test_pause::at("async_fleet.cancel.untold", &self.store_handle);
                self.slots.notify_all();
                return Ok(());
            }
            state.pending_cancels += 1;
        }
        let _pending = CancelGuard(self.clone());
        let inner = self.clone();
        let id = job_id.to_owned();
        let mut waiters = CANCEL_WAITERS.with(|waiters| waiters.borrow().clone());
        waiters.push(Arc::as_ptr(self) as usize);
        on_cancel_thread(move || {
            CANCEL_WAITERS.with(|own| *own.borrow_mut() = waiters);
            FLEET_THREAD.with(|fleet| fleet.set(Arc::as_ptr(&inner) as usize));
            let _close = CloseAtEnd(inner.clone());
            inner.deliver_cancel(&id)
        })
    }

    /// Send `__ish_cancel` until the host has it. The host answers `false` while the job's
    /// handler has not started on its side yet; Rust then asks again (with a short backoff)
    /// until the host answers anything else or the job is no longer running under this cancel.
    /// The host therefore keeps only its running handlers: Rust owns the cancel that arrives
    /// early and never sends one after the handler returned.
    fn deliver_cancel(&self, job_id: &str) -> Result<(), String> {
        let args = json!({"job_id": job_id});
        let mut backoff = CANCEL_RETRY_START;
        loop {
            if self.host.call(CANCEL_HANDLER, &args)? != Value::Bool(false) {
                return Ok(());
            }
            let still_cancelling = {
                let state = self.state.lock();
                state
                    .running
                    .get(job_id)
                    .is_some_and(|job| job.token.is_cancelled())
            };
            if !still_cancelling {
                return Ok(());
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(CANCEL_RETRY_MAX);
        }
    }

    /// `job` (an `AsyncJob` record) with its `usage` when this fleet launched it.
    fn with_usage(&self, mut job: Value) -> Value {
        let usage = job
            .get("job_id")
            .and_then(Value::as_str)
            .and_then(|id| self.usages.lock().get(id).map(JobUsageScope::usage));
        if let (Some(usage), Some(object)) = (usage, job.as_object_mut()) {
            object.insert("usage".into(), json!(usage));
        }
        job
    }

    /// Run the job's subagent handler on its own thread and record the outcome.
    fn start(self: &Arc<Self>, job: &Value) -> Result<(), String> {
        let job_id = job
            .get("job_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let name = job
            .get("subagent_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let prompt = job
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let flag = CancellationToken::new();
        let mut state = self.state.lock();
        if state.closed {
            drop(state);
            // The fleet closed between planning and scheduling: the job never runs.
            self.store
                .record_callback_result(&job_id, "", None, true)
                .map_err(|error| {
                    format!(
                        "{CLOSED_ERROR}; job '{job_id}' could not be recorded as cancelled: {error}"
                    )
                })?;
            return Err(CLOSED_ERROR.into());
        }
        state.threads.retain(|(_, thread)| !thread.is_finished());
        // Created on the launching thread: inside a run's tool call it is that run's scope.
        let usage = JobUsageScope::launch();
        let delegation = DelegationState {
            usage_scope: Some(usage.id().to_owned()),
            // A job launched by a run is that run's child; one a host launches outside any run
            // starts a chain.
            ..current_delegation().unwrap_or(DelegationState {
                depth: 0,
                max_depth: DEFAULT_MAX_DEPTH,
                chain: Vec::new(),
                usage_scope: None,
            })
        };
        self.usages.lock().insert(job_id.clone(), usage);
        state.running.insert(
            job_id.clone(),
            RunningJob {
                token: flag.clone(),
                host_called: false,
            },
        );
        let inner = self.clone();
        let thread_job = job_id.clone();
        let ends = EndUsage {
            inner: self.clone(),
            job_id: job_id.clone(),
        };
        let log = tracing::dispatcher::get_default(Clone::clone);
        let spawned = super::spawn_thread("ish-async-subagent", move || {
            tracing::dispatcher::with_default(&log, || {
                inner.run_job(ends, thread_job, name, prompt, delegation, flag)
            })
        });
        match spawned {
            Ok(thread) => {
                state.threads.push((thread.thread().id(), thread));
                Ok(())
            }
            Err(message) => {
                state.running.remove(&job_id);
                if state.running.is_empty() {
                    self.idle.notify_all();
                }
                drop(state);
                // The job carries the failure; a store that cannot take it leaves only the launch to.
                self.store
                    .record_callback_result(&job_id, "", Some(&message), false)
                    .map_err(|error| {
                        format!(
                            "{message}; job '{job_id}' could not be recorded as failed: {error}"
                        )
                    })?;
                Ok(())
            }
        }
    }

    /// Record the outcome of a job nothing waits for: a store that cannot take it is logged.
    fn record(&self, job_id: &str, result: &str, error: Option<&str>, cancelled: bool) {
        if let Err(error) = self
            .store
            .record_callback_result(job_id, result, error, cancelled)
        {
            crate::warnings::ish_warn!(
                "the outcome of async job {job_id} could not be recorded: {error}"
            );
        }
    }

    fn run_job(
        self: Arc<Self>,
        ends: EndUsage,
        job_id: String,
        name: String,
        prompt: String,
        delegation: DelegationState,
        cancel: CancellationToken,
    ) {
        FLEET_THREAD.with(|fleet| fleet.set(Arc::as_ptr(&self) as usize));
        // Declared first, so dropped last: after the handler returned and the job is recorded.
        let _close = CloseAtEnd(self.clone());
        let _guard = JobGuard {
            inner: self.clone(),
            job_id: job_id.clone(),
            usage: Some(ends),
        };
        // Wait for a handler slot when the fleet bounds its concurrency.
        {
            let mut state = self.state.lock();
            if let Some(limit) = self.max_concurrency {
                while state.active >= limit && !cancel.is_cancelled() && !state.closed {
                    self.slots.wait_for(&mut state, Duration::from_millis(50));
                }
            }
            if cancel.is_cancelled() || state.closed {
                drop(state);
                self.record(&job_id, "", None, true);
                return;
            }
            state.active += 1;
            if let Some(job) = state.running.get_mut(&job_id) {
                job.host_called = true;
            }
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            self.host.call_cancelable_awaited(
                &name,
                &json!({"job_id": job_id, "prompt": prompt, "delegation": delegation}),
                &cancel,
            )
        }));
        {
            let mut state = self.state.lock();
            state.active -= 1;
            self.slots.notify_one();
        }
        let (result, error, cancelled) = match outcome {
            Ok(Ok(Value::String(text))) => (text, None, false),
            Ok(Ok(_)) => (
                String::new(),
                Some(format!("subagent handler '{name}' must return a string")),
                false,
            ),
            Ok(Err(message)) => {
                let cancelled = cancel.is_cancelled();
                (String::new(), (!cancelled).then_some(message), cancelled)
            }
            Err(_) => (
                String::new(),
                Some("subagent callback panicked".to_string()),
                false,
            ),
        };
        self.record(&job_id, &result, error.as_deref(), cancelled);
    }

    /// Cancel every running job, wait for the job threads, then release the host callback: when it
    /// returns no handler is running and `on_close` ran. The number of running jobs it cancelled
    /// (the same count for every close: one that arrives while the fleet is closing waits for that close to
    /// finish and answers what it answered). Idempotent; a handler that closes its own fleet is not joined
    /// from its own thread, and a close from one of the fleet's own handler or cancel threads does not wait
    /// for the close that is waiting for that thread (it answers 0).
    fn shutdown(self: &Arc<Self>) -> usize {
        match self.begin_close() {
            Some((running, threads)) => self.finish_close(running, threads),
            None => {
                let mut state = self.state.lock();
                let this = Arc::as_ptr(self) as usize;
                if FLEET_THREAD.with(|fleet| fleet.get()) == this || cancel_waiters(this) > 0 {
                    return state.closed_with.unwrap_or(0);
                }
                while state.closed_with.is_none() {
                    self.close_done.wait(&mut state);
                }
                state.closed_with.unwrap_or(0)
            }
        }
    }

    /// Close without waiting (the release of the handle: `handle.close`, also from a finalizer or from
    /// inside one of the fleet's own handlers): the fleet refuses new work and its jobs' tokens fire at
    /// once; a Rust thread then asks the host to stop the running handlers, joins the job threads and runs
    /// `on_close` (the host keeps its callback until then, as the entry points require). The number of
    /// running jobs the close cancelled; a fleet already closing answers what its first close answered.
    fn close_in_background(self: &Arc<Self>) -> usize {
        let Some((running, threads)) = self.begin_close() else {
            let state = self.state.lock();
            return state.closing_with.or(state.closed_with).unwrap_or(0);
        };
        let cancelled = running.len();
        let work = Arc::new(Mutex::new(Some((running, threads))));
        let handed = work.clone();
        let inner = self.clone();
        let log = tracing::dispatcher::get_default(Clone::clone);
        let spawned = std::thread::Builder::new()
            .name("ish-async-fleet-close".into())
            .spawn(move || {
                if let Some((running, threads)) = handed.lock().take() {
                    tracing::dispatcher::with_default(&log, || {
                        inner.finish_close(running, threads)
                    });
                }
                super::host_threads::leave();
            });
        if spawned.is_err() {
            // No thread to hand the wait to: finish the close here, as `shutdown` does.
            if let Some((running, threads)) = work.lock().take() {
                self.finish_close(running, threads);
            }
        }
        cancelled
    }

    /// The first close marks the fleet closed and fires every running job's token: the running jobs and
    /// the job threads it hands to [`Self::finish_close`]. `None` when a close already started.
    fn begin_close(self: &Arc<Self>) -> Option<(Vec<String>, JobThreads)> {
        let mut state = self.state.lock();
        if state.closed {
            return None;
        }
        state.closed = true;
        state.closing_with = Some(state.running.len());
        for job in state.running.values() {
            job.token.cancel();
        }
        self.slots.notify_all();
        Some((
            state.running.keys().cloned().collect::<Vec<_>>(),
            std::mem::take(&mut state.threads),
        ))
    }

    /// The rest of a close: record the jobs as cancelled, ask the host to stop their handlers, join the
    /// job threads, wait for the cancel helpers, then run `on_close`.
    fn finish_close(self: &Arc<Self>, running: Vec<String>, threads: JobThreads) -> usize {
        let cancelled = running.len();
        for job_id in running {
            self.record(&job_id, "", None, true);
            // The join below waits for the handler, so the host has to hear of the cancel: try again
            // while no thread can be started to send it from, until the job ends by itself.
            let mut backoff = CANCEL_RETRY_START;
            loop {
                match self.cancel_job(&job_id) {
                    Ok(()) => break,
                    Err(CancelFailure::NotSent(_)) => {}
                    Err(CancelFailure::Failed(error)) => {
                        // A close answers only its count, so the log is where this is told.
                        crate::warnings::ish_warn!(
                            "a close could not cancel the handler of job {job_id}: {error}"
                        );
                        break;
                    }
                }
                super::test_pause::at("async_fleet.close.unsent", &self.store_handle);
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(CANCEL_RETRY_MAX);
            }
        }
        let current = std::thread::current().id();
        for (id, thread) in threads {
            if id != current {
                let _ = thread.join();
            }
        }
        {
            // Another thread may still be inside a `__ish_cancel` host call; the helpers of this fleet
            // that wait for this thread cannot finish before this close does.
            let own = cancel_waiters(Arc::as_ptr(self) as usize);
            let mut state = self.state.lock();
            while state.pending_cancels > own {
                super::test_pause::at("async_fleet.close.cancels", &self.store_handle);
                self.cancels_done.wait(&mut state);
            }
        }
        if FLEET_THREAD.with(|fleet| fleet.get()) == Arc::as_ptr(self) as usize {
            // The handler that closed its own fleet has not returned, and the host keeps its callback
            // until it has: its thread ends the close then ([`CloseAtEnd`]).
            CLOSE_AT_END.with(|end| end.set(Some(cancelled)));
        } else {
            self.closed(cancelled);
        }
        cancelled
    }

    /// The end of a close, once no handler runs: `on_close`, and the waiting closes go on.
    fn closed(&self, cancelled: usize) {
        if let Some(on_close) = self.on_close.lock().take() {
            on_close();
        }
        self.state.lock().closed_with = Some(cancelled);
        self.close_done.notify_all();
    }
}

/// Ends, as a job or cancel thread does, a close that a handler on it made.
struct CloseAtEnd(Arc<FleetInner>);

impl Drop for CloseAtEnd {
    fn drop(&mut self) {
        if let Some(cancelled) = CLOSE_AT_END.with(|end| end.take()) {
            self.0.closed(cancelled);
        }
    }
}

impl AsyncFleet {
    pub(crate) fn store_handle(&self) -> &str {
        &self.inner.store_handle
    }

    /// Close the fleet (see `FleetInner::shutdown`): the number of running jobs it cancelled.
    pub(crate) fn shutdown(&self) -> usize {
        self.inner.shutdown()
    }

    fn tool_action(
        &self,
        reg: &UniversalHandleRegistry,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, String> {
        self.inner.ensure_open()?;
        if tool_name == "launch_subagent" {
            self.refuse_cycle(&arguments)?;
        }
        let result = async_jobs::dispatch(
            "async_jobs.tool_action",
            &json!({
                "handle": self.inner.store_handle,
                "tool_name": tool_name,
                "arguments": arguments,
                "subagents": *self.inner.subagents.lock(),
            }),
            reg,
        )
        .ok_or("async_jobs.tool_action operation is unavailable")??;
        match result.get("action").and_then(Value::as_str) {
            Some("launch") => self
                .inner
                .start(result.get("job").unwrap_or(&Value::Null))?,
            Some("cancel")
                if result.get("cancel_callback").and_then(Value::as_bool) == Some(true) =>
            {
                let job_id = result
                    .pointer("/job/job_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.inner.cancel_job(job_id).map_err(|error| {
                    format!(
                        "job '{job_id}' is cancelled, but the host could not be told to stop its \
                         handler: {error}"
                    )
                })?;
            }
            _ => {}
        }
        Ok(result)
    }

    /// Refuse to launch an agent that is already running in the launching run's chain, before a job
    /// exists (code `subagent_cycle`, as for a host subagent). The depth limit is checked by the
    /// nested run that receives the job's `delegation`, whose own `max_depth` takes precedence.
    fn refuse_cycle(&self, arguments: &Value) -> Result<(), String> {
        let Some(parent) = current_delegation() else {
            return Ok(());
        };
        let name = arguments
            .get("subagent_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !self
            .inner
            .subagents
            .lock()
            .iter()
            .any(|known| known == name)
        {
            return Ok(());
        }
        let guard = check_recursion_guard(name, parent.depth, &parent.chain, i64::MAX);
        match delegation_refusal(&guard, parent.max_depth, name) {
            Some(refusal) => Err(super::delegation_refusal_error(&refusal)),
            None => Ok(()),
        }
    }

    /// Wait until no job thread is running. `false` means the timeout elapsed first; an error, that
    /// the call was cancelled while it waited (the jobs keep running).
    fn drain(&self, timeout: Duration, cancel: Option<CancellationToken>) -> Result<bool, String> {
        /// How often a waiting drain looks at its call's token.
        const CANCEL_CHECK: Duration = Duration::from_millis(20);
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.state.lock();
        while !state.running.is_empty() {
            super::test_pause::at("async_fleet.drain.wait", &self.inner.store_handle);
            if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err("StreamCancelled: execution cancelled".into());
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            // Without a token nothing but a job's end or the deadline can end the wait.
            let next = match cancel {
                Some(_) => deadline.min(now + CANCEL_CHECK),
                None => deadline,
            };
            self.inner.idle.wait_until(&mut state, next);
        }
        Ok(true)
    }
}

/// A name a fleet may serve: not blank, and none of Rust's own, under which the host is called for something else
/// (`__ish_cancel` asks it to stop a job).
fn check_subagent_name(name: &str) -> Result<(), String> {
    AsyncJobStore::validate_subagent_name(name).map_err(super::invalid_argument)?;
    let reserved = super::RESERVED_TOOL_PREFIX;
    if name.starts_with(reserved) {
        return Err(super::invalid_argument(format!(
            "Tool names beginning '{reserved}' are reserved for Rust-defined invocations: {name}"
        )));
    }
    Ok(())
}

/// Open a fleet: validate the subagent names, register the job store and the fleet, and return
/// `{"handle", "store_handle"}`. `on_close` runs once when the fleet is closed, after its job
/// threads are joined. On an error nothing is registered and `on_close` is dropped uncalled.
pub(crate) fn open_fleet(
    reg: &UniversalHandleRegistry,
    options: &Value,
    host: Arc<dyn HostCall + Send>,
    on_close: Box<dyn FnOnce() + Send>,
) -> Result<Value, String> {
    let mut seen = HashSet::new();
    let mut subagents = Vec::new();
    match options.get("subagents") {
        None | Some(Value::Null) => {}
        Some(Value::Array(names)) => {
            for name in names {
                let name = name.as_str().ok_or_else(|| {
                    crate::ffi::invalid_type("subagents must be an array of strings")
                })?;
                check_subagent_name(name)?;
                if !seen.insert(name.to_owned()) {
                    return Err(super::host_dispatch::duplicate_name(name));
                }
                subagents.push(name.to_owned());
            }
        }
        Some(_) => {
            return Err(crate::ffi::invalid_type(
                "subagents must be an array of strings",
            ))
        }
    }
    // Unset keeps Rust's defaults: unbounded concurrency, SQLite synchronous FULL.
    let max_concurrency = super::overrides::positive_usize(options, "max_concurrency")?;
    let synchronous = super::overrides::sqlite_synchronous(options, "sqlite_synchronous")?;
    let store = match options.get("db_path") {
        None | Some(Value::Null) => AsyncJobStore::new(),
        Some(Value::String(path)) => {
            AsyncJobStore::open_sqlite_with_synchronous(path, synchronous)?
        }
        Some(_) => return Err(crate::ffi::invalid_type("db_path must be a string")),
    };
    let store_handle = next_handle("async_jobs");
    let handle = next_handle("async_fleet");
    let fleet = AsyncFleet {
        inner: Arc::new(FleetInner {
            store: store.clone(),
            store_handle: store_handle.clone(),
            subagents: Mutex::new(subagents),
            host,
            on_close: Mutex::new(Some(on_close)),
            state: Mutex::new(FleetState {
                closed: false,
                running: HashMap::new(),
                active: 0,
                threads: Vec::new(),
                pending_cancels: 0,
                closed_with: None,
                closing_with: None,
            }),
            idle: Condvar::new(),
            cancels_done: Condvar::new(),
            close_done: Condvar::new(),
            max_concurrency,
            slots: Condvar::new(),
            _pins: super::handles::Pins::of(options),
            usages: Mutex::new(HashMap::new()),
        }),
    };
    let warnings = json!(store.warnings());
    reg.async_jobs.insert(store_handle.clone(), store);
    reg.async_fleets.insert(handle.clone(), Arc::new(fleet));
    Ok(json!({
        "handle": handle, "store_handle": store_handle, "max_concurrency": max_concurrency,
        "warnings": warnings,
    }))
}

/// `handle.release` of a fleet (its SDK object was collected: a finalizer, Cleaner or destructor runs
/// this): forget the handle and its job store and close the fleet without waiting for its handlers
/// ([`FleetInner::close_in_background`]), so a finalizer thread never blocks on a handler. The number of
/// running jobs the close cancelled; `None` when the handle is not an open fleet.
pub(super) fn release_fleet(reg: &UniversalHandleRegistry, handle: &str) -> Option<usize> {
    let (_, fleet) = reg.async_fleets.remove(handle)?;
    reg.async_jobs.remove(fleet.store_handle());
    super::uses::forget(handle);
    Some(fleet.inner.close_in_background())
}

/// `handle.close` and `async_fleet.close`: cancel the fleet's running jobs, wait until every handler has
/// returned (a handler that closes its own fleet is not waited for), call `on_close` and release the job
/// store. The number of running jobs it cancelled; `None` when the handle is not an open fleet (unknown,
/// or whose close has finished). The handle stays registered until the close is over, so a second close
/// that arrives meanwhile waits for it and answers the same.
pub(super) fn close_fleet(reg: &UniversalHandleRegistry, handle: &str) -> Option<usize> {
    let fleet = reg.async_fleets.get(handle)?.value().clone();
    let cancelled = fleet.shutdown();
    reg.async_fleets.remove(handle);
    reg.async_jobs.remove(fleet.store_handle());
    super::uses::forget(handle);
    Some(cancelled)
}

fn fleet(reg: &UniversalHandleRegistry, args: &Value) -> Result<Arc<AsyncFleet>, String> {
    let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
    reg.async_fleets
        .get(handle)
        .map(|entry| entry.value().clone())
        .ok_or_else(|| crate::ffi::invalid_argument(INVALID_HANDLE))
}

fn required_str<'a>(args: &'a Value, field: &str, op: &str) -> Result<&'a str, String> {
    args.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| crate::ffi::invalid_argument(format!("{op} requires {field}")))
}

/// The arguments of a fleet tool call: the `arguments` object when present, otherwise every
/// top-level field other than `handle` and `tool_name`. The second form is what the agent loop
/// sends when it runs a fleet tool descriptor as a Rust operation tool.
fn tool_arguments(args: &Value) -> Result<Value, String> {
    match args.get("arguments") {
        Some(Value::Object(_)) => Ok(args["arguments"].clone()),
        Some(Value::Null) | None => {
            let mut rest = args.as_object().cloned().unwrap_or_default();
            rest.remove("handle");
            rest.remove("tool_name");
            Ok(Value::Object(rest))
        }
        Some(_) => Err(crate::ffi::invalid_type("arguments must be an object")),
    }
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "async_fleet.tool_definitions"
            | "async_fleet.register_subagent"
            | "async_fleet.tool_action"
            | "async_fleet.launch"
            | "async_fleet.cancel"
            | "async_fleet.get"
            | "async_fleet.list"
            | "async_fleet.drain"
            | "async_fleet.close"
    ) {
        return None;
    }
    Some((|| match op {
        "async_fleet.tool_definitions" => {
            fleet(reg, args)?;
            let handle_name = args["handle"].clone();
            let mut tools = async_jobs::dispatch("async_job.tool_definitions", &json!({}), reg)
                .ok_or("async_job.tool_definitions operation is unavailable")??;
            for tool in tools["tools"].as_array_mut().into_iter().flatten() {
                let name = tool["name"].clone();
                tool["operation"] = json!("async_fleet.tool_action");
                tool["base_payload"] = json!({"handle": handle_name, "tool_name": name});
                tool["result_text_field"] = json!("text");
            }
            Ok(tools)
        }
        "async_fleet.register_subagent" => {
            let fleet = fleet(reg, args)?;
            fleet.inner.ensure_open()?;
            let name = required_str(args, "name", op)?;
            check_subagent_name(name)?;
            let mut subagents = fleet.inner.subagents.lock();
            let added = !subagents.iter().any(|known| known == name);
            if added {
                subagents.push(name.to_owned());
            }
            Ok(json!({"registered": added, "subagents": *subagents}))
        }
        "async_fleet.tool_action" => {
            let fleet = fleet(reg, args)?;
            let tool_name = required_str(args, "tool_name", op)?;
            let mut result = fleet.tool_action(reg, tool_name, tool_arguments(args)?)?;
            if let Some(job) = result.get_mut("job").filter(|job| job.is_object()) {
                *job = fleet.inner.with_usage(job.take());
            }
            Ok(result)
        }
        "async_fleet.launch" => {
            let fleet = fleet(reg, args)?;
            let result = fleet.tool_action(
                reg,
                "launch_subagent",
                json!({
                    "subagent_name": required_str(args, "subagent_name", op)?,
                    "prompt": async_jobs::member_text(args, "prompt")?.unwrap_or(""),
                }),
            )?;
            let text = result["text"].clone();
            if result.get("action").and_then(Value::as_str) != Some("launch") {
                return Err(text.as_str().unwrap_or("launch was refused").to_owned());
            }
            Ok(json!({"job": fleet.inner.with_usage(result["job"].clone()), "text": text}))
        }
        "async_fleet.cancel" => {
            let fleet = fleet(reg, args)?;
            fleet.tool_action(
                reg,
                "cancel_subagent",
                json!({"job_id": required_str(args, "job_id", op)?}),
            )
        }
        "async_fleet.get" => {
            let fleet = fleet(reg, args)?;
            let job_id = required_str(args, "job_id", op)?;
            Ok(json!({"job": fleet.inner.with_usage(json!(fleet.inner.store.get(job_id)?))}))
        }
        "async_fleet.list" => {
            let fleet = fleet(reg, args)?;
            let jobs = fleet.inner.store.list()?;
            let jobs: Vec<Value> = jobs
                .into_iter()
                .map(|job| fleet.inner.with_usage(job))
                .collect();
            Ok(json!({"jobs": jobs}))
        }
        "async_fleet.drain" => {
            let fleet = fleet(reg, args)?;
            let seconds = match args.get("timeout_seconds") {
                None | Some(Value::Null) => DEFAULT_DRAIN_SECONDS,
                Some(value) => value
                    .as_f64()
                    .filter(|value| value.is_finite() && *value >= 0.0)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "timeout_seconds must be a non-negative number",
                        )
                    })?,
            };
            let timeout = Duration::from_secs_f64(seconds.min(86_400.0));
            let idle = fleet.drain(timeout, super::call_cancellation())?;
            Ok(json!({"idle": idle, "running": fleet.inner.state.lock().running.len()}))
        }
        "async_fleet.close" => {
            // Idempotent: closing a fleet that is closed or unknown is `closed: false`, not an error.
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            Ok(match close_fleet(reg, handle) {
                Some(cancelled) => json!({"closed": true, "cancelled": cancelled}),
                None => json!({"closed": false, "cancelled": 0}),
            })
        }
        _ => unreachable!("operation name was checked above"),
    })())
}

#[cfg(test)]
mod tests {
    use super::super::log_capture::Warnings;
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    type Answer = Box<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;

    struct Mock {
        calls: Mutex<Vec<(String, Value)>>,
        answer: Answer,
    }

    impl HostCall for Mock {
        fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
            self.calls.lock().push((name.to_owned(), args.clone()));
            (self.answer)(name, args)
        }
    }

    struct Fixture {
        reg: UniversalHandleRegistry,
        handle: String,
        host: Arc<Mock>,
        closed: Arc<AtomicUsize>,
    }

    fn open(
        options: Value,
        answer: impl Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Result<Fixture, String> {
        let reg = UniversalHandleRegistry::default();
        let host = Arc::new(Mock {
            calls: Mutex::new(Vec::new()),
            answer: Box::new(answer),
        });
        let closed = Arc::new(AtomicUsize::new(0));
        let counter = closed.clone();
        let opened = open_fleet(
            &reg,
            &options,
            host.clone(),
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        )?;
        Ok(Fixture {
            handle: opened["handle"].as_str().unwrap().to_owned(),
            reg,
            host,
            closed,
        })
    }

    impl Fixture {
        fn op(&self, op: &str, mut args: Value) -> Result<Value, String> {
            args["handle"] = json!(self.handle);
            dispatch(op, &args, &self.reg).expect("fleet operation")
        }

        fn launch(&self, name: &str, prompt: &str) -> String {
            let result = self
                .op(
                    "async_fleet.tool_action",
                    json!({"tool_name": "launch_subagent", "arguments": {"subagent_name": name, "prompt": prompt}}),
                )
                .unwrap();
            assert_eq!(result["action"], "launch");
            result["job"]["job_id"].as_str().unwrap().to_owned()
        }

        fn drain(&self) {
            let drained = self
                .op("async_fleet.drain", json!({"timeout_seconds": 10}))
                .unwrap();
            assert_eq!(drained["idle"], true, "{drained}");
        }

        fn job(&self, id: &str) -> Value {
            self.op("async_fleet.get", json!({"job_id": id})).unwrap()["job"].clone()
        }

        fn calls(&self) -> Vec<(String, Value)> {
            self.host.calls.lock().clone()
        }

        /// Wait until the host handler of the job was called.
        fn wait_started(&self, id: &str) {
            for _ in 0..2000 {
                if self
                    .calls()
                    .iter()
                    .any(|(name, args)| name != CANCEL_HANDLER && args["job_id"] == id)
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("the handler of {id} never started");
        }
    }

    fn echo(name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "worker" => Ok(json!(format!("did {}", args["prompt"].as_str().unwrap()))),
            "broken" => Err("worker exploded".into()),
            "wrong_type" => Ok(json!({"not": "a string"})),
            "panics" => panic!("boom"),
            other => Err(format!("unexpected handler {other}")),
        }
    }

    fn all_subagents() -> Value {
        json!({"subagents": ["worker", "broken", "wrong_type", "panics"]})
    }

    #[test]
    fn a_reserved_name_is_no_subagents() {
        for name in [super::CANCEL_HANDLER, "__ish_model"] {
            let refused = open(json!({"subagents": ["a", name]}), echo).err().unwrap();
            assert!(
                refused.contains("are reserved for Rust-defined invocations"),
                "{refused}"
            );
            assert!(refused.contains(name), "{refused}");
        }
        let fixture = open(json!({"subagents": ["a"]}), echo).unwrap();
        let refused = super::dispatch(
            "async_fleet.register_subagent",
            &json!({"handle": fixture.handle, "name": super::CANCEL_HANDLER}),
            &fixture.reg,
        )
        .unwrap()
        .unwrap_err();
        assert!(
            refused.contains("are reserved for Rust-defined invocations"),
            "{refused}"
        );
    }

    #[test]
    fn open_validates_names_refuses_a_duplicate_and_registers_handles() {
        assert_eq!(
            open(json!({"subagents": ["a", "b", "a"]}), echo)
                .err()
                .unwrap(),
            "Duplicate tool name: a"
        );
        let fixture = open(json!({"subagents": ["a", "b"]}), echo).unwrap();
        assert!(fixture.handle.starts_with("async_fleet_"));
        assert_eq!(fixture.reg.async_fleets.len(), 1);
        let store_handle = fixture
            .reg
            .async_fleets
            .get(&fixture.handle)
            .unwrap()
            .store_handle()
            .to_owned();
        assert!(fixture.reg.async_jobs.contains_key(&store_handle));
        let tools = fixture
            .reg
            .async_fleets
            .get(&fixture.handle)
            .unwrap()
            .inner
            .subagents
            .lock()
            .clone();
        assert_eq!(tools, ["a", "b"]);
        assert!(open(json!({"subagents": [" "]}), echo)
            .err()
            .unwrap()
            .contains("must not be blank"));
        assert!(open(json!({"subagents": [1]}), echo).is_err());
        assert!(open(json!({"subagents": "a"}), echo).is_err());
        assert!(open(json!({"db_path": 3}), echo).is_err());
    }

    #[test]
    fn register_subagent_adds_a_name_to_a_running_fleet() {
        let fixture = open(json!({"subagents": ["broken"]}), echo).unwrap();
        let refused = fixture
            .op(
                "async_fleet.tool_action",
                json!({"tool_name": "launch_subagent", "arguments": {"subagent_name": "worker", "prompt": "x"}}),
            )
            .unwrap();
        assert_ne!(refused["action"], "launch", "{refused}");
        let added = fixture
            .op("async_fleet.register_subagent", json!({"name": "worker"}))
            .unwrap();
        assert_eq!(
            added,
            json!({"registered": true, "subagents": ["broken", "worker"]})
        );
        let again = fixture
            .op("async_fleet.register_subagent", json!({"name": "worker"}))
            .unwrap();
        assert_eq!(again["registered"], false);
        assert!(fixture
            .op("async_fleet.register_subagent", json!({"name": " "}))
            .unwrap_err()
            .contains("must not be blank"));
        assert!(fixture
            .op("async_fleet.register_subagent", json!({}))
            .unwrap_err()
            .contains("requires name"));
        let id = fixture.launch("worker", "late");
        fixture.drain();
        assert_eq!(fixture.job(&id)["status"], "completed");
        fixture.op("async_fleet.close", json!({})).unwrap();
        assert_eq!(
            dispatch(
                "async_fleet.register_subagent",
                &json!({"handle": fixture.handle, "name": "x"}),
                &fixture.reg
            )
            .unwrap()
            .unwrap_err(),
            crate::ffi::invalid_argument(INVALID_HANDLE)
        );
    }

    #[test]
    fn a_failed_open_registers_nothing_and_never_calls_on_close() {
        let reg = UniversalHandleRegistry::default();
        let host = Arc::new(Mock {
            calls: Mutex::new(Vec::new()),
            answer: Box::new(echo),
        });
        let closed = Arc::new(AtomicUsize::new(0));
        let counter = closed.clone();
        let result = open_fleet(
            &reg,
            &json!({"subagents": [""]}),
            host,
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        assert!(result.is_err());
        assert!(reg.async_fleets.is_empty() && reg.async_jobs.is_empty());
        assert_eq!(closed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn tool_definitions_run_as_rust_operations_on_the_fleet() {
        let fixture = open(all_subagents(), echo).unwrap();
        let tools = fixture
            .op("async_fleet.tool_definitions", json!({}))
            .unwrap();
        let tools = tools["tools"].as_array().unwrap();
        let names: Vec<_> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "launch_subagent",
                "check_subagent",
                "update_subagent",
                "cancel_subagent",
                "list_subagents",
                "reconcile_subagent"
            ]
        );
        for tool in tools {
            assert_eq!(tool["operation"], "async_fleet.tool_action");
            assert_eq!(tool["result_text_field"], "text");
            assert_eq!(tool["base_payload"]["handle"], fixture.handle.as_str());
            assert_eq!(tool["base_payload"]["tool_name"], tool["name"]);
        }
        assert!(dispatch(
            "async_fleet.tool_definitions",
            &json!({"handle": "nope"}),
            &fixture.reg
        )
        .unwrap()
        .is_err());
    }

    #[test]
    fn the_agent_loop_form_with_top_level_arguments_launches_a_job() {
        let fixture = open(all_subagents(), echo).unwrap();
        let result = fixture
            .op(
                "async_fleet.tool_action",
                json!({"tool_name": "launch_subagent", "subagent_name": "worker", "prompt": "top"}),
            )
            .unwrap();
        assert_eq!(result["action"], "launch");
        fixture.drain();
        let job = fixture.job(result["job"]["job_id"].as_str().unwrap());
        assert_eq!(job["status"], "completed");
        assert_eq!(job["result"], "did top");
        assert!(fixture
            .op(
                "async_fleet.tool_action",
                json!({"tool_name": "launch_subagent", "arguments": 3}),
            )
            .is_err());
    }

    #[test]
    fn a_launched_job_runs_on_a_rust_thread_and_completes() {
        let fixture = open(all_subagents(), echo).unwrap();
        let id = fixture.launch("worker", "build it");
        fixture.drain();
        let job = fixture.job(&id);
        assert_eq!(job["status"], "completed");
        assert_eq!(job["result"], "did build it");
        // The job's delegation carries its usage scope, an opaque id (usage_scope_tests covers it).
        let mut calls = fixture.calls();
        let scope = calls[0].1["delegation"]
            .as_object_mut()
            .and_then(|delegation| delegation.remove("usage_scope"));
        assert!(scope.is_some_and(|id| id.as_str().is_some_and(|id| id.starts_with("us_"))));
        assert_eq!(
            calls,
            [(
                "worker".to_string(),
                json!({"job_id": id, "prompt": "build it",
                       "delegation": {"depth": 0, "max_depth": 3, "chain": []}})
            )]
        );
        let checked = fixture
            .op(
                "async_fleet.tool_action",
                json!({"tool_name": "check_subagent", "arguments": {"job_id": id}}),
            )
            .unwrap();
        assert!(checked["text"].as_str().unwrap().contains("COMPLETED"));
        assert_eq!(
            fixture.op("async_fleet.list", json!({})).unwrap()["jobs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn a_failing_handler_fails_the_job_with_its_error_text() {
        let fixture = open(all_subagents(), echo).unwrap();
        let id = fixture.launch("broken", "x");
        fixture.drain();
        let job = fixture.job(&id);
        assert_eq!(job["status"], "failed");
        assert_eq!(job["error"], "worker exploded");
    }

    #[test]
    fn a_non_string_handler_result_fails_the_job() {
        let fixture = open(all_subagents(), echo).unwrap();
        let id = fixture.launch("wrong_type", "x");
        fixture.drain();
        let job = fixture.job(&id);
        assert_eq!(job["status"], "failed");
        assert!(job["error"]
            .as_str()
            .unwrap()
            .contains("must return a string"));
    }

    #[test]
    fn a_panicking_handler_fails_the_job_and_leaves_the_fleet_usable() {
        let fixture = open(all_subagents(), echo).unwrap();
        let id = fixture.launch("panics", "x");
        fixture.drain();
        let job = fixture.job(&id);
        assert_eq!(job["status"], "failed");
        assert_eq!(job["error"], "subagent callback panicked");
        let again = fixture.launch("worker", "still alive");
        fixture.drain();
        assert_eq!(fixture.job(&again)["status"], "completed");
    }

    #[test]
    fn an_unknown_subagent_is_refused_without_a_job_or_a_host_call() {
        let fixture = open(all_subagents(), echo).unwrap();
        let refused = fixture
            .op(
                "async_fleet.tool_action",
                json!({"tool_name": "launch_subagent", "arguments": {"subagent_name": "ghost", "prompt": "x"}}),
            )
            .unwrap();
        assert_eq!(refused["action"], "respond");
        assert!(refused["text"].as_str().unwrap().contains("ghost"));
        let direct = fixture
            .op(
                "async_fleet.launch",
                json!({"subagent_name": "ghost", "prompt": "x"}),
            )
            .unwrap_err();
        assert!(direct.contains("ghost"), "{direct}");
        assert!(fixture
            .op("async_fleet.launch", json!({"prompt": "x"}))
            .is_err());
        assert!(fixture.calls().is_empty());
        assert!(fixture.op("async_fleet.list", json!({})).unwrap()["jobs"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn direct_launch_returns_the_job_and_runs_it() {
        let fixture = open(all_subagents(), echo).unwrap();
        let launched = fixture
            .op(
                "async_fleet.launch",
                json!({"subagent_name": "worker", "prompt": "direct"}),
            )
            .unwrap();
        assert_eq!(launched["job"]["status"], "running");
        assert!(launched["text"].as_str().unwrap().contains("worker"));
        fixture.drain();
        assert_eq!(
            fixture.job(launched["job"]["job_id"].as_str().unwrap())["result"],
            "did direct"
        );
    }

    /// Blocks every job until its cancel request arrives, then fails the way a cancelled host
    /// context does.
    fn blocking_fleet() -> Fixture {
        let release: Arc<Mutex<HashSet<String>>> = Arc::default();
        let released = release.clone();
        open(json!({"subagents": ["slow"]}), move |name, args| {
            let id = args["job_id"].as_str().unwrap_or("").to_owned();
            if name == CANCEL_HANDLER {
                released.lock().insert(id);
                return Ok(json!(null));
            }
            for _ in 0..2000 {
                if release.lock().contains(&id) {
                    return Err("context canceled".into());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(json!("finished without cancel"))
        })
        .unwrap()
    }

    #[test]
    fn cancel_marks_the_job_cancelled_and_signals_the_host_handler() {
        let fixture = blocking_fleet();
        let id = fixture.launch("slow", "long");
        fixture.wait_started(&id);
        let cancelled = fixture
            .op("async_fleet.cancel", json!({"job_id": id}))
            .unwrap();
        assert_eq!(cancelled["action"], "cancel");
        assert_eq!(cancelled["cancel_callback"], true);
        assert_eq!(cancelled["job"]["status"], "cancelled");
        fixture.drain();
        let job = fixture.job(&id);
        assert_eq!(job["status"], "cancelled", "{job}");
        assert!(
            job["error"].is_null(),
            "a cancelled handler is not a failure: {job}"
        );
        let cancels: Vec<_> = fixture
            .calls()
            .into_iter()
            .filter(|(name, _)| name == CANCEL_HANDLER)
            .collect();
        assert_eq!(
            cancels,
            [(CANCEL_HANDLER.to_string(), json!({"job_id": id}))]
        );
    }

    #[test]
    fn a_job_cancelled_before_its_handler_starts_never_reaches_the_host() {
        let fixture = open(
            json!({"subagents": ["slow"], "max_concurrency": 1}),
            |name, args| {
                if name == CANCEL_HANDLER {
                    return Ok(json!(null));
                }
                std::thread::sleep(Duration::from_millis(200));
                Ok(args["prompt"].clone())
            },
        )
        .unwrap();
        let first = fixture.launch("slow", "a");
        fixture.wait_started(&first);
        let queued = fixture.launch("slow", "b");
        fixture
            .op("async_fleet.cancel", json!({"job_id": queued}))
            .unwrap();
        fixture.drain();
        assert_eq!(fixture.job(&first)["status"], "completed");
        assert_eq!(fixture.job(&queued)["status"], "cancelled");
        assert!(fixture
            .calls()
            .iter()
            .all(|(_, args)| args["job_id"] != queued));
    }

    #[test]
    fn a_cancel_that_races_the_start_of_a_job_never_lets_its_handler_run_untold() {
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        let fixture = open(
            json!({"subagents": ["slow"], "max_concurrency": 1}),
            move |name, args| {
                if name != CANCEL_HANDLER && args["prompt"] == "first" {
                    let _ = held.lock().recv_timeout(Duration::from_secs(20));
                }
                Ok(json!("done"))
            },
        )
        .unwrap();
        let first = fixture.launch("slow", "first");
        fixture.wait_started(&first);
        let queued = fixture.launch("slow", "queued");
        let fleet = fleet(&fixture.reg, &json!({"handle": fixture.handle})).unwrap();
        let store = fleet.store_handle().to_owned();
        // While the cancel is between deciding that the host has nothing to stop and its end, the queued job
        // gets the handler slot and runs as far as it goes.
        let (inner, job) = (fleet.inner.clone(), queued.clone());
        let release = Mutex::new(release);
        super::super::test_pause::set("async_fleet.cancel.untold", &store, move || {
            let _ = release.lock().send(());
            let deadline = Instant::now() + Duration::from_secs(10);
            while inner.state.lock().running.contains_key(&job) {
                assert!(Instant::now() < deadline, "the queued job never ended");
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        fixture
            .op("async_fleet.cancel", json!({"job_id": queued}))
            .unwrap();
        super::super::test_pause::clear(&store);
        fixture.drain();
        assert_eq!(fixture.job(&queued)["status"], "cancelled");
        let calls = fixture.calls();
        assert!(
            calls.iter().all(|(_, args)| args["job_id"] != queued),
            "{calls:?}"
        );
    }

    #[test]
    fn max_concurrency_bounds_the_handlers_running_at_once() {
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (now, high) = (running.clone(), peak.clone());
        let fixture = open(
            json!({"subagents": ["pair"], "max_concurrency": 2}),
            move |_, args| {
                let current = now.fetch_add(1, Ordering::SeqCst) + 1;
                high.fetch_max(current, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(30));
                now.fetch_sub(1, Ordering::SeqCst);
                Ok(args["prompt"].clone())
            },
        )
        .unwrap();
        let ids: Vec<_> = (0..6)
            .map(|n| fixture.launch("pair", &format!("p{n}")))
            .collect();
        fixture.drain();
        assert!(peak.load(Ordering::SeqCst) <= 2, "{peak:?}");
        for id in &ids {
            assert_eq!(fixture.job(id)["status"], "completed");
        }
        for bad in [json!(0), json!(-1), json!("2")] {
            let refused = open(json!({"subagents": ["pair"], "max_concurrency": bad}), echo)
                .err()
                .expect("an invalid max_concurrency is refused");
            assert!(refused.starts_with("ISH_INVALID_ARGUMENT:"), "{refused}");
        }
    }

    #[test]
    fn cancelling_a_finished_missing_or_unknown_job_does_not_signal_the_host() {
        let fixture = open(all_subagents(), echo).unwrap();
        let id = fixture.launch("worker", "x");
        fixture.drain();
        // The Rust store refuses to cancel a job that is no longer running (as it always has).
        let finished = fixture
            .op("async_fleet.cancel", json!({"job_id": id}))
            .unwrap_err();
        assert!(finished.contains("is not running"), "{finished}");
        assert_eq!(fixture.job(&id)["status"], "completed");
        let missing = fixture
            .op("async_fleet.cancel", json!({"job_id": "job-missing"}))
            .unwrap();
        assert!(missing["text"].as_str().unwrap().contains("No job found"));
        assert!(fixture
            .calls()
            .iter()
            .all(|(name, _)| name != CANCEL_HANDLER));
        assert!(fixture.op("async_fleet.cancel", json!({})).is_err());
    }

    #[test]
    fn a_cancel_the_host_cannot_deliver_yet_is_retried_until_its_handler_runs() {
        // The host answers false until its handler for the job is "registered"; Rust keeps asking.
        let started: Arc<Mutex<HashSet<String>>> = Arc::default();
        let cancelled: Arc<Mutex<HashSet<String>>> = Arc::default();
        let (seen_started, seen_cancelled) = (started.clone(), cancelled.clone());
        let fixture = open(json!({"subagents": ["late"]}), move |name, args| {
            let id = args["job_id"].as_str().unwrap_or("").to_owned();
            if name == CANCEL_HANDLER {
                if !seen_started.lock().contains(&id) {
                    return Ok(json!(false));
                }
                seen_cancelled.lock().insert(id);
                return Ok(json!(true));
            }
            // The handler "registers" only after a delay, so the first cancels find nothing.
            std::thread::sleep(Duration::from_millis(30));
            seen_started.lock().insert(id.clone());
            for _ in 0..2000 {
                if seen_cancelled.lock().contains(&id) {
                    return Err("context canceled".into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(json!("finished without cancel"))
        })
        .unwrap();
        let id = fixture.launch("late", "x");
        // Rust called the handler, which has not "registered" on the host side yet.
        fixture.wait_started(&id);
        fixture
            .op("async_fleet.cancel", json!({"job_id": id}))
            .unwrap();
        fixture.drain();
        assert_eq!(fixture.job(&id)["status"], "cancelled");
        assert!(cancelled.lock().contains(&id));
        let attempts = fixture
            .calls()
            .iter()
            .filter(|(name, _)| name == CANCEL_HANDLER)
            .count();
        assert!(attempts > 1, "the undelivered cancel was retried");
        assert!(started.lock().contains(&id));
    }

    /// A fleet whose job runs until the sender is told or `__ish_cancel` reaches `cancel`.
    fn released_fleet(
        options: Value,
        cancel: impl Fn() -> Result<Value, String> + Send + Sync + 'static,
    ) -> (Fixture, mpsc::Sender<()>) {
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        let told = release.clone();
        let told = Mutex::new(told);
        let fixture = open(options, move |name, _| {
            if name == CANCEL_HANDLER {
                let answer = cancel();
                if answer.is_ok() {
                    let _ = told.lock().send(());
                }
                return answer;
            }
            let _ = held.lock().recv_timeout(Duration::from_secs(10));
            Err("context canceled".into())
        })
        .unwrap();
        (fixture, release)
    }

    #[test]
    fn a_cancel_that_no_thread_can_send_is_the_error_of_the_cancel_call() {
        let (fixture, release) = released_fleet(json!({"subagents": ["slow"]}), || Ok(json!(null)));
        let id = fixture.launch("slow", "x");
        fixture.wait_started(&id);
        let refused = super::super::test_pause::refuse_threads(CANCEL_THREAD);
        let error = fixture
            .op("async_fleet.cancel", json!({"job_id": id}))
            .unwrap_err();
        drop(refused);
        assert!(error.contains("could not be told"), "{error}");
        assert!(error.contains("failed to start"), "{error}");
        release.send(()).unwrap();
        fixture.drain();
        assert_eq!(fixture.job(&id)["status"], "cancelled");
    }

    #[test]
    fn a_failing_or_panicking_cancel_handler_is_the_error_of_the_cancel_call() {
        type Cancel = fn() -> Result<Value, String>;
        let cases: [(Cancel, &str); 2] = [
            (|| Err("cannot stop it".into()), "cannot stop it"),
            (|| panic!("boom"), "thread panicked"),
        ];
        for (cancel, said) in cases {
            let (fixture, release) = released_fleet(json!({"subagents": ["slow"]}), cancel);
            let id = fixture.launch("slow", "x");
            fixture.wait_started(&id);
            let error = fixture
                .op("async_fleet.cancel", json!({"job_id": id}))
                .unwrap_err();
            assert!(error.contains(said), "{error}");
            release.send(()).unwrap();
            fixture.drain();
            assert_eq!(fixture.job(&id)["status"], "cancelled");
        }
    }

    #[test]
    fn a_close_that_cannot_start_the_cancel_thread_tries_again_until_the_host_is_told() {
        let (fixture, _release) =
            released_fleet(json!({"subagents": ["slow"]}), || Ok(json!(null)));
        let id = fixture.launch("slow", "x");
        fixture.wait_started(&id);
        let store = handle_of(&fixture).store_handle().to_owned();
        let refused = Mutex::new(Some(super::super::test_pause::refuse_threads(
            CANCEL_THREAD,
        )));
        super::super::test_pause::set("async_fleet.close.unsent", &store, move || {
            refused.lock().take();
        });
        fixture.op("async_fleet.close", json!({})).unwrap();
        super::super::test_pause::clear(&store);
        let calls = fixture.calls();
        assert!(
            calls.iter().any(|(name, _)| name == CANCEL_HANDLER),
            "{calls:?}"
        );
    }

    #[test]
    fn a_job_thread_that_cannot_start_fails_the_job_or_else_the_launch() {
        let dir = std::env::temp_dir().join(format!("ish-fleet-{}", next_handle("t")));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("jobs.db");
        let fixture = open(
            json!({"subagents": ["worker"], "db_path": path.to_str().unwrap()}),
            echo,
        )
        .unwrap();
        let _refused = super::super::test_pause::refuse_threads("ish-async-subagent");
        let id = fixture.launch("worker", "x");
        let job = fixture.job(&id);
        assert_eq!(job["status"], "failed", "{job}");
        assert!(
            job["error"].as_str().unwrap().contains("failed to start"),
            "{job}"
        );
        let fleet = fixture.reg.async_fleets.get(&fixture.handle).unwrap();
        assert!(fleet.inner.usages.lock()[&id].has_ended());
        // A store that takes new jobs but no update: the failure cannot be recorded.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER no_update BEFORE UPDATE ON ish_async_jobs
                 BEGIN SELECT RAISE(ABORT, 'no room left'); END",
            )
            .unwrap();
        let error = fixture
            .op(
                "async_fleet.launch",
                json!({"subagent_name": "worker", "prompt": "y"}),
            )
            .unwrap_err();
        assert!(error.contains("failed to start"), "{error}");
        assert!(error.contains("no room left"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_close_logs_a_cancel_handler_that_fails() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = (Mutex::new(release_tx), Mutex::new(release_rx));
        let fixture = open(json!({"subagents": ["worker"]}), move |name, _| {
            if name == CANCEL_HANDLER {
                let _ = release_tx.lock().send(());
                return Err("the host lost the job".into());
            }
            release_rx
                .lock()
                .recv_timeout(Duration::from_secs(10))
                .map_err(|error| error.to_string())?;
            Ok(json!("done"))
        })
        .unwrap();
        let id = fixture.launch("worker", "x");
        fixture.wait_started(&id);
        let log = Warnings::default();
        let _log = tracing::subscriber::set_default(log.clone());
        assert_eq!(close_fleet(&fixture.reg, &fixture.handle), Some(1));
        let fields = log.fields();
        assert!(fields.iter().any(|field| field.contains(&id)), "{fields:?}");
        assert!(
            fields
                .iter()
                .any(|field| field.contains("the host lost the job")),
            "{fields:?}"
        );
    }

    /// A store that takes new jobs but no update.
    fn refuse_updates(path: &std::path::Path) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER no_update BEFORE UPDATE ON ish_async_jobs
                 BEGIN SELECT RAISE(ABORT, 'no room left'); END",
            )
            .unwrap();
    }

    #[test]
    fn an_outcome_the_store_cannot_take_is_logged_or_returned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.db");
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = (Mutex::new(release_tx), Mutex::new(release_rx));
        let fixture = open(
            json!({"subagents": ["worker"], "db_path": path.to_str().unwrap()}),
            move |name, _| {
                if name == CANCEL_HANDLER {
                    let _ = release_tx.lock().send(());
                    return Ok(json!(null));
                }
                release_rx
                    .lock()
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|error| error.to_string())?;
                Ok(json!("done"))
            },
        )
        .unwrap();
        let log = Warnings::default();
        let _log = tracing::subscriber::set_default(log.clone());
        let id = fixture.launch("worker", "x");
        fixture.wait_started(&id);
        let inner = fixture
            .reg
            .async_fleets
            .get(&fixture.handle)
            .unwrap()
            .inner
            .clone();
        let late = inner.store.create("worker", "late").unwrap();
        refuse_updates(&path);
        assert_eq!(close_fleet(&fixture.reg, &fixture.handle), Some(1));
        // Once by the close and once by the job's thread.
        let told = log
            .fields()
            .iter()
            .filter(|field| field.contains("no room left"))
            .count();
        assert_eq!(told, 2, "{:?}", log.fields());
        // A job that reaches `start` after the close: the launch gets both.
        let error = inner.start(&late).unwrap_err();
        assert!(error.contains(CLOSED_ERROR), "{error}");
        assert!(error.contains("no room left"), "{error}");
    }

    #[test]
    fn a_handler_that_succeeds_after_a_cancel_does_not_resurrect_the_job() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let succeeded = Arc::new(AtomicBool::new(false));
        let returning = succeeded.clone();
        let fixture = open(json!({"subagents": ["stubborn"]}), move |name, _| {
            if name == CANCEL_HANDLER {
                return Ok(json!(null));
            }
            release_rx
                .lock()
                .recv_timeout(Duration::from_secs(10))
                .map_err(|error| error.to_string())?;
            returning.store(true, Ordering::SeqCst);
            Ok(json!("late result"))
        })
        .unwrap();
        let id = fixture.launch("stubborn", "x");
        // Cancelled before the handler was called, the job would never have a result to resurrect it.
        fixture.wait_started(&id);
        fixture
            .op("async_fleet.cancel", json!({"job_id": id}))
            .unwrap();
        release_tx.send(()).unwrap();
        fixture.drain();
        assert!(succeeded.load(Ordering::SeqCst), "the handler succeeded");
        let job = fixture.job(&id);
        assert_eq!(job["status"], "cancelled", "{job}");
        assert_ne!(job["result"], "late result");
    }

    #[test]
    fn jobs_run_concurrently_on_separate_threads() {
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let wait = barrier.clone();
        let fixture = open(json!({"subagents": ["pair"]}), move |_, args| {
            // Three handlers can only pass the barrier if they run at the same time.
            wait.wait();
            Ok(json!(args["prompt"].as_str().unwrap().to_owned()))
        })
        .unwrap();
        let ids: Vec<_> = (0..3)
            .map(|n| fixture.launch("pair", &format!("p{n}")))
            .collect();
        fixture.drain();
        for (n, id) in ids.iter().enumerate() {
            assert_eq!(fixture.job(id)["result"], format!("p{n}"));
        }
    }

    #[test]
    fn closing_an_idle_fleet_cancels_nothing_and_a_second_close_is_not_an_error() {
        let fixture = open(json!({"subagents": ["worker"]}), echo).unwrap();
        let id = fixture.launch("worker", "x");
        fixture.drain();
        assert_eq!(fixture.job(&id)["result"], "did x");
        assert_eq!(
            fixture.op("async_fleet.close", json!({})).unwrap(),
            json!({"closed": true, "cancelled": 0})
        );
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 1);
        assert_eq!(
            fixture.op("async_fleet.close", json!({})).unwrap(),
            json!({"closed": false, "cancelled": 0})
        );
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn close_cancels_running_jobs_joins_them_and_calls_on_close_once() {
        let fixture = blocking_fleet();
        let first = fixture.launch("slow", "a");
        let second = fixture.launch("slow", "b");
        fixture.wait_started(&first);
        fixture.wait_started(&second);
        assert_eq!(
            fixture.op("async_fleet.close", json!({})).unwrap(),
            json!({"closed": true, "cancelled": 2})
        );
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 1);
        assert!(fixture.reg.async_fleets.is_empty());
        assert!(fixture.reg.async_jobs.is_empty());
        let cancels = fixture
            .calls()
            .iter()
            .filter(|(name, _)| name == CANCEL_HANDLER)
            .count();
        assert_eq!(cancels, 2);
        // The handle is gone, so every operation (and a second close) is refused.
        for op in ["async_fleet.get", "async_fleet.list"] {
            assert_eq!(
                fixture.op(op, json!({"job_id": first})).unwrap_err(),
                crate::ffi::invalid_argument(INVALID_HANDLE)
            );
        }
        assert_eq!(
            fixture.op("async_fleet.close", json!({})).unwrap(),
            json!({"closed": false, "cancelled": 0})
        );
        let _ = second;
    }

    #[test]
    fn close_waits_for_a_pending_cancel_helper_before_on_close() {
        // The cancel host call blocks until released; a concurrent close must not call on_close
        // (which frees the host's user data) while that helper is still inside the host.
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let entered_tx = Mutex::new(entered_tx);
        let release: Arc<(Mutex<bool>, Condvar)> = Arc::default();
        let gate = release.clone();
        // The job runs until its cancel reached the host, so the cancel always finds it running.
        let cancel_seen = Arc::new(AtomicBool::new(false));
        let seen = cancel_seen.clone();
        // Cancel only once the job is inside the host: a job cancelled before it starts never
        // calls the host's cancel handler, and the test would wait for a helper that never comes.
        let job_started = Arc::new(AtomicBool::new(false));
        let started = job_started.clone();
        let fixture = open(json!({"subagents": ["slow"]}), move |name, _| {
            if name == CANCEL_HANDLER {
                seen.store(true, Ordering::SeqCst);
                let _ = entered_tx.lock().send(());
                let (flag, cv) = &*gate;
                let mut open = flag.lock();
                while !*open {
                    cv.wait(&mut open);
                }
                return Ok(json!(null));
            }
            started.store(true, Ordering::SeqCst);
            while !seen.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err("context canceled".into())
        })
        .unwrap();
        let id = fixture.launch("slow", "long");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !job_started.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the job reached the host"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let fleet = fixture
            .reg
            .async_fleets
            .get(&fixture.handle)
            .unwrap()
            .clone();
        let canceller = {
            let fleet = fleet.clone();
            let id = id.clone();
            std::thread::spawn(move || fleet.inner.cancel_job(&id).unwrap())
        };
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the cancel helper reached the host");
        let closer = {
            let fleet = fleet.clone();
            std::thread::spawn(move || fleet.shutdown())
        };
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            fixture.closed.load(Ordering::SeqCst),
            0,
            "on_close ran while a cancel helper was still in the host"
        );
        *release.0.lock() = true;
        release.1.notify_all();
        canceller.join().unwrap();
        closer.join().unwrap();
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 1);
    }

    fn handle_of(fixture: &Fixture) -> Arc<AsyncFleet> {
        fleet(&fixture.reg, &json!({"handle": fixture.handle})).unwrap()
    }

    #[test]
    fn closing_another_fleet_from_a_cancel_handler_waits_for_that_fleets_cancel_helpers() {
        // Fleet B: a cancel helper that stays inside the host until released.
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let entered_tx = Mutex::new(entered_tx);
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        let seen = Arc::new(AtomicBool::new(false));
        let cancel_seen = seen.clone();
        let b = open(json!({"subagents": ["slow"]}), move |name, _| {
            if name == CANCEL_HANDLER {
                cancel_seen.store(true, Ordering::SeqCst);
                let _ = entered_tx.lock().send(());
                let _ = held.lock().recv_timeout(Duration::from_secs(20));
                return Ok(json!(null));
            }
            while !cancel_seen.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err("context canceled".into())
        })
        .unwrap();
        let b_job = b.launch("slow", "x");
        b.wait_started(&b_job);
        let b_fleet = handle_of(&b);
        let canceller = {
            let (fleet, job) = (b_fleet.clone(), b_job.clone());
            std::thread::spawn(move || {
                fleet.inner.cancel_job(&job).unwrap();
            })
        };
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        b.drain();
        // Fleet A: its cancel handler closes fleet B.
        let closing = b_fleet.clone();
        let asked = Arc::new(AtomicBool::new(false));
        let a_asked = asked.clone();
        let a = open(json!({"subagents": ["slow"]}), move |name, _| {
            if name == CANCEL_HANDLER {
                closing.shutdown();
                a_asked.store(true, Ordering::SeqCst);
                return Ok(json!(null));
            }
            while !a_asked.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err("context canceled".into())
        })
        .unwrap();
        let a_job = a.launch("slow", "x");
        a.wait_started(&a_job);
        let (waits, waiting) = mpsc::channel::<()>();
        let waits = Mutex::new(waits);
        let store = b_fleet.store_handle().to_owned();
        super::super::test_pause::set("async_fleet.close.cancels", &store, move || {
            let _ = waits.lock().send(());
        });
        let a_fleet = handle_of(&a);
        let closer = std::thread::spawn(move || {
            a_fleet.inner.cancel_job(&a_job).unwrap();
        });
        // Either B's close waits for its helper, or it went on to `on_close`.
        let deadline = Instant::now() + Duration::from_secs(10);
        while waiting.try_recv().is_err() && b.closed.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "B was never closed");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            b.closed.load(Ordering::SeqCst),
            0,
            "on_close ran while a cancel helper was still in the host"
        );
        release.send(()).unwrap();
        canceller.join().unwrap();
        closer.join().unwrap();
        super::super::test_pause::clear(&store);
        assert_eq!(b.closed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_cancel_handler_closing_the_fleet_whose_cancel_handler_started_it_does_not_deadlock() {
        // A's cancel handler closes B, and B's cancel handler closes A.
        let slot: Arc<Mutex<Option<Arc<AsyncFleet>>>> = Arc::default();
        let other = |slot: Arc<Mutex<Option<Arc<AsyncFleet>>>>| {
            let cancelled = Arc::new(AtomicBool::new(false));
            let seen = cancelled.clone();
            open(json!({"subagents": ["slow"]}), move |name, _| {
                if name == CANCEL_HANDLER {
                    seen.store(true, Ordering::SeqCst);
                    let fleet = slot.lock().take();
                    if let Some(fleet) = fleet {
                        fleet.shutdown();
                    }
                    return Ok(json!(null));
                }
                while !seen.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err("context canceled".into())
            })
            .unwrap()
        };
        let back: Arc<Mutex<Option<Arc<AsyncFleet>>>> = Arc::default();
        let a = other(slot.clone());
        let b = other(back.clone());
        *slot.lock() = Some(handle_of(&b));
        *back.lock() = Some(handle_of(&a));
        let b_job = b.launch("slow", "x");
        b.wait_started(&b_job);
        let a_job = a.launch("slow", "x");
        a.wait_started(&a_job);
        let a_fleet = handle_of(&a);
        let (done, finished) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            a_fleet.inner.cancel_job(&a_job).unwrap();
            let _ = done.send(());
        });
        finished
            .recv_timeout(Duration::from_secs(10))
            .expect("the two closes waited for each other");
        wait_closed(&a.closed);
        wait_closed(&b.closed);
    }

    #[test]
    fn a_second_close_while_the_first_is_closing_waits_and_answers_the_same() {
        // The cancel host call blocks, so the first close is still closing when the second arrives.
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let entered_tx = Mutex::new(entered_tx);
        let release: Arc<(Mutex<bool>, Condvar)> = Arc::default();
        let gate = release.clone();
        let cancel_seen = Arc::new(AtomicBool::new(false));
        let seen = cancel_seen.clone();
        let job_started = Arc::new(AtomicBool::new(false));
        let started = job_started.clone();
        let fixture = Arc::new(
            open(json!({"subagents": ["slow"]}), move |name, _| {
                if name == CANCEL_HANDLER {
                    seen.store(true, Ordering::SeqCst);
                    let _ = entered_tx.lock().send(());
                    let (flag, cv) = &*gate;
                    let mut open = flag.lock();
                    while !*open {
                        cv.wait(&mut open);
                    }
                    return Ok(json!(null));
                }
                started.store(true, Ordering::SeqCst);
                while !seen.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err("context canceled".into())
            })
            .unwrap(),
        );
        fixture.launch("slow", "long");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !job_started.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the job reached the host"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let first = {
            let fixture = fixture.clone();
            std::thread::spawn(move || fixture.op("async_fleet.close", json!({})).unwrap())
        };
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the close reached the host");
        let (done_tx, done_rx) = mpsc::channel::<Value>();
        let second = {
            let fixture = fixture.clone();
            std::thread::spawn(move || {
                let _ = done_tx.send(fixture.op("async_fleet.close", json!({})).unwrap());
            })
        };
        assert!(
            done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the second close returned while the first was still closing"
        );
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 0);
        *release.0.lock() = true;
        release.1.notify_all();
        let answer = first.join().unwrap();
        assert_eq!(answer, json!({"closed": true, "cancelled": 1}));
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            answer
        );
        second.join().unwrap();
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 1);
        // Once the close is over the handle is gone.
        assert_eq!(
            fixture.op("async_fleet.close", json!({})).unwrap(),
            json!({"closed": false, "cancelled": 0})
        );
    }

    #[test]
    fn the_job_records_survive_in_the_store_as_cancelled_after_close() {
        let fixture = blocking_fleet();
        let id = fixture.launch("slow", "a");
        let fleet = fixture
            .reg
            .async_fleets
            .get(&fixture.handle)
            .unwrap()
            .clone();
        let store = fleet.inner.store.clone();
        fleet.shutdown();
        assert_eq!(store.get(&id).unwrap().unwrap()["status"], "cancelled");
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 1);
        // A second shutdown, and the final drop, never call on_close again.
        fleet.shutdown();
        drop(fleet);
        fixture.reg.async_fleets.clear();
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 1);
        assert_eq!(
            fixture
                .op(
                    "async_fleet.launch",
                    json!({"subagent_name": "slow", "prompt": "x"})
                )
                .unwrap_err(),
            crate::ffi::invalid_argument(INVALID_HANDLE)
        );
    }

    #[test]
    fn a_closed_fleet_refuses_new_work_with_the_closed_error() {
        let fixture = open(all_subagents(), echo).unwrap();
        let fleet = fixture
            .reg
            .async_fleets
            .get(&fixture.handle)
            .unwrap()
            .clone();
        fleet.shutdown();
        for args in [
            json!({"tool_name": "launch_subagent", "arguments": {"subagent_name": "worker", "prompt": "x"}}),
            json!({"tool_name": "list_subagents"}),
        ] {
            assert_eq!(
                fixture.op("async_fleet.tool_action", args).unwrap_err(),
                CLOSED_ERROR
            );
        }
        assert!(fixture.calls().is_empty());
    }

    /// Waits (bounded) until `on_close` ran once.
    fn wait_closed(closed: &AtomicUsize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while closed.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "on_close never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn handle_close_closes_the_fleet_and_drop_is_the_fallback() {
        let fixture = blocking_fleet();
        fixture.launch("slow", "a");
        assert!(
            super::super::handles::close_registered_handle(&fixture.reg, &fixture.handle).unwrap()
        );
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 1);
        assert!(fixture.reg.async_jobs.is_empty());
        assert!(
            !super::super::handles::close_registered_handle(&fixture.reg, &fixture.handle).unwrap()
        );

        let dropped = blocking_fleet();
        dropped.launch("slow", "a");
        let closed = dropped.closed.clone();
        drop(dropped);
        wait_closed(&closed);
    }

    #[test]
    fn releasing_a_fleet_never_waits_for_its_handlers() {
        // A handler that ignores its cancel and returns only when the test lets it.
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go_rx = Mutex::new(go_rx);
        let fixture = open(json!({"subagents": ["stuck"]}), move |name, _| {
            if name == CANCEL_HANDLER {
                return Ok(json!(null));
            }
            let _ = go_rx.lock().recv_timeout(Duration::from_secs(20));
            Ok(json!("done"))
        })
        .unwrap();
        let id = fixture.launch("stuck", "x");
        fixture.wait_started(&id);
        // `handle.release` from a finalizer thread: it returns while the handler still runs.
        let (done_tx, done_rx) = mpsc::channel();
        let reg_handle = fixture.handle.clone();
        let fixture = Arc::new(fixture);
        let closer = {
            let fixture = fixture.clone();
            std::thread::spawn(move || {
                let closed = super::super::handles::release_handle(&fixture.reg, &reg_handle);
                let _ = done_tx.send(closed);
            })
        };
        let closed = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("closing a fleet waited for a running handler");
        assert!(closed.unwrap());
        closer.join().unwrap();
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 0);
        // New work is refused at once; the host keeps its callback until `on_close`.
        go_tx.send(()).unwrap();
        wait_closed(&fixture.closed);
    }

    #[test]
    fn a_handler_that_closes_its_own_fleet_does_not_deadlock() {
        let slot: Arc<Mutex<Option<Arc<AsyncFleet>>>> = Arc::default();
        let inner_slot = slot.clone();
        let fixture = open(json!({"subagents": ["closer"]}), move |name, _| {
            if name == CANCEL_HANDLER {
                return Ok(json!(null));
            }
            let fleet = inner_slot.lock().clone().unwrap();
            fleet.shutdown();
            Ok(json!("closed from inside"))
        })
        .unwrap();
        *slot.lock() = Some(
            fixture
                .reg
                .async_fleets
                .get(&fixture.handle)
                .unwrap()
                .clone(),
        );
        let id = fixture.launch("closer", "x");
        // The job thread closes the fleet; wait for on_close, then check the store.
        let deadline = Instant::now() + Duration::from_secs(10);
        while fixture.closed.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fixture.closed.load(Ordering::SeqCst), 1);
        let store = slot.lock().take().unwrap().inner.store.clone();
        assert_eq!(store.get(&id).unwrap().unwrap()["status"], "cancelled");
    }

    /// `on_close` lets the host free its callback, so it waits for the handler that closed the fleet.
    #[test]
    fn a_handler_that_closes_its_own_fleet_returns_before_on_close() {
        // The fleet and its count of `on_close` calls.
        type Opened = (Arc<AsyncFleet>, Arc<AtomicUsize>);
        let slot: Arc<Mutex<Option<Opened>>> = Arc::default();
        let inner_slot = slot.clone();
        let (seen_tx, seen_rx) = mpsc::channel();
        let fixture = open(json!({"subagents": ["closer"]}), move |name, _| {
            if name == CANCEL_HANDLER {
                return Ok(json!(null));
            }
            let (fleet, closed) = inner_slot.lock().clone().unwrap();
            fleet.shutdown();
            let _ = seen_tx.send(closed.load(Ordering::SeqCst));
            Ok(json!("closed from inside"))
        })
        .unwrap();
        let fleet = fixture.reg.async_fleets.get(&fixture.handle).unwrap();
        *slot.lock() = Some((fleet.clone(), fixture.closed.clone()));
        drop(fleet);
        fixture.launch("closer", "x");
        let inside = seen_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(inside, 0, "on_close ran while the handler was running");
        wait_closed(&fixture.closed);
        slot.lock().take();
    }

    #[test]
    fn drain_times_out_while_a_job_is_still_running() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let fixture = open(json!({"subagents": ["wait"]}), move |name, _| {
            if name == CANCEL_HANDLER {
                return Ok(json!(null));
            }
            let _ = release_rx.lock().recv_timeout(Duration::from_secs(10));
            Ok(json!("done"))
        })
        .unwrap();
        let id = fixture.launch("wait", "x");
        let busy = fixture
            .op("async_fleet.drain", json!({"timeout_seconds": 0.05}))
            .unwrap();
        assert_eq!(busy, json!({"idle": false, "running": 1}));
        assert!(fixture
            .op("async_fleet.drain", json!({"timeout_seconds": -1}))
            .is_err());
        assert!(fixture
            .op("async_fleet.drain", json!({"timeout_seconds": "soon"}))
            .is_err());
        release_tx.send(()).unwrap();
        fixture.drain();
        assert_eq!(fixture.job(&id)["status"], "completed");
    }

    #[test]
    fn the_job_store_is_shared_with_the_async_jobs_operations() {
        let fixture = open(all_subagents(), echo).unwrap();
        let store_handle = fixture
            .reg
            .async_fleets
            .get(&fixture.handle)
            .unwrap()
            .store_handle()
            .to_owned();
        let id = fixture.launch("worker", "shared");
        fixture.drain();
        let listed = async_jobs::dispatch(
            "async_jobs.get",
            &json!({"handle": store_handle, "job_id": id}),
            &fixture.reg,
        )
        .unwrap()
        .unwrap();
        assert_eq!(listed["job"]["status"], "completed");
    }

    #[test]
    fn a_durable_fleet_persists_its_jobs() {
        let dir = std::env::temp_dir().join(format!("ish-fleet-{}", next_handle("t")));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("jobs.db");
        let fixture = open(
            json!({"subagents": ["worker"], "db_path": path.to_str().unwrap()}),
            echo,
        )
        .unwrap();
        let id = fixture.launch("worker", "durable");
        fixture.drain();
        let reopened = AsyncJobStore::open_sqlite(&path).unwrap();
        assert_eq!(reopened.get(&id).unwrap().unwrap()["result"], "did durable");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unknown_operations_and_handles_are_not_claimed_or_are_refused() {
        let reg = UniversalHandleRegistry::default();
        assert!(dispatch("async_fleet.nope", &json!({}), &reg).is_none());
        for op in [
            "async_fleet.tool_definitions",
            "async_fleet.tool_action",
            "async_fleet.launch",
            "async_fleet.cancel",
            "async_fleet.get",
            "async_fleet.list",
            "async_fleet.drain",
        ] {
            let error = dispatch(op, &json!({"handle": "async_fleet_x"}), &reg)
                .unwrap()
                .unwrap_err();
            assert_eq!(error, crate::ffi::invalid_argument(INVALID_HANDLE), "{op}");
        }
        // Closing is idempotent: an unknown fleet is `closed: false`, never an error.
        assert_eq!(
            dispatch(
                "async_fleet.close",
                &json!({"handle": "async_fleet_x"}),
                &reg
            )
            .unwrap()
            .unwrap(),
            json!({"closed": false, "cancelled": 0})
        );
    }

    #[test]
    fn a_cancelled_call_ends_a_drain_while_its_job_still_runs() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let fixture = open(json!({"subagents": ["worker"]}), move |_, _| {
            held.lock().recv().map_err(|error| error.to_string())?;
            Ok(json!({"content": "done"}))
        })
        .unwrap();
        fixture.launch("worker", "x");
        let token = CancellationToken::new();
        token.cancel();
        let started = Instant::now();
        let error = super::super::with_call_cancellation(Some(token), || {
            fixture.op("async_fleet.drain", json!({"timeout_seconds": 30}))
        })
        .unwrap_err();
        assert_eq!(
            super::super::stable_error_code(&error),
            Some("stream_cancelled"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(20), "{error}");
        release.send(()).unwrap();
        fixture.drain();
    }

    /// A fleet with one job that runs until the sender is told, and the handle its drain's pause point goes by.
    fn held_fleet() -> (Arc<Fixture>, String, std::sync::mpsc::Sender<()>) {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let fixture = open(json!({"subagents": ["worker"]}), move |_, _| {
            held.lock().recv().map_err(|error| error.to_string())?;
            Ok(json!({"content": "done"}))
        })
        .unwrap();
        fixture.launch("worker", "x");
        let store = fleet(&fixture.reg, &json!({"handle": fixture.handle}))
            .unwrap()
            .store_handle()
            .to_owned();
        (Arc::new(fixture), store, release)
    }

    #[test]
    fn a_token_cancelled_by_another_thread_ends_a_waiting_drain_and_the_jobs_go_on() {
        let (fixture, store, release) = held_fleet();
        let (waits, waiting) = std::sync::mpsc::channel::<()>();
        super::super::test_pause::set("async_fleet.drain.wait", &store, move || {
            let _ = waits.send(());
        });
        let token = CancellationToken::new();
        let (own, drained) = (token.clone(), fixture.clone());
        let drain = std::thread::spawn(move || {
            super::super::with_call_cancellation(Some(own), || {
                drained.op("async_fleet.drain", json!({"timeout_seconds": 60}))
            })
        });
        // The second look at the token says that the drain has waited once with it unset.
        for _ in 0..2 {
            waiting.recv_timeout(Duration::from_secs(20)).unwrap();
        }
        token.cancel();
        let error = drain.join().unwrap().unwrap_err();
        assert_eq!(
            super::super::stable_error_code(&error),
            Some("stream_cancelled"),
            "{error}"
        );
        let jobs = fixture.op("async_fleet.list", json!({})).unwrap();
        assert_eq!(jobs["jobs"][0]["status"], "running", "{jobs}");
        release.send(()).unwrap();
        super::super::test_pause::clear(&store);
        fixture.drain();
    }

    #[test]
    fn a_drain_without_a_token_sleeps_until_its_job_ends() {
        let (fixture, store, release) = held_fleet();
        let looks = Arc::new(AtomicUsize::new(0));
        let (counted, seen) = (looks.clone(), std::sync::mpsc::channel::<()>());
        let first = seen.0;
        super::super::test_pause::set("async_fleet.drain.wait", &store, move || {
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = first.send(());
        });
        let drained = fixture.clone();
        let drain = std::thread::spawn(move || {
            drained.op("async_fleet.drain", json!({"timeout_seconds": 60}))
        });
        seen.1.recv_timeout(Duration::from_secs(20)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            looks.load(Ordering::SeqCst),
            1,
            "the drain woke for nothing"
        );
        release.send(()).unwrap();
        assert_eq!(drain.join().unwrap().unwrap()["idle"], true);
        super::super::test_pause::clear(&store);
    }
}
