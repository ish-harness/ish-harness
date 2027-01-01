use crate::data_plane::{BlobTable, ObjectTable};
use crate::events::{
    encode_mailbox_payload, BoundedMailbox, EventOverflowPolicy, FlowControlQuota, MessageClass,
    SqliteMailbox,
};
use crate::interceptors::{
    build_otlp_span_json, project_otel_value, CycleDetector, GuardrailChecker, MetricsAccumulator,
};
use crate::persistence::{SharedStorageConnector, StorageConnector};
use crate::protocols::{
    plan_http_route, validate_http_request, validate_http_request_framing,
    validate_http_server_bind, A2AMessageLog,
};
use crate::runner::{
    assemble_system_prompt, CoreRunner, PlanState, PreparedToolInvocation, RunnerCheckpointOptions,
    RunnerConfig, ToolBackend, ToolCallError,
};
use crate::search::{capture_environment_fingerprint, verify_environment_integrity, Bm25Index};
use async_trait::async_trait;
use ish_engine::blocking::off_the_worker;
use parking_lot::Mutex as ParkingMutex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::future::Future;
use std::os::raw::{c_char, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

const DEFAULT_HTTP_MAX_BODY_BYTES: usize = 1_048_576;

fn shared_ffi_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        // Its worker threads outlive every call: the library must not be unmapped under them.
        pin::pin_library();
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(shared_runtime_workers())
            // A worker that waited for a host goes on as a blocking thread, which ends when idle.
            .on_thread_stop(host_threads::leave)
            .enable_all()
            .build()
            .expect("failed to build shared Tokio runtime for the C ABI")
    })
}

/// Worker threads of the shared runtime: one per available CPU, at least 4. No worker ever blocks
/// waiting for runtime work ([`off_the_worker`]), so the count only sets how much runs at once; the
/// floor keeps a small container (1 or 2 CPUs) serving a few sessions' model streams while others
/// wait on host callbacks.
fn shared_runtime_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .max(4)
}

/// `future`, to be run by another thread or task, for the session the calling task works for: what it starts belongs to
/// that session, and its commands are confined as the session's are.
fn for_the_same_owner<F: Future>(future: F) -> impl Future<Output = F::Output> {
    crate::caps::jobs::with_job_owner(crate::caps::jobs::current_job_owner(), future)
}

/// Run asynchronous FFI work on a Rust-owned thread. Do not call
/// `Runtime::block_on` on the foreign caller thread: runtimes such as cgo can
/// migrate goroutines between OS threads while a synchronous ABI call waits.
fn run_on_shared_ffi_runtime<T, F>(future: F) -> Result<T, String>
where
    T: Send,
    F: Future<Output = T> + Send,
{
    off_the_worker(move || {
        std::thread::scope(|scope| {
            let future = for_the_same_owner(Box::pin(future));
            let task = scope.spawn(move || shared_ffi_runtime().block_on(future));
            task.join()
                .map_err(|_| "Tokio FFI task panicked".to_string())
        })
    })
}

/// Execute owned callback-capable FFI work on the shared runtime without
/// entering Tokio on the foreign caller thread. `Runtime::block_on` installs
/// a thread-local enter guard for its whole wait; that is unsafe around cgo
/// callbacks on Windows, where host callback activity can interleave with
/// synchronous FFI calls. Waiting on the spawned task with a plain executor
/// keeps the caller thread outside Tokio while Rust workers drive the task.
///
/// When the calling thread runs an operation under a call cancellation token (see
/// [`with_call_cancellation`]), cancelling that token aborts the task, which drops its future
/// (an MCP request is abandoned, a child process is killed), and the call fails with
/// `operation cancelled` once the future is dropped, so what its drop records (a shell call given up)
/// is there for the caller; a task that does not end is waited for
/// [`crate::engine::batch::CANCELLED_CALL_GRACE`] at most.
fn run_on_shared_ffi_runtime_no_enter<T, F>(future: F) -> Result<T, String>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    run_owned_on_shared_ffi_runtime(future, drop)
}

/// [`run_on_shared_ffi_runtime_no_enter`] for a future whose output the caller has to release:
/// `discard` gets the output of a future that finished although its call was cancelled.
fn run_owned_on_shared_ffi_runtime<T, F>(
    future: F,
    discard: impl FnOnce(T) + Send + 'static,
) -> Result<T, String>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    // On a worker of this runtime (a session's turn calling an operation tool) the wait is made off the
    // worker: the worker's queued tasks move to another thread first, so neither the task spawned here
    // (which would otherwise sit in this worker's own next-task slot) nor any other task waits behind it.
    off_the_worker(move || {
        let task = shared_ffi_runtime().spawn(for_the_same_owner(Box::pin(future)));
        let Some(token) = call_cancellation() else {
            return futures::executor::block_on(task)
                .map_err(|error| format!("Tokio FFI task failed: {error}"));
        };
        let abort = task.abort_handle();
        let cancelled = Box::pin(token.cancelled_owned());
        match futures::executor::block_on(futures::future::select(task, cancelled)) {
            futures::future::Either::Left((result, _)) => {
                result.map_err(|error| format!("Tokio FFI task failed: {error}"))
            }
            futures::future::Either::Right(((), task)) => {
                abort.abort();
                // The call is over: what the future still gives (it had already finished, or does
                // on the poll it is in) is released.
                let reaped = shared_ffi_runtime().spawn(async move {
                    if let Ok(output) = task.await {
                        let _ = tokio::task::spawn_blocking(move || discard(output)).await;
                    }
                });
                // The timer runs on a worker: this thread stays outside Tokio.
                let waited = shared_ffi_runtime().spawn(async move {
                    let grace = crate::engine::batch::CANCELLED_CALL_GRACE;
                    let _ = tokio::time::timeout(grace, reaped).await;
                });
                let _ = futures::executor::block_on(waited);
                Err(OPERATION_CANCELLED.to_string())
            }
        }
    })
}

/// Wait for a close that runs on a task of the shared runtime. A cancelled call stops waiting at
/// once and needs nothing more of the runtime; the close goes on.
fn wait_for_close<T>(close: tokio::task::JoinHandle<T>) {
    let caller = CLOSE_CALLER
        .with(|slot| slot.borrow().clone())
        .or_else(call_cancellation);
    off_the_worker(move || match caller {
        None => drop(futures::executor::block_on(close)),
        Some(token) => {
            let cancelled = Box::pin(token.cancelled_owned());
            drop(futures::executor::block_on(futures::future::select(
                close, cancelled,
            )));
        }
    })
}

thread_local! {
    /// The token of the caller of the close this thread runs ([`with_uncancellable_close`]).
    static CLOSE_CALLER: std::cell::RefCell<Option<CancellationToken>> =
        const { std::cell::RefCell::new(None) };
}

/// Run a `handle.close` or `handle.release` without the caller's cancellation token, so no close
/// work is aborted half-way. The token is kept for [`wait_for_close`] only: a cancelled caller stops
/// waiting for a close that goes on by itself.
fn with_uncancellable_close<T>(close: impl FnOnce() -> T) -> T {
    struct Restore(Option<CancellationToken>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CLOSE_CALLER.with(|slot| *slot.borrow_mut() = previous);
        }
    }
    let caller = call_cancellation();
    let _restore = Restore(CLOSE_CALLER.with(|slot| slot.replace(caller)));
    with_call_cancellation(None, close)
}

/// The error of an operation stopped by its call cancellation token.
const OPERATION_CANCELLED: &str = "operation cancelled";

thread_local! {
    /// The cancellation token of the catalog operation the current thread runs through
    /// `ish_ffi_call_with_completion_handlers` (none for a plain `ish_ffi_call`).
    static CALL_CANCELLATION: std::cell::RefCell<Option<CancellationToken>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with `token` as the calling thread's call cancellation token: long-running operations
/// it dispatches (`sandbox.process.execute`, `mcp.transport.*`) stop when the token is cancelled.
fn with_call_cancellation<T>(token: Option<CancellationToken>, f: impl FnOnce() -> T) -> T {
    let previous = CALL_CANCELLATION.with(|slot| slot.replace(token));
    struct Restore(Option<CancellationToken>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CALL_CANCELLATION.with(|slot| *slot.borrow_mut() = previous);
        }
    }
    let _restore = Restore(previous);
    f()
}

fn call_cancellation() -> Option<CancellationToken> {
    CALL_CANCELLATION.with(|slot| slot.borrow().clone())
}

/// Run callback-driven workflow execution on a dedicated Rust-owned runtime
/// thread. Storage and step callbacks are dispatched to separate host threads,
/// so no Tokio enter guard crosses the C callback boundary. Isolating these
/// workflows from the shared runtime also avoids Windows cgo thread-local
/// context corruption when the workflow performs concurrent connector calls.
fn run_on_ffi_current_thread_runtime<T, F>(future: F) -> Result<T, String>
where
    T: Send,
    F: Future<Output = T> + Send,
{
    off_the_worker(move || {
        std::thread::scope(|scope| {
            let future = for_the_same_owner(Box::pin(future));
            let task = scope.spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| format!("failed to build workflow FFI runtime: {error}"))
                    .map(|runtime| runtime.block_on(future))
            });
            task.join()
                .map_err(|_| "Tokio workflow FFI task panicked".to_string())?
        })
    })
}

async fn run_on_host_callback_thread<T, F>(name: &'static str, callback: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    let at_work = crate::caps::jobs::HostCallbackAtWork::begin();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _at_work = at_work;
            let _ = result_tx.send(callback());
            drop(_at_work);
            host_threads::leave();
        })
        .map_err(|error| format!("failed to start {name} thread: {error}"))?;
    result_rx
        .await
        .map_err(|_| format!("{name} thread exited without returning a result"))
}

/// [`run_on_host_callback_thread`] for a callback the host passed with `user_data`: the thread is
/// counted as running on that `user_data` until the callback and its release have returned (see
/// [`host_callback_threads`]).
async fn run_on_host_callback_thread_for<T, F>(
    name: &'static str,
    user_data: usize,
    callback: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let running = host_callback_threads::enter(user_data);
    run_on_host_callback_thread(name, move || {
        let _running = running;
        callback()
    })
    .await
}

/// The host callback threads still running, by the `user_data` they were called with.
///
/// A host callback runs on a thread of its own, and the run can stop waiting for it: a read-only
/// tool or a model call is dropped when the run is cancelled, a tool that can change state after
/// [`crate::engine::batch::CANCELLED_CALL_GRACE`]. The thread keeps running the host's function and
/// then calls its release callback, both with `user_data`. The C ABI promises the host that its
/// callbacks and `user_data` are used only until the entry point returns, so a classic (callback
/// mode) agent run waits for the threads it started before it returns ([`wait_for`]). Completion
/// mode needs no wait: its callbacks are Rust's own and their `user_data` lives on after the run.
mod host_callback_threads {
    use parking_lot::{Condvar, Mutex};
    use std::collections::{BTreeSet, HashMap};
    use std::sync::OnceLock;

    #[derive(Default)]
    struct Table {
        next: u64,
        running: HashMap<usize, BTreeSet<u64>>,
    }

    fn table() -> &'static (Mutex<Table>, Condvar) {
        static TABLE: OnceLock<(Mutex<Table>, Condvar)> = OnceLock::new();
        TABLE.get_or_init(Default::default)
    }

    /// One host callback thread on `user_data`, counted until dropped.
    pub(super) struct Running {
        user_data: usize,
        number: u64,
    }

    pub(super) fn enter(user_data: usize) -> Running {
        let (lock, _) = table();
        let mut table = lock.lock();
        let number = table.next;
        table.next += 1;
        table.running.entry(user_data).or_default().insert(number);
        Running { user_data, number }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            let (lock, changed) = table();
            let mut table = lock.lock();
            if let Some(numbers) = table.running.get_mut(&self.user_data) {
                numbers.remove(&self.number);
                if numbers.is_empty() {
                    table.running.remove(&self.user_data);
                }
            }
            changed.notify_all();
        }
    }

    /// The number the next host callback thread gets: a run notes it when it starts.
    pub(super) fn next_number() -> u64 {
        table().0.lock().next
    }

    /// Wait until every host callback thread on one of `user_data` that started since `since` (the
    /// run's start) and before this call has returned. Threads started before the run (the callback
    /// that runs this run as a nested one) or after this call are not waited for: a run waits only
    /// for threads younger than itself, and a thread only for runs younger than itself, so no two
    /// wait for each other.
    pub(super) fn wait_for(user_data: &[usize], since: u64) {
        let (lock, changed) = table();
        let mut table = lock.lock();
        let before = table.next;
        while user_data.iter().any(|key| {
            table
                .running
                .get(key)
                .is_some_and(|numbers| numbers.range(since..before).next().is_some())
        }) {
            changed.wait(&mut table);
        }
    }
}

/// Start a thread Rust owns, named `name`. When none can be started the caller gets the error to
/// return, where `std::thread::spawn` panics.
pub(crate) fn spawn_thread<T: Send + 'static>(
    name: &'static str,
    body: impl FnOnce() -> T + Send + 'static,
) -> Result<host_threads::HostThread<T>, String> {
    #[cfg(test)]
    if test_pause::thread_refused(name) {
        return Err(format!("failed to start {name} thread: refused"));
    }
    host_threads::spawn(std::thread::Builder::new().name(name.into()), body)
        .map_err(|error| format!("failed to start {name} thread: {error}"))
}

fn run_on_host_callback_thread_sync<T, F>(name: &'static str, callback: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let at_work = crate::caps::jobs::HostCallbackAtWork::begin();
    let thread = std::thread::Builder::new().name(name.into());
    host_threads::spawn(thread, move || {
        let _at_work = at_work;
        callback()
    })
    .map_err(|error| format!("failed to start {name} thread: {error}"))?
    .join()
    .map_err(|_| format!("{name} thread panicked"))
}

fn ensure_outside_tokio_runtime() -> Result<(), String> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err("synchronous C ABI operations cannot be invoked from a Tokio runtime context; call them from a blocking thread".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod host_callback_thread_tests {
    /// A tool callback that returns no result fails the call with the status it did return.
    #[test]
    fn a_tool_callback_without_a_result_reports_its_status() {
        unsafe extern "C" fn no_result(
            _: *const std::os::raw::c_char,
            _: *const std::os::raw::c_char,
            _: *mut *const std::os::raw::c_char,
            _: *mut std::os::raw::c_void,
        ) -> i32 {
            7
        }
        unsafe extern "C" fn release(_: *const std::os::raw::c_char, _: *mut std::os::raw::c_void) {
        }
        let error = run_on_ffi_current_thread_runtime(super::call_host_tool_callback(
            no_result,
            release,
            0x5eed_0007,
            "silent",
            "{}".to_owned(),
            false,
        ))
        .unwrap()
        .unwrap_err();
        assert_eq!(
            error,
            "Host tool callback returned a null result (status 7)"
        );
    }

    use super::{
        run_on_ffi_current_thread_runtime, run_on_host_callback_thread,
        run_on_host_callback_thread_sync, run_on_shared_ffi_runtime_no_enter,
    };

    /// A run waits for the host callback threads it started, not for one that started before it on
    /// the same `user_data` (the callback a nested run runs in, which waits for that run).
    #[test]
    fn a_run_waits_only_for_the_callback_threads_started_while_it_ran() {
        use super::host_callback_threads::{enter, next_number, wait_for};
        use std::time::{Duration, Instant};
        let user_data = 0x5eed_0001;
        let outer = enter(user_data);
        let since = next_number();
        // Nothing started since: the wait ends at once although `outer` still runs.
        wait_for(&[user_data], since);
        let inner = enter(user_data);
        let started = Instant::now();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(inner);
        });
        wait_for(&[user_data], since);
        assert!(started.elapsed() >= Duration::from_millis(150));
        releaser.join().unwrap();
        drop(outer);
    }

    /// Whatever function of the host a run calls (a tool, a hook, an approval), a sandbox call it makes is
    /// masked with that run's secrets.
    #[tokio::test]
    async fn what_any_host_callback_asks_of_a_sandbox_is_masked_for_its_run() {
        use crate::caps::jobs::{current_run_masker, with_output_masker};
        let secret = "correct-horse-battery";
        let masker = ish_data_plane::redact::Redactor::new([secret.into()]);
        let shown = move || current_run_masker().map(|masker| masker.mask_in_place(secret));
        let run = async {
            let hook = super::run_on_host_callback_thread_for("test-hook", 0x5eed_0002, shown);
            let tool = run_on_host_callback_thread("test-tool", shown);
            let approval = run_on_host_callback_thread_sync("test-approval", shown);
            [hook.await, tool.await, approval]
        };
        for shown in with_output_masker(Some(std::sync::Arc::new(masker)), run).await {
            assert_eq!(shown.unwrap().unwrap(), "*".repeat(secret.len()));
        }
    }

    #[test]
    fn host_callbacks_run_without_tokio_context_even_when_called_inside_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert!(tokio::runtime::Handle::try_current().is_ok());
            let async_callback = run_on_host_callback_thread("test-async-host-callback", || {
                tokio::runtime::Handle::try_current().is_ok()
            })
            .await
            .unwrap();
            let sync_callback = run_on_host_callback_thread_sync("test-sync-host-callback", || {
                tokio::runtime::Handle::try_current().is_ok()
            })
            .unwrap();
            assert!(!async_callback);
            assert!(!sync_callback);
        });
    }

    #[test]
    fn ffi_future_dispatch_does_not_enter_tokio_on_the_host_thread() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert!(tokio::runtime::Handle::try_current().is_ok());
            let callback_saw_runtime = run_on_shared_ffi_runtime_no_enter(async {
                run_on_host_callback_thread("test-isolated-ffi-callback", || {
                    tokio::runtime::Handle::try_current().is_ok()
                })
                .await
                .unwrap()
            })
            .unwrap();
            assert!(!callback_saw_runtime);
            assert!(tokio::runtime::Handle::try_current().is_ok());
        });
    }

    #[test]
    fn callback_workflow_runtime_isolated_from_host_and_callback_threads() {
        let result = run_on_ffi_current_thread_runtime(async {
            assert!(tokio::runtime::Handle::try_current().is_ok());
            run_on_host_callback_thread("test-current-thread-workflow-callback", || {
                tokio::runtime::Handle::try_current().is_ok()
            })
            .await
            .unwrap()
        })
        .unwrap();
        assert!(
            !result,
            "host callback must not inherit Tokio runtime context"
        );
        assert!(tokio::runtime::Handle::try_current().is_err());
    }
}

/// The rule of a run's `approved_actions`.
fn check_approved_actions(args: &Value) -> Result<(), String> {
    let Some(value) = args
        .get("approved_actions")
        .filter(|value| !value.is_null())
    else {
        return Ok(());
    };
    let actions = value
        .as_array()
        .ok_or_else(|| invalid_type("approved_actions must be an array or None"))?;
    ish_data_plane::approvals::validate_approved_actions(actions).map_err(invalid_argument)
}

/// Tool names that begin so are the names Rust gives its own host invocations (`__ish_host_subagent`, `__ish_host_persistence`, ...): a host
/// tool never has one, so a host can serve both without a name meaning two things.
pub(crate) const RESERVED_TOOL_PREFIX: &str = "__ish_";

pub fn validate_unique_tool_names(tools: &[Value]) -> Result<(), String> {
    let mut names = HashSet::new();
    for (at, tool) in tools.iter().enumerate() {
        request_walk::tool(tool, &format!("tools[{at}]"))?;
        let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
        if name.starts_with(RESERVED_TOOL_PREFIX) {
            return Err(invalid_argument(format!(
                "Tool names beginning '{RESERVED_TOOL_PREFIX}' are reserved for Rust-defined invocations: {name}"
            )));
        }
        if !name.is_empty() && !names.insert(name) {
            return Err(crate::ffi::invalid_argument(format!(
                "Duplicate tool name: {name}"
            )));
        }
    }
    Ok(())
}

use uuid::Uuid;

mod abi_hooks;
#[cfg(test)]
mod absent_equals_null_tests;
mod agent_definition;
mod agent_host;
mod agent_host_facts;
mod agent_request;
#[cfg(test)]
mod agent_run_host_tests;
mod agent_runner_rules;
mod agui;
mod async_fleet;
mod async_jobs;
#[cfg(test)]
mod caller_mistake_tests;
#[cfg(test)]
mod cancelled_call_drop_tests;
#[cfg(test)]
mod child_model_entrance_tests;
#[cfg(test)]
mod chunk_refused_tests;
mod completion;
#[cfg(test)]
mod completion_abi_tests;
#[cfg(test)]
mod completion_v2_tests;
mod configuration;
#[cfg(test)]
mod conformance_moved_tests;
mod context_memory;
mod control_plane;
mod creator_plan;
mod debug_text;
#[cfg(test)]
mod model_config_key_tests;
#[cfg(test)]
mod model_config_shape_tests;
#[cfg(test)]
mod plain_members_tests;

mod envelope;
pub use envelope::{error_type_for, json_error_code};
/// The shared text shown when a secret cannot be displayed.
pub fn debug_placeholder() -> &'static str {
    debug_text::placeholder()
}

/// Normalize an envelope for a statically linked SDK.
pub fn normalize_envelope(raw: Option<&str>) -> Value {
    envelope::normalize(raw.unwrap_or_default())
}

/// The failure envelope of an answer that promises a failure: [`normalize_envelope`], with a success answered there
/// malformed like any other text that is not the envelope asked for.
pub fn failure_envelope(raw: Option<&str>) -> String {
    envelope::failure(raw.unwrap_or_default()).to_string()
}

mod eval;
mod events;
mod extra_members;
mod extracted_leftovers;
pub mod handles;
mod host_argument_checks;
mod host_await;
mod host_causes;
mod host_dispatch;
mod trace_mask;
pub use host_dispatch::{bind_routes, selection_request};
mod host_envelope;
pub use host_envelope::registered_request;
mod host_failure;
mod host_handle;
mod host_listeners;
mod host_notify;
mod host_open;
mod host_ops;
mod host_routing;
pub use host_handle::{close_held, HostHandle};
pub use host_listeners::HostListeners;
mod host_persistence;
mod host_runner;
mod host_sandbox;
mod host_storage;
mod host_threads;
pub mod host_wire;
mod host_wire_shape;
mod request_walk;
mod wire_decode;
mod wire_walk;
pub use host_wire::wire_present;
mod http_listener;
mod lifecycle;
#[cfg(test)]
pub(crate) mod log_capture;
mod loops;
#[cfg(test)]
mod max_connections_tests;
mod mcp;
mod mcp_bindings;
#[cfg(feature = "node-api")]
mod node_api;
mod non_finite;
mod notifier;
mod overrides;
mod own_tools;
mod permissions;
mod persistence;
mod persistence_snapshots;
mod pin;
mod portable_helpers;
mod pump;
mod required_members;
mod runner_registers;
#[cfg(test)]
mod sse_fixtures;
#[cfg(test)]
mod test_python;
mod uses;
pub use pump::{
    ish_ffi_pump_create, ish_ffi_pump_next, ish_ffi_pump_release, ish_ffi_pump_route,
    ish_ffi_pump_spawn, ish_ffi_session_id,
};
mod foreign_stream;
pub use foreign_stream::{failed_call, loop_envelope, undecoded_event};
#[cfg(test)]
mod portable_helpers_tests;
#[cfg(test)]
mod remote_agent_tests;
#[cfg(test)]
mod rust_ops_tests;
mod sandbox_fs;
mod separate_sandbox;
#[cfg(all(test, unix))]
mod separate_sandbox_tests;
mod server_host;
#[cfg(test)]
mod session_host_tests;
mod session_ops;
mod sessions;
#[cfg(test)]
mod sessions_tests;
mod ssrf;
mod storage_rules;
mod stream;
/// Core-owned cursors for in-process stream consumers.
pub mod stream_cursor;
mod test_pause;
mod trajectory;
mod unset_members;
#[cfg(test)]
mod usage_scope_tests;
mod webhook;
mod workflow;
mod workflow_graph;
pub use handles::{global_registry, EventSubscription, UniversalHandleRegistry};
pub use lifecycle::configure_agent_lifecycle_observers;

/// Attach process-local handles named by an `agent.run` request to its shared
/// runner configuration. All language bindings use this helper so opaque
/// handles are resolved and validated consistently.
pub fn configure_agent_handles(
    args: &Value,
    reg: &UniversalHandleRegistry,
    config: &mut RunnerConfig,
) -> Result<(), String> {
    let context_handle = args
        .get("context_handle")
        .and_then(Value::as_str)
        .or_else(|| {
            args.get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|tool| {
                    tool.get("operation")
                        .and_then(Value::as_str)
                        .is_some_and(|operation| operation.starts_with("context."))
                })
                .and_then(|tool| tool.pointer("/base_payload/handle"))
                .and_then(Value::as_str)
        });
    if let Some(handle) = context_handle {
        config.context_store = Some(
            reg.contexts
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid context handle"))?
                .clone(),
        );
    }
    config.context_publish_excluded_tools = args
        .get("subagents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|subagent| subagent.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();

    if let Some(handle) = args.get("blob_table_handle").and_then(Value::as_str) {
        config.blob_table = Some(
            reg.blob_tables
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?
                .clone(),
        );
    }
    if let Some(handle) = args.get("object_table_handle").and_then(Value::as_str) {
        config.object_table = Some(
            reg.object_tables
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid object table handle"))?
                .clone(),
        );
    }
    if let Some(handle) = args.get("persistence_handle").and_then(Value::as_str) {
        config.wal_logger = Some(
            reg.persistence
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
                .clone(),
        );
    }
    if let Some(handle) = args.get("data_policy_handle").and_then(Value::as_str) {
        config.data_plane_policy = Some(
            reg.data_plane_policies
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid data policy handle"))?
                .clone(),
        );
    }
    if let Some(handle) = args.get("secret_masker_handle").and_then(Value::as_str) {
        config.secret_masker = Some(
            reg.maskers
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid secret masker handle"))?
                .clone(),
        );
    }
    configure_agent_lifecycle_observers(args, reg, config)
}

/// The warning for an `on_budget_exceeded` other than `raise` or `summarize_and_exit`. As in 0.1.2
/// such a value is not an error: an exceeded budget then neither raises nor ends the run.
pub fn on_budget_exceeded_warning(args: &Value) -> Option<String> {
    let value = args
        .get("on_budget_exceeded")
        .filter(|value| !value.is_null())?;
    let valid = value
        .as_str()
        .is_some_and(|behavior| matches!(behavior, "raise" | "summarize_and_exit"));
    (!valid).then(|| {
        format!(
            "on_budget_exceeded should be 'raise' or 'summarize_and_exit', got {value}: an exceeded budget neither raises nor ends the run"
        )
    })
}

/// Apply shared request defaults and validation before any language binding
/// constructs a runner. This keeps presets and cost controls consistent.
pub fn normalize_agent_request(args: &Value) -> Result<Value, String> {
    let mut normalized = args.clone();
    // A model given by name (`provider:name`, or a name alone) is the shorthand of the configuration naming it:
    // Rust resolves the provider from the name (as model.config does), so every SDK may pass the bare string.
    if let Some(object) = normalized.as_object_mut() {
        for key in ["model", "speculative_draft_model"] {
            if let Some(Value::String(name)) = object.get(key) {
                if name.is_empty() {
                    object.remove(key);
                    continue;
                }
                let config = agent_definition::model_configuration(name)?;
                object.insert(key.into(), config);
            }
        }
    }
    validate_shared_agent_options(&normalized)?;
    if let Some(warning) = on_budget_exceeded_warning(&normalized) {
        crate::warnings::ish_warn!("{warning}");
    }
    crate::engine::agent_presets::apply_agent_preset(&mut normalized).map_err(invalid_argument)?;
    apply_agent_reasoning_effort(&mut normalized)?;
    // The output limit is provider configuration, so derive the compaction
    // reply reserve here for every binding that enters through the shared
    // request normalizer. An explicit internal value remains authoritative.
    if let Some(object) = normalized.as_object_mut() {
        if !object.contains_key("context_max_output_tokens") {
            if let Some(limit) = model_output_limit(object.get("model")) {
                object.insert("context_max_output_tokens".into(), Value::from(limit));
            }
        }
    }
    refuse_cost_configuration(&normalized)?;
    Ok(normalized)
}

/// Validate option values whose policy is shared by all host-language agent
/// builders. Bindings may call this during construction for early feedback;
/// agent execution calls it again through `normalize_agent_request`.
/// The agent name Rust uses when a host leaves it unset (or empty).
pub(crate) const DEFAULT_AGENT_NAME: &str = "agent";
/// The delegation depth bound Rust uses when a host leaves `max_depth` unset.
pub(crate) const DEFAULT_MAX_DELEGATION_DEPTH: i64 = 3;

/// The agent name an options object resolves to: its non-empty `name`, else [`DEFAULT_AGENT_NAME`].
pub(crate) fn resolved_agent_name(options: &Value) -> &str {
    options
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_AGENT_NAME)
}

/// The delegation depth bound an options object resolves to: its integer `max_depth`, else
/// [`DEFAULT_MAX_DELEGATION_DEPTH`].
pub(crate) fn resolved_max_depth(options: &Value) -> i64 {
    options
        .get("max_depth")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_MAX_DELEGATION_DEPTH)
}

/// A run's refusal of its cost rates and cost limit.
fn refuse_cost_configuration(request: &Value) -> Result<(), String> {
    validate_cost_configuration(request).map_err(|refusal| {
        // under the catalogue code the run configuration's own check of these members has
        let refusal = refusal.trim_start_matches("CostConfigurationError: ");
        typed_runner_error_text(&crate::runner::CoreRunnerError::CostConfiguration(
            refusal.into(),
        ))
    })
}

pub fn validate_shared_agent_options(args: &Value) -> Result<(), String> {
    crate::engine::agent_presets::check_preset(args).map_err(invalid_argument)?;
    if let Some(value) = args
        .get("context_window_tokens")
        .filter(|value| !value.is_null())
    {
        if !value
            .as_u64()
            .is_some_and(|number| number > 0 && number <= usize::MAX as u64)
        {
            return Err(crate::ffi::invalid_argument(
                "context_window_tokens must be a positive integer or None",
            ));
        }
        let least = crate::models::reply_limit::MIN_CONTEXT_WINDOW;
        if value.as_u64() < Some(least) {
            return Err(crate::ffi::invalid_argument(format!(
                "context_window_tokens must be at least {least}: a smaller window leaves no room for a reply"
            )));
        }
    }
    if let Some(value) = args
        .get("max_unfolded_calls")
        .filter(|value| !value.is_null())
    {
        if value
            .as_u64()
            .is_none_or(|number| number > usize::MAX as u64)
        {
            return Err(crate::ffi::invalid_argument(
                "max_unfolded_calls must be a non-negative integer",
            ));
        }
    }
    overrides::positive_usize(args, "circuit_breaker_threshold")?;
    overrides::positive_usize(args, "compaction_ceiling")?;
    overrides::nonnegative_u64(args, "max_tool_result_chars")?;
    for flag in ["compaction", "finish_gate", "enable_circuit_breaker"] {
        if args
            .get(flag)
            .is_some_and(|value| !value.is_null() && !value.is_boolean())
        {
            return Err(invalid_argument(format!(
                "{flag} must be a boolean or None"
            )));
        }
    }
    if let Some(toggles) = args.get("tool_toggles").filter(|value| !value.is_null()) {
        let Some(toggles) = toggles.as_object() else {
            return Err(invalid_argument("tool_toggles must be an object or None"));
        };
        for (name, value) in toggles {
            if !value.is_null() && !value.is_boolean() {
                return Err(invalid_argument(format!(
                    "tool_toggles.{name} must be a boolean or None"
                )));
            }
        }
    }
    Ok(())
}

/// The agent-level `reasoning_effort` of a run: a non-null string replaces the model
/// configuration's `reasoning_effort` for this run, on the single provider or on every member of
/// a `providers` cascade (a run without a model gets a model object carrying only it). Absent or
/// null keeps the model configuration's own value. The field is consumed here, so the rest of
/// the run sees only the model configuration.
fn apply_agent_reasoning_effort(request: &mut Value) -> Result<(), String> {
    let Some(object) = request.as_object_mut() else {
        return Ok(());
    };
    let effort = match object.remove("reasoning_effort") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::String(effort)) => effort,
        Some(_) => {
            return Err(invalid_argument(
                "reasoning_effort must be a string or None",
            ))
        }
    };
    let model = object
        .entry("model")
        .and_modify(|model| {
            if model.is_null() {
                *model = json!({});
            }
        })
        .or_insert_with(|| json!({}));
    let Some(model) = model.as_object_mut() else {
        return Err(invalid_argument(
            "reasoning_effort needs an object model configuration",
        ));
    };
    match model.get_mut("providers").and_then(Value::as_array_mut) {
        Some(providers) => {
            for provider in providers.iter_mut().filter_map(Value::as_object_mut) {
                provider.insert("reasoning_effort".into(), json!(effort));
            }
        }
        None => {
            model.insert("reasoning_effort".into(), json!(effort));
        }
    }
    Ok(())
}

fn model_output_limit(config: Option<&Value>) -> Option<u64> {
    fn visit(value: &Value, limits: &mut Vec<u64>) {
        if let Some(limit) = value
            .get("max_output_tokens")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0 && *n <= u32::MAX as u64)
        {
            limits.push(limit);
        }
        if let Some(object) = value.as_object() {
            for (key, child) in object {
                if key != "max_output_tokens" {
                    visit(child, limits);
                }
            }
        } else if let Some(array) = value.as_array() {
            for child in array {
                visit(child, limits);
            }
        }
    }
    let mut limits = Vec::new();
    if let Some(config) = config {
        visit(config, &mut limits);
    }
    limits.into_iter().max()
}

/// Build the Rust-owned base system prompt and include portable subagent
/// descriptions for model-facing dispatch. If a host already assembled the
/// same descriptions through `prompt.assemble`, retain that prompt as-is.
pub fn prepare_agent_system_prompt(args: &Value) -> String {
    let mut prompt = args
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or(crate::engine::DEFAULT_AGENT_SYSTEM_PROMPT)
        .to_string();
    let Some(definitions) = args.get("subagents").and_then(Value::as_array) else {
        return prompt;
    };
    let configured = definitions
        .iter()
        .filter_map(|definition| {
            let name = definition.get("name")?.as_str()?;
            let description = definition
                .get("description")
                .and_then(Value::as_str)
                .filter(|description| !description.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Subagent {name}"));
            Some((name.to_string(), description))
        })
        .collect::<Vec<_>>();
    let missing = configured
        .into_iter()
        .filter(|(name, description)| !prompt.contains(&format!("- `{name}`: {description}")))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        if prompt.contains("### Available Subagents") {
            for (name, description) in missing {
                prompt.push_str(&format!("\n- `{name}`: {description}"));
            }
        } else {
            prompt = assemble_system_prompt(&prompt, &missing, &[], None);
        }
    }
    prompt
}

fn default_checkpoint_execution_fingerprint(args: &Value) -> String {
    let mut identity = args.clone();
    if let Value::Object(map) = &mut identity {
        map.remove("checkpoint_run_id");
        map.remove("resume_checkpoint");
        map.remove("execution_fingerprint");
        map.remove("lifecycle_observers");
    }
    crate::fingerprint::hash_json_without_credentials(&identity)
}

/// Parse the optional W3C parent context from a normalized agent request.
/// Both the C ABI and native language adapters use this validation path.
pub fn parse_agent_trace_context(
    args: &Value,
) -> Result<Option<ish_data_plane::interceptors::TraceContext>, String> {
    match args.get("trace_context") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            // The same header rule as every native runner (TraceContext::parse_headers).
            if value.as_object().is_some_and(|object| {
                object
                    .keys()
                    .any(|key| !matches!(key.as_str(), "traceparent" | "tracestate"))
            }) {
                return Err(crate::ffi::invalid_argument(
                    "trace_context only accepts traceparent and tracestate",
                ));
            }
            let traceparent = value
                .get("traceparent")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    crate::ffi::invalid_type(
                        "trace_context.traceparent is required and must be a string",
                    )
                })?;
            let tracestate = value
                .get("tracestate")
                .filter(|value| !value.is_null())
                .map(|value| {
                    value.as_str().ok_or_else(|| {
                        crate::ffi::invalid_type(
                            "trace_context.tracestate must be a string or null",
                        )
                    })
                })
                .transpose()?;
            ish_data_plane::interceptors::TraceContext::parse(traceparent, tracestate)
                .map(Some)
                .map_err(|error| {
                    crate::ffi::invalid_argument(format!("Invalid trace context: {error}"))
                })
        }
    }
}

/// Parse the runner checkpoint controls from a normalized `agent.run` request.
/// The C ABI and native language adapters use this helper so checkpoint
/// validation and default execution fingerprints stay consistent.
pub fn validate_runner_checkpoint_controls(
    checkpoint_run_id: Option<&str>,
    checkpoint_resume: bool,
    checkpoint_fingerprint: Option<&str>,
) -> Result<(), String> {
    match checkpoint_run_id {
        Some(run_id) if run_id.trim().is_empty() || run_id.len() > 128 => {
            Err(crate::ffi::invalid_argument("checkpoint_run_id must be non-empty and at most 128 bytes"))
        }
        None if checkpoint_resume || checkpoint_fingerprint.is_some() => Err(crate::ffi::invalid_argument("checkpoint_run_id is required when resume_checkpoint or execution_fingerprint is set"),
        ),
        _ => Ok(()),
    }
}

/// Validate host runner call controls with the same rules at every binding.
pub fn validate_runner_execution_options(
    worker_id: &Value,
    timeout_seconds: Option<f64>,
) -> Result<(), String> {
    if !worker_id.is_null() && worker_id.as_i64().is_none() {
        return Err(invalid_type("worker_id must be an integer"));
    }
    if let Some(timeout) = timeout_seconds {
        if !timeout.is_finite() || timeout <= 0.0 {
            return Err(crate::ffi::invalid_argument(
                "timeout must be a positive finite number",
            ));
        }
    }
    Ok(())
}

/// The error for a response to a request that carries credentials (a bearer key, exporter
/// headers) when that response is a redirect: such clients follow none, so a 3xx is final and
/// names its status and target host:port, with the request URL redacted. `None` for any other
/// response.
pub(crate) fn redirect_refusal(response: &reqwest::Response) -> Option<String> {
    let status = response.status();
    if !status.is_redirection() {
        return None;
    }
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok());
    Some(ish_data_plane::http_wire::redirect_refused(
        status.as_u16(),
        response.url().as_str(),
        location,
    ))
}

/// The largest response `remote_agent.run` reads: a larger one is refused, not buffered.
const REMOTE_AGENT_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// How much of a failed response's body `remote_agent.run` repeats in its error.
const REMOTE_AGENT_ERROR_BODY_BYTES: usize = 512;

/// The body of a `remote_agent.run` response. A result (`succeeded`) over
/// [`REMOTE_AGENT_MAX_RESPONSE_BYTES`] is an error; of a failed response only the first
/// [`REMOTE_AGENT_ERROR_BODY_BYTES`] are read (whole characters), marked as cut when more came.
async fn remote_agent_body(
    mut response: reqwest::Response,
    succeeded: bool,
) -> Result<Vec<u8>, String> {
    let limit = if succeeded {
        REMOTE_AGENT_MAX_RESPONSE_BYTES
    } else {
        REMOTE_AGENT_ERROR_BODY_BYTES
    };
    let too_large = || format!("RemoteAgent response is larger than {limit} bytes");
    if succeeded
        && response
            .content_length()
            .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    loop {
        let chunk = response.chunk().await.map_err(|error| {
            ish_data_plane::http_wire::redact_error_text_to_origin(
                &ish_data_plane::http_wire::error_chain_text(&error),
                error.url().map(reqwest::Url::as_str),
            )
        })?;
        let Some(chunk) = chunk else {
            return Ok(body);
        };
        let room = limit - body.len();
        if chunk.len() <= room {
            body.extend_from_slice(&chunk);
            continue;
        }
        if succeeded {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk[..room]);
        // No half character at the cut, whatever came before it.
        if let Some(start) = body.iter().rposition(|byte| byte & 0xC0 != 0x80) {
            if std::str::from_utf8(&body[start..]).is_err_and(|error| error.error_len().is_none()) {
                body.truncate(start);
            }
        }
        body.extend_from_slice("… (truncated)".as_bytes());
        return Ok(body);
    }
}

/// Convert the optional OTel `export_timeout_ms` field (the one unit every SDK sends) to the
/// seconds expected by reqwest.
fn otel_exporter_timeout_seconds(args: &Value) -> f64 {
    let timeout_seconds = args
        .get("export_timeout_ms")
        .and_then(Value::as_f64)
        .map(|milliseconds| milliseconds / 1000.0)
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .unwrap_or(5.0);
    timeout_seconds.min(300.0)
}

pub fn runner_checkpoint_options(args: &Value) -> Result<Option<RunnerCheckpointOptions>, String> {
    let checkpoint_run_id = args.get("checkpoint_run_id").and_then(Value::as_str);
    let checkpoint_resume = args
        .get("resume_checkpoint")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let checkpoint_fingerprint = args
        .get("execution_fingerprint")
        .and_then(Value::as_str)
        .map(str::to_owned);
    validate_runner_checkpoint_controls(
        checkpoint_run_id,
        checkpoint_resume,
        checkpoint_fingerprint.as_deref(),
    )?;
    match checkpoint_run_id {
        Some(run_id) => {
            let derived = default_checkpoint_execution_fingerprint(args);
            Ok(Some(RunnerCheckpointOptions {
                run_id: run_id.to_string(),
                resume: checkpoint_resume,
                execution_fingerprint: checkpoint_fingerprint.unwrap_or(derived),
            }))
        }
        None => Ok(None),
    }
}

static ABI_OPERATION_SCHEMAS: OnceLock<Value> = OnceLock::new();

fn abi_operation_schemas() -> &'static Value {
    ABI_OPERATION_SCHEMAS.get_or_init(|| {
        let catalog: Value =
            serde_json::from_str(include_str!("../schemas/operation-schemas.json"))
                .expect("embedded ISH ABI operation schemas must be valid JSON");
        let errors = crate::abi::validate_operation_catalog(&catalog);
        assert!(
            errors.is_empty(),
            "embedded ISH ABI operation catalog is invalid: {}",
            errors.join("; ")
        );
        catalog
    })
}

use ish_models::schema_annotations::strip_provider_annotations;

/// JSON-configured tool adapter for language-neutral agent calls. A host SDK
/// can describe tools using a Rust core operation and schema without moving
/// agent loop or policy decisions into that SDK.
struct JsonOperationTool {
    name: String,
    description: String,
    operation: String,
    result_text_field: Option<String>,
    /// The field of the operation's data that holds the result as typed parts (text and images),
    /// handed to the model as they are; the text field is the fallback.
    result_parts_field: Option<String>,
    base_payload: Value,
    arguments_field: Option<String>,
    schema: Value,
    secret_paths: Vec<String>,
    approval_required: bool,
    approved_arguments: Arc<ParkingMutex<Vec<Value>>>,
    exposed: bool,
    handles_are_raw: bool,
    read_only: bool,
    declared_read_only: bool,
    return_direct: bool,
    parallel_safe: bool,
    mutates: bool,
    unfoldable: bool,
    unfold_strategy: Option<String>,
    skill_gate: Option<(crate::skills::SkillCatalog, String)>,
}

/// The JSON Schema of the parameters an operation tool's descriptor declares, in any of the forms a
/// descriptor has (`schema` as the ABI hands it out, `parameters` as a short form or as a schema);
/// a tool without either declares no parameters.
pub(crate) fn operation_tool_schema(descriptor: &Value) -> Result<Value, String> {
    let mut descriptor = descriptor.clone();
    agent_definition::expand_tool_parameters(&mut descriptor, "tool")?;
    Ok(descriptor
        .get("parameters")
        .cloned()
        .unwrap_or_else(|| json!({"type":"object","properties":{}})))
}

/// The operation payload of an operation-backed tool call: the model's object arguments (anything
/// else counts as no arguments) with the descriptor's fixed `base_payload` merged over them. Fixed
/// host configuration (for example a sandbox handle) takes precedence over model-generated values.
///
/// The model may set only the parameters the tool's schema (`parameters`) declares. An operation
/// reads host settings from the same payload (`web.fetch_page`'s `allow_private_hosts` and byte
/// and time limits, `skills.get`'s `skill_dir`, a sandbox `handle`), so a member the schema does
/// not declare is refused with an error the model can read, whatever the tool: host settings come
/// only from the host (`base_payload`), never from a tool call.
///
/// With an `arguments_field` (a dotted path such as `params.arguments`) the model's arguments are
/// not merged: they are placed, as one object, at that path inside a copy of `base_payload`. That
/// keeps model argument names from colliding with the fixed fields (an MCP tool may well take a
/// `name` or `handle` argument), so there the arguments go to the tool as they are.
pub(crate) fn operation_tool_payload(
    tool: &str,
    schema: &Value,
    base_payload: &Value,
    arguments_field: Option<&str>,
    arguments: &Value,
) -> Result<Value, String> {
    let Some(arguments) = ish_data_plane::tool_arguments::argument_object(arguments) else {
        return Err(format!("arguments of '{tool}' must be a JSON object"));
    };
    let base = base_payload.as_object().cloned().unwrap_or_default();
    let Some(field) = arguments_field.filter(|field| !field.is_empty()) else {
        let mut payload = ish_data_plane::tool_arguments::own_tool_arguments(
            tool,
            schema,
            Value::Object(arguments),
        )?
        .as_object()
        .cloned()
        .unwrap_or_default();
        payload.extend(base);
        return Ok(Value::Object(payload));
    };
    let mut payload = Value::Object(base);
    let mut slot = &mut payload;
    for part in field.split('.') {
        if !slot.is_object() {
            *slot = json!({});
        }
        slot = slot
            .as_object_mut()
            .expect("slot was just made an object")
            .entry(part.to_string())
            .or_insert(Value::Null);
    }
    *slot = Value::Object(arguments);
    Ok(payload)
}

/// The tool result text of an operation-backed tool: the `result_text_field` string of the
/// operation's data when the descriptor names one, otherwise the data as JSON text.
pub(crate) fn operation_tool_result_text(
    field: Option<&str>,
    data: &Value,
) -> Result<String, String> {
    match field {
        // A string, or a list of strings joined with ", " (a file listing).
        Some(field) => data
            .get(field)
            .and_then(|value| match value {
                Value::String(text) => Some(text.clone()),
                Value::Array(items) => items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .map(|items| items.join(", ")),
                _ => None,
            })
            .ok_or_else(|| format!("Core tool operation omitted text result field '{field}'")),
        None => Ok(data.to_string()),
    }
}

/// The operation an operation-backed tool descriptor runs; `agent.run` and `workflow.run_step` are
/// rejected because a tool cannot recursively start an agent run or a workflow step.
pub(crate) fn operation_tool_operation(spec: &Value) -> Result<&str, String> {
    let name = spec.get("name").and_then(Value::as_str).unwrap_or("");
    let operation = spec
        .get("operation")
        .and_then(Value::as_str)
        .filter(|operation| !operation.is_empty())
        .ok_or_else(|| format!("Rust operation tool '{name}' requires an operation"))?;
    if matches!(operation, "agent.run" | "workflow.run_step") {
        return Err(crate::ffi::invalid_argument(format!(
            "{operation} cannot recursively invoke itself as a tool"
        )));
    }
    Ok(operation)
}

/// Construct the shared Rust operation-backed tool used by every language
/// binding. `spec` follows the `agent.run` tool descriptor contract.
pub fn json_operation_tool(
    spec: &Value,
    approved_actions: &[Value],
) -> Result<Arc<dyn ToolBackend>, String> {
    json_operation_tool_with_skill_gate(spec, approved_actions, None)
}

pub fn json_operation_tool_with_skill_gate(
    spec: &Value,
    approved_actions: &[Value],
    skill_gate: Option<(crate::skills::SkillCatalog, String)>,
) -> Result<Arc<dyn ToolBackend>, String> {
    let name = spec
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or("Rust operation tool requires a non-empty name")?;
    let operation = operation_tool_operation(spec)?;
    request_walk::tool(spec, "tool")?;
    let secret_paths = spec
        .get("secret_inputs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let approval_required = spec
        .get("requires_approval")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let approved_arguments = approved_actions
        .iter()
        .filter(|action| action.get("name").and_then(Value::as_str) == Some(name))
        .filter_map(|action| action.get("arguments").cloned())
        .collect();
    let metadata = ish_data_plane::tool_backend::normalize_tool_execution_metadata(spec)?;
    Ok(Arc::new(JsonOperationTool {
        name: name.to_string(),
        description: spec
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        operation: operation.to_string(),
        result_text_field: spec
            .get("result_text_field")
            .and_then(Value::as_str)
            .map(str::to_string),
        result_parts_field: spec
            .get("result_parts_field")
            .and_then(Value::as_str)
            .map(str::to_string),
        base_payload: spec
            .get("base_payload")
            .cloned()
            .unwrap_or_else(|| json!({})),
        arguments_field: spec
            .get("arguments_field")
            .and_then(Value::as_str)
            .map(str::to_string),
        schema: operation_tool_schema(spec)?,
        secret_paths,
        approval_required,
        approved_arguments: Arc::new(ParkingMutex::new(approved_arguments)),
        exposed: spec
            .get("exposed_to_model")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        handles_are_raw: spec
            .get("raw_handles")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        read_only: metadata.read_only,
        declared_read_only: ish_data_plane::tool_backend::declared_read_only(spec),
        return_direct: spec
            .get("return_direct")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        parallel_safe: metadata.parallel_safe.unwrap_or(metadata.read_only),
        mutates: metadata.mutates,
        unfoldable: descriptor_unfoldable(spec),
        unfold_strategy: descriptor_unfold_strategy(spec),
        skill_gate,
    }))
}

/// A tool descriptor's `unfoldable`: the explicit boolean when set, otherwise the
/// `x-ish-unfoldable` marker of its `parameters` schema (the 0.1.2 adapters read the marker too).
fn descriptor_unfoldable(spec: &Value) -> bool {
    spec.get("unfoldable")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            spec.get("parameters")
                .is_some_and(ish_data_plane::tool_backend::schema_marks_unfoldable)
        })
}

/// A tool descriptor's `unfold_strategy`: the explicit string when set, otherwise the
/// `x-ish-unfold-strategy` marker of its `parameters` schema.
fn descriptor_unfold_strategy(spec: &Value) -> Option<String> {
    spec.get("unfold_strategy")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            spec.get("parameters")
                .and_then(ish_data_plane::tool_backend::schema_unfold_strategy)
        })
}

/// A share of the session turn whose callbacks an adapter calls.
type HostShare = Option<Arc<agent_host::TurnHost>>;

/// Adapter for a tool implemented in the host SDK. The callback contract is
/// deliberately synchronous and JSON-based so it can be implemented by any
/// C-ABI consumer; agent scheduling and lifecycle remain in the Rust runner.
struct HostCallbackTool {
    name: String,
    description: String,
    schema: Value,
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
    read_only: bool,
    /// The host said so itself: a tool that says nothing is treated as read-only by a run, never by a
    /// session's permissions.
    declared_read_only: bool,
    return_direct: bool,
    exposed: bool,
    approval_required: bool,
    secret_paths: Vec<String>,
    raw_handles: bool,
    parallel_safe: bool,
    mutates: bool,
    unfoldable: bool,
    unfold_strategy: Option<String>,
    skill_gate: Option<(crate::skills::SkillCatalog, String)>,
    approved_arguments: Arc<ParkingMutex<Vec<Value>>>,
    /// Set when the run declared `registered_tools`: a nonzero status with an
    /// empty result then reports the Rust-owned missing-callback text.
    rust_owned_missing_callback_error: bool,
    /// The host drives the staged lifecycle (`"staged": true`): every stage is one callback
    /// under [`TOOL_STAGE_CALLBACK_NAME`].
    staged: bool,
    /// The run's `tool_errors` is `"raise"`: every failure the host reports ends the run and names
    /// its callback, so the SDK raises the host's own exception. `"report"` (the default) shows a
    /// failure to the model unless Rust classifies it fatal.
    raise_errors: bool,
    /// An agent-callable workflow (agent.run `workflows`): its lifecycle events have entity type
    /// `workflow`.
    workflow: bool,
    /// Holds what `user_data` points to while a session turn uses it; `None` in a run.
    _keep: HostShare,
    /// The descriptor's `max_result_chars`, else the run's `max_tool_result_chars`.
    result_limit: ish_data_plane::tool_backend::ResultLimit,
}

/// Reserved host tool callback / completion handler name of one stage of a staged host tool.
pub const TOOL_STAGE_CALLBACK_NAME: &str = "__ish_tool_stage";

/// The token of one staged host tool invocation (`ish-inv-<n>`, never reused in a process): minted by Rust in
/// the `prepare` stage and carried by every later stage of the invocation.
pub(crate) fn mint_invocation_token() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!(
        "ish-inv-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// The text of a host tool's result. A host completes a tool request with the JSON of the value its tool
/// returned: a JSON string is the text itself, any other JSON value is its compact JSON text (`null`
/// included), so every SDK encodes the same way and Rust decides what the model reads. Text that is not
/// JSON is the host's bug and fails the call.
pub(crate) fn tool_result_text(name: &str, completion: &str) -> Result<String, String> {
    match parse_json_text(completion) {
        Ok(Value::String(text)) => Ok(text),
        Ok(value) => Ok(value.to_string()),
        Err(error) => Err(format!(
            "Host tool callback '{name}' completed with text that is not JSON ({}): a tool result is the JSON of its value",
            json_reason(&error)
        )),
    }
}

/// Classify the failure report `output` of host tool `tool` (callback `failure`, when the host named
/// it), once for every SDK and both plain and staged tools: see
/// [`ish_data_plane::host_error::classify_tool_failure`]. A request Rust abandoned because the run
/// was cancelled (`operation cancelled`, no host failure) ends the run with `stream_cancelled`.
pub(crate) fn classify_host_tool_failure(
    tool: &str,
    output: &str,
    failure: Option<u64>,
    raise: bool,
) -> ToolCallError {
    use ish_data_plane::host_error::{classify_tool_failure, HostError, ToolFailure};
    // The arguments the model wrote are the model's to correct: the host was not asked, and `tool_errors` decides as for any failed tool.
    if failure.is_none() && output == out_of_range_request() {
        return match classify_tool_failure(tool, &HostError::parse(OUT_OF_RANGE_NUMBER), raise) {
            ToolFailure::Recoverable(_) => ToolCallError::Recoverable(OUT_OF_RANGE_NUMBER.into()),
            ToolFailure::Fatal {
                code,
                error,
                details,
            } => ToolCallError::Fatal(host_failure::fatal(
                None,
                "tool",
                Some(tool),
                code,
                error,
                details,
            )),
        };
    }
    // An answer of the host Rust refused to take ends the run with that code.
    if failure.is_none() && output == out_of_range_answer() {
        let refusal = host_failure::host_code_envelope("decode_failed", json!({}));
        return ToolCallError::Fatal(host_failure::fatal(
            None,
            "tool",
            Some(tool),
            refusal["code"].as_str().unwrap_or_default().to_owned(),
            refusal["error"].as_str().unwrap_or_default().to_owned(),
            Default::default(),
        ));
    }
    let mut parsed = host_failure::host_error(output);
    if failure.is_none() && parsed.code.is_none() && parsed.message == completion::CANCELLED {
        parsed.code = Some(ish_data_plane::host_error::STREAM_CANCELLED.into());
    }
    // Rust's own error of a function that missed its deadline: a run that raises tool errors ends with its code.
    if raise
        && failure.is_none()
        && parsed.code.is_none()
        && parsed
            .message
            .starts_with(completion::HANDLER_TIMEOUT_PREFIX)
    {
        let details = serde_json::Map::from_iter([("message".into(), json!(parsed.message))]);
        return ToolCallError::Fatal(host_failure::fatal(
            None,
            "tool",
            Some(tool),
            "handler_timeout".into(),
            parsed.message,
            details,
        ));
    }
    match classify_tool_failure(tool, &parsed, raise) {
        ToolFailure::Recoverable(_) => ToolCallError::Recoverable(parsed.message),
        ToolFailure::Fatal {
            code,
            error,
            details,
        } => ToolCallError::Fatal(host_failure::fatal(
            failure,
            "tool",
            Some(tool),
            code,
            error,
            details,
        )),
    }
}

impl HostCallbackTool {
    /// The error of a failed host tool callback: its report `output` parsed and classified once
    /// ([`ish_data_plane::host_error`]). A failure the model sees is its message (the runner shows
    /// `Error executing tool '<name>': <message>`); a fatal one carries its code, text and details to
    /// the run's envelope through its callback id (see [`host_failure`]).
    fn host_failure(&self, output: &str, failure: Option<u64>) -> ToolCallError {
        classify_host_tool_failure(&self.name, output, failure, self.raise_errors)
    }

    /// One stage request. A nonzero host status is classified as every host tool failure.
    async fn stage(
        &self,
        stage: &str,
        invocation: Option<&PreparedToolInvocation>,
        arguments: Option<&Value>,
        extra: Option<(&str, Value)>,
    ) -> Result<String, ToolCallError> {
        let mut request = json!({
            "stage": stage,
            "tool": self.name,
            "token": invocation.and_then(|i| i.adapter_token.clone()),
            "arguments": arguments
                .or(invocation.map(|i| &i.arguments))
                .cloned()
                .unwrap_or(Value::Null),
        });
        if let Some((key, value)) = extra {
            request[key] = value;
        }
        let (status, output, failure) = call_host_tool_callback(
            self.callback,
            self.release,
            self.user_data,
            TOOL_STAGE_CALLBACK_NAME,
            request.to_string(),
            true,
        )
        .await
        .map_err(ToolCallError::Fatal)?;
        if status == 0 {
            Ok(output)
        } else {
            Err(self.host_failure(&output, failure))
        }
    }

    fn stage_output(text: &str) -> Result<String, ToolCallError> {
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => match map.get("output") {
                Some(Value::String(output)) => Ok(output.clone()),
                _ => Err(ToolCallError::Fatal(
                    "Staged host tool stage result must be {\"output\": <string>}".into(),
                )),
            },
            Ok(Value::String(output)) => Ok(output),
            _ => Err(ToolCallError::Fatal(
                "Staged host tool stage result must be {\"output\": <string>}".into(),
            )),
        }
    }
}

// The C ABI contract requires callback state to be safe for concurrent calls.
unsafe impl Send for HostCallbackTool {}
unsafe impl Sync for HostCallbackTool {}

/// The context a lifecycle hook's result describes, or `None` when the result changes nothing. A hook returns the
/// plain JSON of what it wants changed: `null` (or anything that is not an object) is no change, and an object
/// overrides the members of `current` it names (members it leaves out keep their value), so a host never has to
/// rebuild the whole context. A message in a payload (`messages`) without a role is a `user` message. Opaque
/// markers a host left in a payload (`{"__ish_opaque__": ...}`) are plain JSON to Rust and come back unchanged.
pub(crate) fn lifecycle_replacement(
    current: &crate::interceptors::LifecycleContext,
    result_text: &str,
) -> Result<Option<crate::interceptors::LifecycleContext>, String> {
    let result: Value = parse_json_text(result_text)
        .map_err(|error| format!("Invalid lifecycle context JSON: {error}"))?;
    let Value::Object(changes) = result else {
        return Ok(None);
    };
    let mut merged = serde_json::to_value(current).map_err(|error| error.to_string())?;
    if let Some(object) = merged.as_object_mut() {
        for (key, value) in changes {
            object.insert(key, value);
        }
        for payload in ["input_payload", "output_payload"] {
            if let Some(Value::Array(messages)) = object
                .get_mut(payload)
                .and_then(|value| value.get_mut("messages"))
            {
                for message in messages.iter_mut().filter_map(Value::as_object_mut) {
                    let missing = message
                        .get("role")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty);
                    if missing {
                        message.insert("role".into(), json!("user"));
                    }
                }
            }
        }
    }
    serde_json::from_value(merged)
        .map(Some)
        .map_err(|error| format!("Invalid lifecycle context JSON: {error}"))
}

/// Reserved host tool callback name for host-executed subagents.
pub use crate::engine::subagents::HOST_SUBAGENT_CALLBACK_NAME;

/// Reserved host tool callback name of one host persistence hook call (`host_persistence`).
pub(crate) const HOST_PERSISTENCE_CALLBACK_NAME: &str = "__ish_host_persistence";
/// One error text for native subagents combined with a host `task` tool.
pub use crate::engine::subagents::MIXED_SUBAGENTS_ERROR;

/// Whether a run's `tool_errors` is `"raise"`: a failed host tool then ends the run and the SDK
/// raises the host's own exception. `"report"`, the default for every SDK, shows the failure to
/// the model as the tool result.
fn raise_tool_errors(request: &Value) -> Result<bool, String> {
    match request.get("tool_errors") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::String(mode)) if mode == "report" => Ok(false),
        Some(Value::String(mode)) if mode == "raise" => Ok(true),
        Some(_) => Err(crate::ffi::invalid_argument(
            "tool_errors must be \"report\" or \"raise\"",
        )),
    }
}

/// Gives every number of `value` the kind its tool's declared parameter schema names, so a host receives the same
/// number type in every SDK whatever the model's literal was: `number` is always written with a fraction part
/// (`150` becomes `150.0`), `integer` always without (`150.0` becomes `150`). A value the schema does not describe is
/// left as it is.
/// A tool descriptor Rust hands back always names its `description` and `parameters`: an absent or null description is empty
/// text and absent parameters are the MCP `inputSchema` when the tool has one, else an empty object.
pub(crate) fn complete_tool_descriptor(mut descriptor: Value) -> Value {
    if let Some(object) = descriptor.as_object_mut() {
        if !object.get("description").is_some_and(Value::is_string) {
            object.insert("description".into(), Value::String(String::new()));
        }
        if !object.get("parameters").is_some_and(Value::is_object) {
            let schema = object
                .get("inputSchema")
                .filter(|schema| schema.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            object.insert("parameters".into(), schema);
        }
    }
    descriptor
}

fn declared_numbers(value: &mut Value, schema: &Value) {
    let types: Vec<&str> = match schema.get("type") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    match value {
        Value::Number(number) => {
            if types.contains(&"number") && !types.contains(&"integer") {
                if let Some(float) = number.as_f64() {
                    *value = json!(float);
                }
            } else if types.contains(&"integer") && !types.contains(&"number") {
                if let Some(float) = number.as_f64() {
                    if number.is_f64() && float.fract() == 0.0 && float.abs() < 9.0e15 {
                        *value = json!(float as i64);
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for item in items {
                    declared_numbers(item, item_schema);
                }
            }
        }
        Value::Object(members) => {
            let properties = schema.get("properties").and_then(Value::as_object);
            let extra = schema.get("additionalProperties").filter(|v| v.is_object());
            for (key, member) in members.iter_mut() {
                if let Some(member_schema) = properties.and_then(|p| p.get(key)).or(extra) {
                    declared_numbers(member, member_schema);
                }
            }
        }
        _ => {}
    }
}

/// Error text for a tool descriptor the host callback cannot service.
pub fn missing_tool_callback_error(name: &str) -> String {
    format!("no callback registered for tool '{name}'")
}

/// Prefix of a refused-delegation error; `error_envelope` turns the JSON that
/// follows into `error`, `code` and `details`.
const SUBAGENT_GUARD_ERROR_PREFIX: &str = "ISH_SUBAGENT_GUARD:";

fn delegation_refusal_error(refusal: &crate::engine::subagents::DelegationRefusal) -> String {
    format!(
        "{SUBAGENT_GUARD_ERROR_PREFIX}{}",
        serde_json::to_string(refusal).unwrap_or_default()
    )
}

/// Call the host tool callback once on a dedicated native thread and copy its
/// result. Returns the callback status, the result text and, for a failure the host
/// named, its callback id (noted, not yet attached to the text: the caller tags the
/// error only where the failure can end the call; see [`host_failure`]).
async fn call_host_tool_callback(
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
    name: &str,
    arguments: String,
    awaited_through_cancel: bool,
) -> Result<(i32, String, Option<u64>), String> {
    let kind = if name == HOST_SUBAGENT_CALLBACK_NAME {
        "host_subagent"
    } else {
        "tool"
    };
    let tool_name = name.to_owned();
    let name = CString::new(name).map_err(|error| format!("Invalid host tool name: {error}"))?;
    let arguments =
        CString::new(arguments).map_err(|error| format!("Invalid host tool arguments: {error}"))?;
    // Keep foreign host callbacks off Tokio workers. A dedicated native
    // thread also avoids leaving Tokio runtime TLS attached to threads that
    // a host runtime (notably Go's cgo bridge on Windows) temporarily adopts.
    run_on_host_callback_thread_for("ish-host-tool-callback", user_data, move || {
        // A completion-mode host keeps waiting for this request after the run's token fires.
        completion::AWAITED_THROUGH_CANCEL.with(|flag| flag.set(awaited_through_cancel));
        let mut result = std::ptr::null();
        // SAFETY: the ABI contract requires callback state to outlive the entry point's call, and
        // a classic run waits for this thread before it returns (see `host_callback_threads`).
        let status = unsafe {
            callback(
                name.as_ptr(),
                arguments.as_ptr(),
                &mut result,
                user_data as *mut c_void,
            )
        };
        if result.is_null() {
            return Err(format!(
                "Host tool callback returned a null result (status {status})"
            ));
        }
        // SAFETY: the host owns the NUL-terminated result until release.
        let output = unsafe { CStr::from_ptr(result) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: release receives the exact pointer returned by callback.
        unsafe { release(result, user_data as *mut c_void) };
        let failure = if status == 0 {
            None
        } else {
            host_failure::take_noted(kind, Some(&tool_name))
        };
        Ok((status, output, failure))
    })
    .await?
}

/// Runs a host-executed subagent through the host tool callback under
/// [`HOST_SUBAGENT_CALLBACK_NAME`].
struct CHostSubagentInvoker {
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
    /// Holds what `user_data` points to while a session turn uses it; `None` in a run.
    _keep: HostShare,
}

// The C ABI contract requires callback state to be safe for concurrent calls.
unsafe impl Send for CHostSubagentInvoker {}
unsafe impl Sync for CHostSubagentInvoker {}

#[async_trait]
impl crate::engine::subagents::HostSubagentInvoker for CHostSubagentInvoker {
    async fn invoke(
        &self,
        invocation: crate::engine::subagents::HostSubagentInvocation,
    ) -> Result<String, ToolCallError> {
        // A delegation that closes a cycle is refused before the host runs anything, and the
        // refusal (code subagent_cycle) ends every enclosing run, as a refused depth does.
        let delegation = &invocation.delegation;
        let guard = crate::engine::subagents::check_recursion_guard(
            &invocation.subagent_name,
            delegation.depth,
            &delegation.chain,
            i64::MAX,
        );
        if let Some(refusal) = crate::engine::subagents::delegation_refusal(
            &guard,
            delegation.max_depth,
            &invocation.subagent_name,
        ) {
            let mut details = json!({"depth": refusal.depth, "max_depth": refusal.max_depth, "chain": refusal.chain});
            if let Some(target_agent) = &refusal.target_agent {
                details["target_agent"] = json!(target_agent);
            }
            let report = json!({"type": "Error", "message": refusal.message, "code": refusal.code, "details": details});
            return Err(classify_host_tool_failure(
                HOST_SUBAGENT_CALLBACK_NAME,
                &report.to_string(),
                None,
                false,
            ));
        }
        let arguments = serde_json::to_string(&invocation)
            .map_err(|error| ToolCallError::from_legacy(error.to_string()))?;
        let (status, output, failure) = call_host_tool_callback(
            self.callback,
            self.release,
            self.user_data,
            HOST_SUBAGENT_CALLBACK_NAME,
            arguments,
            false,
        )
        .await
        .map_err(ToolCallError::from_legacy)?;
        if status == 0 {
            tool_result_text(HOST_SUBAGENT_CALLBACK_NAME, &output)
                .map_err(ToolCallError::from_legacy)
        } else {
            // Classified as every host tool failure.
            Err(classify_host_tool_failure(
                HOST_SUBAGENT_CALLBACK_NAME,
                &output,
                failure,
                false,
            ))
        }
    }
}

/// An agent run request after shared planning.
pub struct PlannedAgentRun {
    /// The request with `tools`, `subagents` and `system_prompt` replaced by
    /// the planned values.
    pub request: Value,
    /// Whether the run is in read-only mode: the sandbox the agent works in was created read-only.
    pub(crate) read_only: bool,
    /// The `host_subagents` descriptors when the request declares any. Its
    /// presence selects Rust-owned host subagent dispatch for the `task` tool.
    pub host_subagents: Option<Value>,
    /// This run's position in the delegation chain.
    pub delegation: crate::engine::subagents::DelegationState,
}

impl PlannedAgentRun {
    /// Whether the planned descriptor is the Rust-dispatched host `task` tool.
    pub fn is_host_dispatch_tool(&self, tool: &Value) -> bool {
        self.host_subagents.is_some()
            && tool.get("name").and_then(Value::as_str) == Some("task")
            && tool
                .get("operation")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
    }

    /// Build the host `task` dispatch tool for the planned descriptor.
    pub fn host_dispatch_tool(
        &self,
        tool: &Value,
        invoker: Arc<dyn crate::engine::subagents::HostSubagentInvoker>,
    ) -> Result<Arc<dyn ToolBackend>, String> {
        let descriptors = self
            .host_subagents
            .as_ref()
            .ok_or("This run declares no host subagents")?;
        let options = crate::engine::subagents::HostDispatchToolOptions::from_descriptor(
            tool,
            self.request
                .get("approved_actions")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        )
        .map_err(caller_mistake)?;
        crate::engine::subagents::build_host_dispatch_tool(
            descriptors,
            invoker,
            &self.delegation,
            self.request
                .get("pass_by_reference")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            options,
        )
        .map_err(caller_mistake)?
        .ok_or_else(|| "This run declares no host subagents".to_string())
    }
}

/// Plan an agent request exactly as `agent.request.plan` does. Bindings that
/// build their own runner call this instead of re-entering the JSON ABI.
pub fn plan_agent_run_request(
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Result<Value, String> {
    agent_request::plan_agent_request(args, reg)
}

/// The request with `operation`, `base_payload`, `arguments_field`, `result_text_field` and
/// `result_parts_field` removed from every tool
/// whose name is listed in `registered_tools`; `None` when no tool is affected.
fn host_served_operation_tools(args: &Value) -> Option<Value> {
    let registered: Vec<&str> = args
        .get("registered_tools")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let is_host_served = |tool: &Value| {
        tool.get("operation")
            .and_then(Value::as_str)
            .is_some_and(|operation| !operation.is_empty())
            && tool
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| registered.contains(&name))
    };
    if !args.get("tools")?.as_array()?.iter().any(is_host_served) {
        return None;
    }
    let mut stripped = args.clone();
    for tool in stripped["tools"].as_array_mut()?.iter_mut() {
        if is_host_served(tool) {
            if let Some(object) = tool.as_object_mut() {
                for key in [
                    "operation",
                    "base_payload",
                    "arguments_field",
                    "result_text_field",
                    "result_parts_field",
                ] {
                    object.remove(key);
                }
            }
        }
    }
    Some(stripped)
}

/// A run's sandbox tools that can store a capped output (`bash`, `grep`, `glob`, `ls`) leave the
/// model a path to the full output. When the run has neither that sandbox's `bash` nor its `read`,
/// the sandbox's output-folder `read` is mounted (as `LocalSandbox::mount_output_reader` does), so
/// the path is always reachable. A host or MCP tool that happens to be called `read` does not
/// count: the reader then takes the first free name of `read_output`, `read_output_2`,
/// `read_output_3`, ... (free of every tool and subagent name of the run). Returns the sandbox
/// handle and the reader's name, `None` when no reader is mounted.
fn output_reader_plan(args: &Value, reg: &UniversalHandleRegistry) -> Option<(String, String)> {
    let planned = args
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    fn operation(tool: &Value) -> &str {
        tool.get("operation").and_then(Value::as_str).unwrap_or("")
    }
    let handle_of = |tool: &'_ Value| -> Option<String> {
        tool.pointer("/base_payload/handle")
            .and_then(Value::as_str)
            .filter(|handle| reg.sandboxes.contains_key(*handle))
            .map(str::to_string)
    };
    let handle = planned
        .iter()
        .filter(|tool| {
            matches!(
                operation(tool),
                "sandbox.bash" | "sandbox.grep" | "sandbox.glob" | "sandbox.ls"
            )
        })
        .find_map(&handle_of)?;
    let has_own_reader = planned.iter().any(|tool| {
        matches!(operation(tool), "sandbox.bash" | "sandbox.read")
            && handle_of(tool).as_deref() == Some(handle.as_str())
    });
    if has_own_reader {
        return None;
    }
    let taken: std::collections::HashSet<&str> = planned
        .iter()
        .chain(
            args.get("subagents")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        )
        .filter_map(|entry| entry.get("name").and_then(Value::as_str))
        .collect();
    let name = std::iter::once("read".to_string())
        .chain(std::iter::once("read_output".to_string()))
        .chain((2..).map(|n| format!("read_output_{n}")))
        .find(|name| !taken.contains(name.as_str()))?;
    Some((handle, name))
}

/// `args` with the name of the run's output-folder reader given to the sandbox tools that store
/// capped outputs (`output_reader` in their fixed payload), so the omission marker of their results
/// names the reader that exists in this run. `None` when the run mounts no reader or it is `read`.
/// Call it before the run's tools are built from `args`.
pub(crate) fn name_output_reader(args: &Value, reg: &UniversalHandleRegistry) -> Option<Value> {
    let (handle, name) = output_reader_plan(args, reg)?;
    if name == "read" {
        return None;
    }
    let mut named = args.clone();
    for tool in named
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let ours = matches!(
            tool.get("operation").and_then(Value::as_str),
            Some("sandbox.bash" | "sandbox.grep" | "sandbox.glob" | "sandbox.ls")
        ) && tool.pointer("/base_payload/handle").and_then(Value::as_str)
            == Some(handle.as_str());
        if let Some(base) = tool
            .get_mut("base_payload")
            .and_then(Value::as_object_mut)
            .filter(|_| ours)
        {
            base.insert("output_reader".into(), Value::String(name.clone()));
        }
    }
    Some(named)
}

/// Mounts the run's output-folder reader ([`output_reader_plan`]). Every path that builds a run's
/// or a session turn's backends from the planned request calls [`name_output_reader`] before
/// building them and this once after.
pub(crate) fn mount_output_readers(
    args: &Value,
    reg: &UniversalHandleRegistry,
    tools: &mut Vec<Arc<dyn ToolBackend>>,
) {
    let Some((handle, name)) = output_reader_plan(args, reg) else {
        return;
    };
    if tools.iter().any(|tool| tool.name() == name) {
        return;
    }
    if let Some(sandbox) = reg.sandboxes.get(&handle) {
        tools.push(sandbox.output_reader(&name));
    }
}

/// The tools a run's native children choose from: the run's own and, with `tool_toggles.subagents`,
/// the sandbox's read-only ones the run itself does not mount (the explorer's and verifier's).
pub(crate) fn subagent_tools(
    args: &Value,
    reg: &UniversalHandleRegistry,
    tools: &[Arc<dyn ToolBackend>],
) -> Vec<Arc<dyn ToolBackend>> {
    let mut available = tools.to_vec();
    if args
        .pointer("/tool_toggles/subagents")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return available;
    }
    let sandbox =
        agent_request::workspace_sandbox(args).and_then(|handle| reg.sandboxes.get(handle));
    if let Some(sandbox) = sandbox {
        let read_only = crate::caps::ToolSelection {
            read_only_mode: true,
            ..Default::default()
        };
        for tool in sandbox.coding_tools(&read_only).tools {
            if !available.iter().any(|given| given.name() == tool.name()) {
                available.push(tool);
            }
        }
    }
    available
}

/// Plan a normalised `agent.run` request and apply the checks that precede the
/// first model call: `registered_tools` and `delegation`. Shared by the C ABI,
/// the Node addon and the Python extension.
pub fn plan_agent_run(
    normalized_args: &Value,
    reg: &UniversalHandleRegistry,
) -> Result<PlannedAgentRun, String> {
    // A tool the host lists in `registered_tools` is served by the host even when its
    // descriptor also names a Rust `operation`: the operation is dropped, so a host may forward
    // descriptors untouched.
    // The run's mode is read before that: a tool the host serves still names the sandbox it is of.
    let read_only = agent_request::read_only_run(normalized_args, reg);
    let host_served = host_served_operation_tools(normalized_args);
    let normalized_args = host_served.as_ref().unwrap_or(normalized_args);
    let planned = agent_request::plan_agent_request_in_mode(normalized_args, reg, read_only)?;
    let mut request = normalized_args.clone();
    let mut startup_warnings = Vec::new();
    let mut skill_warnings = Vec::new();
    if let Some(object) = request.as_object_mut() {
        if let Some(left_out) = object.remove(agent_definition::SKILL_WARNINGS) {
            skill_warnings = serde_json::from_value::<Vec<crate::types::Warning>>(left_out)
                .map_err(|error| error.to_string())?;
        }
        object.insert("tools".into(), planned["tools"].clone());
        object.insert("subagents".into(), planned["subagents"].clone());
        object.insert("instructions".into(), planned["instructions"].clone());
        // The planned tools already carry the workflows (entity type `workflow`).
        object.remove("workflows");
        object.remove("startup_warnings");
    }
    if request.is_object() {
        startup_warnings = agent_request::mount_rules(&mut request, read_only);
    }
    startup_warnings.extend(skill_warnings);
    startup_warnings.extend(agent_request::instruction_warnings(&request, reg));
    // Rust's own words to the run (`RunnerConfig::startup_warnings`), never the caller's.
    if !startup_warnings.is_empty() {
        request["startup_warnings"] = json!(startup_warnings);
    }
    let host_subagents = request
        .get("host_subagents")
        .filter(|value| value.as_array().is_some_and(|items| !items.is_empty()))
        .filter(|_| !read_only)
        .cloned();
    if let Some(registered) = request
        .get("registered_tools")
        .filter(|value| !value.is_null())
    {
        let registered = registered
            .as_array()
            .and_then(|items| items.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
            .ok_or_else(|| {
                crate::ffi::invalid_type("registered_tools must be an array of strings")
            })?;
        for tool in request
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
            let has_operation = tool
                .get("operation")
                .and_then(Value::as_str)
                .is_some_and(|operation| !operation.is_empty());
            let host_dispatch = host_subagents.is_some() && name == "task";
            if !has_operation && !host_dispatch && !registered.contains(&name) {
                return Err(missing_tool_callback_error(name));
            }
        }
    }
    let agent_name = request
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_AGENT_NAME);
    let delegation = crate::engine::subagents::run_delegation_state(
        agent_name,
        request.get("delegation"),
        request.get("max_depth").and_then(Value::as_i64),
    )
    .map_err(|refusal| delegation_refusal_error(&refusal))?;
    Ok(PlannedAgentRun {
        request,
        read_only,
        host_subagents,
        delegation,
    })
}

#[async_trait]
impl ToolBackend for HostCallbackTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn declared_read_only(&self) -> bool {
        self.declared_read_only
    }
    fn host_function(&self) -> Option<bool> {
        Some(self.declared_read_only)
    }
    fn result_limit(&self) -> ish_data_plane::tool_backend::ResultLimit {
        self.result_limit
    }
    fn return_direct(&self) -> bool {
        self.return_direct
    }
    fn lifecycle_entity(&self) -> crate::interceptors::LifecycleEntity {
        if self.workflow {
            crate::interceptors::LifecycleEntity::Workflow
        } else {
            crate::interceptors::LifecycleEntity::Tool
        }
    }
    fn exposed_to_model(&self) -> bool {
        self.exposed
    }

    fn available_to_model(&self) -> bool {
        self.skill_gate.as_ref().is_none_or(|(catalog, name)| {
            catalog.active_skills().iter().any(|active| active == name)
        })
    }
    fn requires_approval(&self) -> Result<bool, String> {
        Ok(self.approval_required)
    }
    fn approval_granted(&self) -> bool {
        false
    }
    fn approval_granted_for(&self, arguments: &Value) -> bool {
        let mut approved = self.approved_arguments.lock();
        if let Some(index) = approved.iter().position(|value| value == arguments) {
            approved.remove(index);
            true
        } else {
            false
        }
    }
    fn secret_input_paths(&self) -> Vec<String> {
        self.secret_paths.clone()
    }
    fn raw_handles(&self) -> bool {
        self.raw_handles
    }
    fn parallel_safe(&self) -> bool {
        self.parallel_safe
    }
    fn mutates(&self) -> bool {
        self.mutates
    }

    fn is_unfoldable(&self) -> bool {
        self.unfoldable
    }

    fn unfold_strategy(&self) -> Option<String> {
        self.unfold_strategy.clone()
    }
    /// A cancelled run stops waiting at once only for a host tool the application declared read-only;
    /// the host still receives the cancellation (the run's token, or `__ish_cancel` for the pending
    /// completion-mode request) and the late result is discarded. A tool that declares nothing may have
    /// changed something, so like one that declares a change it gets the grace, and its result is kept.
    /// A staged tool keeps its lifecycle, so its stages always run to completion.
    fn cancellation_interrupts_in_flight(&self) -> bool {
        self.declared_read_only && !self.staged
    }

    fn uses_staged_invocation(&self) -> bool {
        self.staged
    }

    async fn prepare_invocation(
        &self,
        arguments: Value,
    ) -> Result<PreparedToolInvocation, ToolCallError> {
        if !self.staged {
            return Ok(PreparedToolInvocation {
                arguments,
                adapter_token: None,
            });
        }
        // Rust mints the invocation token and sends it with the prepare request; the host keeps its
        // invocation state under it and every later stage of this invocation carries it back.
        let token = mint_invocation_token();
        let text = self
            .stage(
                "prepare",
                None,
                Some(&arguments),
                Some(("token", Value::String(token.clone()))),
            )
            .await?;
        // Not JSON is not "no change": the arguments the host meant to prepare would be lost.
        let reply = parse_host_json(&text).map_err(|error| {
            ToolCallError::Fatal(format!(
                "Staged host tool prepare result must be JSON: {error}"
            ))
        })?;
        Ok(PreparedToolInvocation {
            arguments: reply.get("arguments").cloned().unwrap_or(arguments),
            adapter_token: Some(token),
        })
    }

    async fn normalize_invocation(
        &self,
        invocation: &PreparedToolInvocation,
    ) -> Result<(), ToolCallError> {
        if self.staged {
            self.stage("normalize", Some(invocation), None, None)
                .await?;
        }
        Ok(())
    }

    async fn before_invocation(
        &self,
        invocation: &PreparedToolInvocation,
    ) -> Result<(), ToolCallError> {
        if self.staged {
            self.stage("before", Some(invocation), None, None).await?;
        }
        Ok(())
    }

    async fn invoke_prepared(
        &self,
        invocation: &PreparedToolInvocation,
    ) -> Result<String, ToolCallError> {
        if !self.staged {
            return self.call_classified(invocation.arguments.clone()).await;
        }
        let text = self.stage("invoke", Some(invocation), None, None).await?;
        Self::stage_output(&text)
    }

    async fn after_invocation(
        &self,
        invocation: &PreparedToolInvocation,
        output: String,
    ) -> Result<String, ToolCallError> {
        if !self.staged {
            return Ok(output);
        }
        let text = self
            .stage(
                "after",
                Some(invocation),
                None,
                Some(("output", Value::String(output))),
            )
            .await?;
        Self::stage_output(&text)
    }

    async fn discard_invocation(&self, invocation: &PreparedToolInvocation) {
        if self.staged {
            let _ = self.stage("discard", Some(invocation), None, None).await;
        }
    }

    async fn finish_tool_output(&self, publish: bool) -> Result<(), String> {
        if self.staged {
            self.stage(
                "finish",
                None,
                None,
                Some(("publish", Value::Bool(publish))),
            )
            .await
            .map_err(|error| match error {
                ToolCallError::Recoverable(m)
                | ToolCallError::RecoverableObservation(m)
                | ToolCallError::NotStarted(m)
                | ToolCallError::Fatal(m) => m,
            })?;
        }
        Ok(())
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        if self.staged {
            let run = async {
                let invocation = self.prepare_invocation(arguments).await?;
                let result = async {
                    self.normalize_invocation(&invocation).await?;
                    self.before_invocation(&invocation).await?;
                    let output = self.invoke_prepared(&invocation).await?;
                    self.after_invocation(&invocation, output).await
                }
                .await;
                if result.is_err() {
                    self.discard_invocation(&invocation).await;
                }
                result
            };
            return run.await.map_err(|error| match error {
                ToolCallError::Recoverable(m)
                | ToolCallError::RecoverableObservation(m)
                | ToolCallError::NotStarted(m)
                | ToolCallError::Fatal(m) => m,
            });
        }
        self.call_plain(arguments)
            .await
            .map_err(|error| match error {
                ToolCallError::Recoverable(m)
                | ToolCallError::RecoverableObservation(m)
                | ToolCallError::NotStarted(m)
                | ToolCallError::Fatal(m) => m,
            })
    }

    async fn call_classified(&self, mut arguments: Value) -> Result<String, ToolCallError> {
        declared_numbers(&mut arguments, &self.schema);
        if self.staged {
            let invocation = self.prepare_invocation(arguments).await?;
            let result = async {
                self.normalize_invocation(&invocation).await?;
                self.before_invocation(&invocation).await?;
                let output = self.invoke_prepared(&invocation).await?;
                self.after_invocation(&invocation, output).await
            }
            .await;
            if result.is_err() {
                self.discard_invocation(&invocation).await;
            }
            return result;
        }
        self.call_plain(arguments).await
    }
}

impl HostCallbackTool {
    /// One plain (unstaged) tool callback. A nonzero status is a host tool failure, classified once
    /// ([`classify_host_tool_failure`]).
    async fn call_plain(&self, mut arguments: Value) -> Result<String, ToolCallError> {
        declared_numbers(&mut arguments, &self.schema);
        let (status, output, failure) = call_host_tool_callback(
            self.callback,
            self.release,
            self.user_data,
            &self.name,
            arguments.to_string(),
            !self.cancellation_interrupts_in_flight(),
        )
        .await
        .map_err(ToolCallError::Fatal)?;
        if status == 0 {
            tool_result_text(&self.name, &output).map_err(ToolCallError::Fatal)
        } else if output.is_empty() && self.rust_owned_missing_callback_error {
            Err(ToolCallError::Recoverable(missing_tool_callback_error(
                &self.name,
            )))
        } else if status == completion::TOOL_NEVER_STARTED
            && self.callback as usize == completion::tool_trampoline as *const () as usize
        {
            Err(ToolCallError::NotStarted(
                crate::engine::batch::CANCELLED_BEFORE_START.into(),
            ))
        } else {
            Err(self.host_failure(&output, failure))
        }
    }
}

#[cfg(test)]
mod host_tool_callback_tests {
    use super::*;

    #[test]
    fn tool_arguments_carry_the_number_kind_their_schema_declares() {
        let schema = json!({"type": "object", "properties": {
            "ratio": {"type": "number"}, "count": {"type": "integer"},
            "list": {"type": "array", "items": {"type": "number"}},
            "nested": {"type": "object", "properties": {"x": {"type": "number"}}},
            "free": {}}});
        let mut arguments =
            json!({"ratio": 150, "count": 3.0, "list": [1, 2.5], "nested": {"x": 7}, "free": 5});
        declared_numbers(&mut arguments, &schema);
        assert_eq!(
            arguments.to_string(),
            r#"{"ratio":150.0,"count":3,"list":[1.0,2.5],"nested":{"x":7.0},"free":5}"#
        );
    }

    #[test]
    fn host_tool_failures_are_classified_from_the_structured_report() {
        // Report mode: the message only; the runner adds `Error executing tool '<name>': `.
        assert_eq!(
            classify_host_tool_failure(
                "t",
                r#"{"type":"ValueError","message":"no such file 'x'"}"#,
                None,
                false
            ),
            ToolCallError::Recoverable("no such file 'x'".into())
        );
        // Class names in plain text are never markers.
        for text in [
            "PermissionError: Port 80 is restricted",
            "FatalPythonError: x",
            "ApprovalRequired: y",
        ] {
            assert_eq!(
                classify_host_tool_failure("t", text, None, false),
                ToolCallError::Recoverable(text.into())
            );
        }
        // A function that missed its deadline: a run that raises tool errors ends with that code, the model
        // reads it otherwise, and a host's own text that looks like it (it has a callback id) stays the host's.
        let timeout = "HandlerTimeout: host callback 't' did not complete within 5 ms";
        assert_eq!(
            classify_host_tool_failure("t", timeout, None, false),
            ToolCallError::Recoverable(timeout.into())
        );
        for (failure, code) in [
            (None, "handler_timeout"),
            (Some(9_300_002), "host_callback_failed"),
        ] {
            if let Some(id) = failure {
                host_failure::note(id, "tool", Some("t"));
            }
            let ToolCallError::Fatal(raised) =
                classify_host_tool_failure("t", timeout, failure, true)
            else {
                panic!("a raised failure is fatal");
            };
            let envelope = error_envelope(format!("ToolExecutionError: {raised}"));
            assert_eq!(envelope["code"], code, "{envelope}");
            assert_eq!(envelope["details"]["message"], timeout, "{envelope}");
        }
        // A cancelled request Rust abandoned ends the run as cancelled.
        let ToolCallError::Fatal(cancelled) =
            classify_host_tool_failure("t", completion::CANCELLED, None, false)
        else {
            panic!("cancelled is fatal");
        };
        let envelope = error_envelope(cancelled);
        assert_eq!(envelope["code"], "stream_cancelled", "{envelope}");
        assert!(
            envelope["details"].get("callback_id").is_none(),
            "{envelope}"
        );
        // A host approval request ends the run with the host's details and the callback.
        host_failure::note(9_300_001, "tool", Some("ship"));
        let ToolCallError::Fatal(approval) = classify_host_tool_failure(
            "ship",
            r#"{"type":"ApprovalRequiredError","message":"Approval required: needs sign-off","code":"approval_required","details":{"reason":"needs sign-off"}}"#,
            Some(9_300_001),
            false,
        ) else {
            panic!("approval is fatal");
        };
        let envelope = error_envelope(format!("ToolExecutionError: {approval}"));
        assert_eq!(envelope["code"], "approval_required", "{envelope}");
        assert_eq!(envelope["error"], "Approval required: needs sign-off");
        assert_eq!(envelope["details"]["reason"], "needs sign-off");
        assert_eq!(envelope["details"]["kind"], "approval_required");
        assert_eq!(envelope["details"]["callback_id"], 9_300_001);
        assert_eq!(envelope["details"]["callback_name"], "ship");
        // Raise mode: host_callback_failed with the report text.
        host_failure::note(9_300_002, "tool", Some("t"));
        let ToolCallError::Fatal(raised) = classify_host_tool_failure(
            "t",
            r#"{"type":"ValueError","message":"bad"}"#,
            Some(9_300_002),
            true,
        ) else {
            panic!("raise is fatal");
        };
        let envelope = error_envelope(raised);
        assert_eq!(envelope["code"], "host_callback_failed");
        assert_eq!(envelope["error"], "Error executing tool 't': bad");
        assert_eq!(envelope["details"]["callback_id"], 9_300_002);
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn shared_agent_option_validation_is_strict() {
        assert!(validate_shared_agent_options(
            &json!({"context_window_tokens": 4, "max_unfolded_calls": 0, "on_budget_exceeded":"raise"})
        )
        .is_ok());
        for window in 1..4 {
            assert_eq!(
                validate_shared_agent_options(&json!({"context_window_tokens": window})).unwrap_err(),
                crate::ffi::invalid_argument("context_window_tokens must be at least 4: a smaller window leaves no room for a reply")
            );
        }
        assert!(validate_shared_agent_options(&json!({"on_budget_exceeded":"ignore"})).is_ok());
        assert!(
            on_budget_exceeded_warning(&json!({"on_budget_exceeded":"ignore"}))
                .unwrap()
                .starts_with(
                    "on_budget_exceeded should be 'raise' or 'summarize_and_exit', got \"ignore\""
                )
        );
        assert_eq!(
            on_budget_exceeded_warning(&json!({"on_budget_exceeded":"raise"})),
            None
        );
        let normalized = normalize_agent_request(&json!({"on_budget_exceeded":"ignore"})).unwrap();
        assert_eq!(normalized["on_budget_exceeded"], "ignore");
        assert_eq!(
            validate_shared_agent_options(&json!({"context_window_tokens": 0})).unwrap_err(),
            crate::ffi::invalid_argument(
                "context_window_tokens must be a positive integer or None"
            )
        );
        assert_eq!(
            validate_shared_agent_options(&json!({"context_window_tokens": true})).unwrap_err(),
            crate::ffi::invalid_argument(
                "context_window_tokens must be a positive integer or None"
            )
        );
        assert_eq!(
            validate_shared_agent_options(&json!({"max_unfolded_calls": -1})).unwrap_err(),
            crate::ffi::invalid_argument("max_unfolded_calls must be a non-negative integer")
        );
        assert_eq!(
            validate_shared_agent_options(&json!({"max_unfolded_calls": true})).unwrap_err(),
            crate::ffi::invalid_argument("max_unfolded_calls must be a non-negative integer")
        );
        for (options, member) in [
            (json!({"compaction_ceiling": 0}), "compaction_ceiling"),
            (json!({"compaction": "yes"}), "compaction"),
            (json!({"finish_gate": 1}), "finish_gate"),
            (json!({"tool_toggles": {"grep": "on"}}), "tool_toggles.grep"),
            (json!({"tool_toggles": [true]}), "tool_toggles"),
        ] {
            let error = validate_shared_agent_options(&options).unwrap_err();
            assert!(error.contains(member), "{options}: {error}");
        }
        assert!(validate_shared_agent_options(
            &json!({"compaction": false, "compaction_ceiling": 225000, "finish_gate": true,
                    "tool_toggles": {"grep": true, "glob": null}})
        )
        .is_ok());
    }

    #[test]
    fn a_model_given_by_name_is_the_configuration_naming_it() {
        let named = normalize_agent_request(&json!({"model": "gpt-4o-mini"})).unwrap();
        assert_eq!(named["model"], json!({"name": "gpt-4o-mini"}));
        let draft = normalize_agent_request(&json!({"speculative_draft_model": "small"})).unwrap();
        assert_eq!(draft["speculative_draft_model"], json!({"name": "small"}));
        let configured =
            normalize_agent_request(&json!({"model": {"name": "gpt-4o-mini", "temperature": 0.1}}))
                .unwrap();
        assert_eq!(configured["model"]["temperature"], json!(0.1));
        // the published schema says the same: `model` is the model string and `model_config` the full configuration (never the
        // string); the draft model takes a model name or a model configuration (and the host flag), and nothing else
        let validate = |field: &str, value: Value| -> bool {
            let request = json!({"operation": "agent.run", "payload": {field: value}});
            let envelope: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
                "abi.validate",
                &request.to_string(),
            ))
            .unwrap();
            envelope["data"]["valid"] == json!(true)
        };
        assert!(validate("model", json!("openai:gpt-4o-mini")));
        assert!(
            !validate("model", json!({"name": "gpt-4o-mini"})),
            "model is the string"
        );
        assert!(!validate("model", json!(7)));
        assert!(validate("model_config", json!({"name": "gpt-4o-mini"})));
        assert!(
            !validate("model_config", json!("gpt-4o-mini")),
            "model_config is the full form"
        );
        for value in [json!("gpt-4o-mini"), json!({"name": "gpt-4o-mini"})] {
            assert!(
                validate("speculative_draft_model", value.clone()),
                "{value}"
            );
        }
        assert!(!validate("speculative_draft_model", json!(7)));
        assert!(validate("speculative_draft_model", json!({"host": true})));
    }

    #[test]
    fn every_model_configuration_field_accepts_a_model_name() {
        let schemas: Value =
            serde_json::from_str(include_str!("../schemas/operation-schemas.json")).unwrap();
        let mut fields = Vec::new();
        for (op, info) in schemas["operations"].as_object().unwrap() {
            let request = &info["request_schema"];
            let Some(defs) = request["$defs"].as_object() else {
                continue;
            };
            for (name, prop) in request["properties"].as_object().into_iter().flatten() {
                let refs = |schema: &Value| -> Vec<String> {
                    let direct = schema["$ref"].as_str().map(str::to_owned);
                    let any = schema["anyOf"].as_array().into_iter().flatten();
                    direct
                        .into_iter()
                        .chain(any.filter_map(|b| b["$ref"].as_str().map(str::to_owned)))
                        .collect()
                };
                for reference in refs(prop) {
                    let def = &defs[reference.trim_start_matches("#/$defs/")];
                    if def.get("x-ish-string-shorthand").is_none() {
                        continue;
                    }
                    // `model_config` is the full form beside the `model` string (rule 7): it deliberately takes no string.
                    if op == "agent.run" && name == "model_config" {
                        continue;
                    }
                    fields.push(format!("{op}.{name}"));
                    let strings = prop["anyOf"].as_array().into_iter().flatten();
                    assert!(
                        strings.into_iter().any(|b| b["type"] == "string"),
                        "{op}.{name} references a value type with a string shorthand but does not accept the string"
                    );
                }
            }
        }
        assert!(
            fields.contains(&"agent.run.speculative_draft_model".to_owned()),
            "{fields:?}"
        );
    }

    #[test]
    fn agent_reasoning_effort_replaces_the_model_configuration_value() {
        let single = normalize_agent_request(&json!({
            "reasoning_effort": "high",
            "model": {"provider": "openai_chat", "reasoning_effort": "low"}
        }))
        .unwrap();
        assert_eq!(single["model"]["reasoning_effort"], "high");
        assert!(single.get("reasoning_effort").is_none());
        let cascade = normalize_agent_request(&json!({
            "reasoning_effort": "medium",
            "model": {"providers": [{"provider": "openai_chat", "reasoning_effort": "low"},
                                    {"provider": "anthropic"}]}
        }))
        .unwrap();
        assert_eq!(
            cascade["model"]["providers"][0]["reasoning_effort"],
            "medium"
        );
        assert_eq!(
            cascade["model"]["providers"][1]["reasoning_effort"],
            "medium"
        );
        assert!(cascade["model"].get("reasoning_effort").is_none());
        let unset = normalize_agent_request(&json!({
            "reasoning_effort": null,
            "model": {"reasoning_effort": "low"}
        }))
        .unwrap();
        assert_eq!(unset["model"]["reasoning_effort"], "low");
        let without_model = normalize_agent_request(&json!({"reasoning_effort": "low"})).unwrap();
        assert_eq!(without_model["model"], json!({"reasoning_effort": "low"}));
        assert!(normalize_agent_request(&json!({"reasoning_effort": 3}))
            .unwrap_err()
            .contains("reasoning_effort must be a string or None"));
    }

    #[test]
    fn normalized_context_reserve_uses_largest_valid_model_output_limit() {
        let request = json!({
            "model": {"providers": [
                {"provider": "openai_chat", "max_output_tokens": 32},
                {"provider": "anthropic", "max_output_tokens": 48}
            ]}
        });
        let normalized = normalize_agent_request(&request).unwrap();
        assert_eq!(normalized["context_max_output_tokens"], 48);

        let explicit = json!({"model":{"max_output_tokens":48},"context_max_output_tokens":7});
        assert_eq!(
            normalize_agent_request(&explicit).unwrap()["context_max_output_tokens"],
            7
        );

        // At a 64-token context window, a 40-token output cap plus the
        // six-token safety reserve puts compaction exactly at 18 tokens.
        let normalized = normalize_agent_request(&json!({
            "context_window_tokens": 64,
            "model": {"max_output_tokens": 40}
        }))
        .unwrap();
        let limit = normalized["context_window_tokens"].as_u64().unwrap();
        let reply = normalized["context_max_output_tokens"].as_u64().unwrap();
        let threshold = limit - reply - (limit / 10).max(1);
        assert_eq!(threshold, 18);
    }

    struct ConcurrentCallState {
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    #[test]
    fn duplicate_agent_tool_names_are_rejected_before_dispatch() {
        let tools = vec![json!({"name":"lookup"}), json!({"name":"lookup"})];
        assert_eq!(
            validate_unique_tool_names(&tools).unwrap_err(),
            crate::ffi::invalid_argument("Duplicate tool name: lookup")
        );
        assert!(validate_unique_tool_names(&[json!({"name":"lookup"})]).is_ok());
        assert_eq!(
            validate_unique_tool_names(&[json!({"name":"lookup", "read_only":"false"})])
                .unwrap_err(),
            invalid_type("tools[0].read_only must be a boolean")
        );
    }

    unsafe extern "C" fn tool_callback(
        name: *const c_char,
        arguments: *const c_char,
        result: *mut *const c_char,
        _user_data: *mut c_void,
    ) -> i32 {
        let name = CStr::from_ptr(name).to_string_lossy();
        let arguments = CStr::from_ptr(arguments).to_string_lossy();
        // A tool result is the JSON of the value the tool returned.
        let output = CString::new(json!(format!("{name}:{arguments}")).to_string())
            .unwrap()
            .into_raw();
        *result = output;
        0
    }

    unsafe extern "C" fn release_result(result: *const c_char, user_data: *mut c_void) {
        drop(CString::from_raw(result as *mut c_char));
        (*(user_data as *const AtomicUsize)).fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn concurrent_tool_callback(
        _name: *const c_char,
        _arguments: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let state = &*(user_data as *const ConcurrentCallState);
        let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
        state.max_active.fetch_max(active, Ordering::SeqCst);
        // Each call stays until the other has joined it; calls that cannot overlap give up after the limit.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while state.max_active.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        state.active.fetch_sub(1, Ordering::SeqCst);
        *result = CString::new("\"ok\"").unwrap().into_raw();
        0
    }

    unsafe extern "C" fn release_concurrent_result(result: *const c_char, _user_data: *mut c_void) {
        drop(CString::from_raw(result as *mut c_char));
    }

    #[tokio::test]
    async fn host_callback_results_are_copied_and_released_once() {
        let releases = AtomicUsize::new(0);
        let tool = HostCallbackTool {
            name: "echo".into(),
            description: "Echo JSON arguments".into(),
            schema: json!({"type":"object"}),
            callback: tool_callback,
            release: release_result,
            user_data: &releases as *const AtomicUsize as usize,
            read_only: true,
            declared_read_only: false,
            return_direct: false,
            exposed: true,
            approval_required: false,
            secret_paths: Vec::new(),
            raw_handles: false,
            parallel_safe: true,
            mutates: false,
            unfoldable: true,
            unfold_strategy: Some("zip".into()),
            skill_gate: None,
            approved_arguments: Arc::new(ParkingMutex::new(Vec::new())),
            rust_owned_missing_callback_error: false,
            staged: false,
            raise_errors: false,
            workflow: false,
            _keep: None,
            result_limit: Default::default(),
        };

        assert!(tool.is_unfoldable());
        assert_eq!(tool.unfold_strategy().as_deref(), Some("zip"));
        let result = tool.call(json!({"value": 7})).await.unwrap();
        assert_eq!(result, r#"echo:{"value":7}"#);
        assert_eq!(releases.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn synchronous_host_callbacks_can_overlap_on_the_blocking_pool() {
        let state = ConcurrentCallState {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        };
        let user_data = &state as *const ConcurrentCallState as usize;
        let make_tool = |name: &str| HostCallbackTool {
            name: name.to_string(),
            description: "Concurrent callback test".into(),
            schema: json!({"type":"object"}),
            callback: concurrent_tool_callback,
            release: release_concurrent_result,
            user_data,
            read_only: true,
            declared_read_only: false,
            return_direct: false,
            exposed: true,
            approval_required: false,
            secret_paths: Vec::new(),
            raw_handles: false,
            parallel_safe: true,
            mutates: false,
            unfoldable: false,
            unfold_strategy: None,
            skill_gate: None,
            approved_arguments: Arc::new(ParkingMutex::new(Vec::new())),
            rust_owned_missing_callback_error: false,
            staged: false,
            raise_errors: false,
            workflow: false,
            _keep: None,
            result_limit: Default::default(),
        };
        let first = make_tool("first");
        let second = make_tool("second");

        let (first_result, second_result) = tokio::join!(
            first.call(json!({"value":"a"})),
            second.call(json!({"value":"b"}))
        );

        assert_eq!(first_result.unwrap(), "ok");
        assert_eq!(second_result.unwrap(), "ok");
        assert_eq!(state.max_active.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rust_operation_tool_uses_portable_unfold_settings() {
        let tool = json_operation_tool(
            &json!({
                "name": "lookup_many",
                "operation": "memory.search",
                "unfoldable": true,
                "unfold_strategy": "cartesian_product"
            }),
            &[],
        )
        .unwrap();
        assert!(tool.is_unfoldable());
        assert_eq!(tool.unfold_strategy().as_deref(), Some("cartesian_product"));
    }

    #[test]
    fn unset_unfoldable_falls_back_to_the_schema_marker() {
        let marked = json!({
            "name": "lookup_many",
            "operation": "memory.search",
            "parameters": {"type": "object", "x-ish-unfold-strategy": "zip",
                "properties": {"keys": {"type": "array", "x-ish-unfoldable": true}}}
        });
        let tool = json_operation_tool(&marked, &[]).unwrap();
        assert!(tool.is_unfoldable());
        assert_eq!(tool.unfold_strategy().as_deref(), Some("zip"));
        // An explicit descriptor value wins over the marker.
        let mut explicit = marked.clone();
        explicit["unfoldable"] = json!(false);
        explicit["unfold_strategy"] = json!("cartesian_product");
        let tool = json_operation_tool(&explicit, &[]).unwrap();
        assert!(!tool.is_unfoldable());
        assert_eq!(tool.unfold_strategy().as_deref(), Some("cartesian_product"));
        assert!(super::descriptor_unfoldable(&marked));
        assert!(!super::descriptor_unfoldable(
            &json!({"name": "plain", "parameters": {"type": "object"}})
        ));
    }

    #[test]
    fn host_tool_cancellation_interrupts_only_declared_read_only_unstaged_tools() {
        // `read_only` is also true of a tool that says nothing.
        let make = |declared_read_only: bool, staged: bool| HostCallbackTool {
            name: "probe".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
            callback: concurrent_tool_callback,
            release: release_concurrent_result,
            user_data: 0,
            read_only: true,
            declared_read_only,
            return_direct: false,
            exposed: true,
            approval_required: false,
            secret_paths: Vec::new(),
            raw_handles: false,
            parallel_safe: true,
            mutates: false,
            unfoldable: false,
            unfold_strategy: None,
            skill_gate: None,
            approved_arguments: Arc::new(ParkingMutex::new(Vec::new())),
            rust_owned_missing_callback_error: false,
            staged,
            raise_errors: false,
            workflow: false,
            _keep: None,
            result_limit: Default::default(),
        };
        assert!(make(true, false).cancellation_interrupts_in_flight());
        assert!(!make(true, true).cancellation_interrupts_in_flight());
        assert!(!make(false, false).cancellation_interrupts_in_flight());
        assert!(!make(false, true).cancellation_interrupts_in_flight());
    }

    #[test]
    fn skill_bound_rust_operation_tool_tracks_shared_activation_state() {
        let catalog = crate::skills::SkillCatalog::new();
        catalog.register("review", "Review documents", "Use the review tool.");
        let tool = json_operation_tool_with_skill_gate(
            &json!({"name":"review_document","operation":"context.list"}),
            &[],
            Some((catalog.clone(), "review".to_string())),
        )
        .unwrap();

        assert!(!tool.available_to_model());
        assert!(catalog.activate("review", None).is_some());
        assert!(tool.available_to_model());
        catalog.deactivate("review");
        assert!(!tool.available_to_model());
    }

    /// The text the model reads from `read_skill` is the operation's own data: an unknown skill answers `{"content":null}` to the
    /// model and through the ABI alike (`content` is a required, nullable member of the `skills.get` response).
    #[tokio::test]
    async fn read_skill_of_an_unknown_skill_answers_the_same_through_the_abi_and_the_tool() {
        let created: Value = serde_json::from_str(&ish_invoke_json("skills.create", "{}"))
            .expect("skills.create returns JSON");
        let handle = created["data"]["handle"].as_str().unwrap();
        let tools: Value = serde_json::from_str(&ish_invoke_json(
            "skills.agent_tools",
            &json!({"handle": handle}).to_string(),
        ))
        .unwrap();
        let spec = tools["data"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "read_skill")
            .unwrap()
            .clone();
        let tool = json_operation_tool(&spec, &[]).unwrap();
        assert_eq!(
            tool.call(json!({"name": "missing", "file_path": "SKILL.md"}))
                .await
                .unwrap(),
            r#"{"content":null}"#
        );
        let abi: Value = serde_json::from_str(&ish_invoke_json(
            "skills.get",
            &json!({"handle": handle, "name": "missing", "file_path": "SKILL.md"}).to_string(),
        ))
        .unwrap();
        assert_eq!(
            abi["data"],
            json!({"content": null}),
            "the ABI answer is the tool answer: {abi}"
        );
        let _ = ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
    }

    /// The tools an SDK mounts name the reader of their stored outputs, under the run's name for it.
    #[test]
    fn a_tool_that_stores_cut_output_offers_its_reader() {
        let created: Value =
            serde_json::from_str(&ish_invoke_json("sandbox.create", "{}")).unwrap();
        let handle = created["data"]["handle"].as_str().unwrap();
        let reader = |operation: &str, base: Value| {
            let tool = json!({"name": "t", "operation": operation, "base_payload": base});
            let tool = json_operation_tool(&tool, &[]).unwrap();
            tool.output_reader().map(|tool| tool.name().to_string())
        };
        assert_eq!(
            reader("sandbox.grep", json!({"handle": handle})).as_deref(),
            Some("read")
        );
        assert_eq!(
            reader(
                "sandbox.ls",
                json!({"handle": handle, "output_reader": "read_output"})
            )
            .unwrap(),
            "read_output"
        );
        assert_eq!(reader("sandbox.bash", json!({"handle": handle})), None);
        let mcp =
            |params: Value| json!({"handle": "mcp_1", "action": "call_tool", "params": params});
        assert_eq!(
            reader("mcp.transport.call", mcp(json!({"name": "x"}))).unwrap(),
            "read_mcp_output"
        );
        assert_eq!(
            reader(
                "mcp.transport.call",
                mcp(json!({"name": "r", "stored_output": true}))
            ),
            None
        );
        let _ = ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
    }

    #[tokio::test]
    async fn rust_operation_tool_returns_configured_text_field_verbatim() {
        let created: Value = serde_json::from_str(&ish_invoke_json("memory.create", "{}"))
            .expect("memory.create returns JSON");
        let handle = created["data"]["handle"].as_str().unwrap();
        let stored = json!({
            "handle": handle,
            "key": "router",
            "content": "Preserve the route configuration.",
            "scope": "ops"
        });
        let stored: Value =
            serde_json::from_str(&ish_invoke_json("memory.store", &stored.to_string()))
                .expect("memory.store returns JSON");
        assert_eq!(stored["ok"], true);

        let tool = json_operation_tool(
            &json!({
                "name": "recall_memory",
                "operation": "memory.recall",
                "result_text_field": "text",
                "parameters": {"type": "object", "properties": {"query": {"type": "string"}, "scope": {"type": "string"}}},
                "base_payload": {"handle": handle}
            }),
            &[],
        )
        .unwrap();
        assert_eq!(
            tool.call(json!({"query":"router","scope":"ops"}))
                .await
                .unwrap(),
            "[OPS] router: Preserve the route configuration."
        );
        let _ = ish_invoke_json("handle.close", &json!({"handle":handle}).to_string());
    }
}

#[async_trait]
impl ToolBackend for JsonOperationTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema_json(&self) -> Option<Value> {
        Some(self.parameters_now())
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn declared_read_only(&self) -> bool {
        self.declared_read_only
    }

    fn return_direct(&self) -> bool {
        self.return_direct
    }

    fn own_confinement(&self) -> Option<ish_data_plane::events::CallConfinement> {
        let handle = self.base_payload["handle"].as_str()?;
        global_registry().sandboxes.get(handle)?.own_confinement()
    }
    fn own_tool(&self) -> bool {
        self.arguments_field.is_none() && own_tools::is_own(&self.name, &self.operation)
    }
    fn takes_every_spelling(&self) -> bool {
        self.arguments_field.is_none()
    }

    /// The descriptor's own word counts, not the name an application chose; the plan's tool declares a change,
    /// of the plan alone.
    fn named_by_ish(&self) -> bool {
        self.operation == "plan.update"
    }

    fn output_reader(&self) -> Option<Arc<dyn ToolBackend>> {
        let handle = self.base_payload.get("handle").and_then(Value::as_str)?;
        let named = |path: &str| self.base_payload.pointer(path).and_then(Value::as_str);
        match self.operation.as_str() {
            "sandbox.grep" | "sandbox.glob" | "sandbox.ls" => {
                let sandbox = handles::global_registry().sandboxes.get(handle)?;
                Some(sandbox.output_reader(named("/output_reader").unwrap_or("read")))
            }
            "mcp.transport.call"
                if self.base_payload.pointer("/params/stored_output") != Some(&json!(true)) =>
            {
                let name = named("/params/output_reader").unwrap_or(crate::mcp::MCP_OUTPUT_READER);
                json_operation_tool(&mcp::stored_output_reader(handle, name), &[]).ok()
            }
            _ => None,
        }
    }

    fn parallel_safe(&self) -> bool {
        self.parallel_safe
    }

    fn mutates(&self) -> bool {
        self.mutates
    }
    fn is_unfoldable(&self) -> bool {
        self.unfoldable
    }
    fn unfold_strategy(&self) -> Option<String> {
        self.unfold_strategy.clone()
    }

    fn secret_input_paths(&self) -> Vec<String> {
        self.secret_paths.clone()
    }

    fn exposed_to_model(&self) -> bool {
        self.exposed
    }

    fn available_to_model(&self) -> bool {
        self.skill_gate.as_ref().is_none_or(|(catalog, name)| {
            catalog.active_skills().iter().any(|active| active == name)
        })
    }

    fn raw_handles(&self) -> bool {
        self.handles_are_raw
    }

    fn workspace(&self) -> Option<std::path::PathBuf> {
        ish_caps::coding_tools::sandbox_workspace(&self.operation, &self.sandbox()?)
    }

    /// The sandbox tools of an agent definition hand a session's ACP client the same work as the
    /// ones a sandbox mounts itself.
    fn delegable_path(&self, path: &str) -> Option<Result<std::path::PathBuf, String>> {
        ish_caps::coding_tools::sandbox_delegable_path(&self.operation, &self.sandbox()?, path)
    }

    fn delegated_command_timeout(&self, requested: Option<f64>) -> Option<Result<f64, String>> {
        ish_caps::coding_tools::sandbox_delegated_timeout(
            &self.operation,
            &self.sandbox()?,
            requested,
        )
    }

    fn delegated_command_result(
        &self,
        outcome: &ish_data_plane::tool_backend::DelegatedCommandOutcome,
    ) -> Option<Result<String, String>> {
        ish_caps::coding_tools::sandbox_delegated_result(&self.operation, &self.sandbox()?, outcome)
    }

    fn written_file(&self, arguments: &Value) -> Option<std::path::PathBuf> {
        let arguments = operation_tool_payload(
            &self.name,
            &self.schema,
            &self.base_payload,
            self.arguments_field.as_deref(),
            arguments,
        )
        .ok()?;
        ish_caps::coding_tools::sandbox_written_file(&self.operation, &self.sandbox()?, &arguments)
    }

    fn requires_approval(&self) -> Result<bool, String> {
        Ok(self.approval_required)
    }

    fn approval_granted(&self) -> bool {
        false
    }

    fn approval_granted_for(&self, arguments: &Value) -> bool {
        let mut approved = self.approved_arguments.lock();
        if let Some(index) = approved.iter().position(|value| value == arguments) {
            approved.remove(index);
            true
        } else {
            false
        }
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        off_the_worker(|| self.invoke(&arguments)).map_err(|(message, _)| message)
    }

    /// A failed operation ends the run when the operation's error code says so (a fatal tool code
    /// or `permission_denied`), whatever its text says; any other failure is shown to the model.
    async fn call_classified(&self, arguments: Value) -> Result<String, ToolCallError> {
        off_the_worker(|| self.invoke(&arguments)).map_err(classify_operation_failure)
    }

    /// With a `result_parts_field`, the operation's parts (images included) reach the model as
    /// they are; otherwise the text result as one part.
    ///
    /// The operation runs under the run's cancellation token ([`with_call_cancellation`]): the
    /// wait here blocks its thread, so the run cannot drop this call when it is cancelled, and the
    /// operation itself stops instead (a `sandbox.bash` command is aborted and its process ended, an
    /// MCP request abandoned) and the call fails with `operation cancelled`.
    async fn call_parts(
        &self,
        arguments: Value,
        context: ish_data_plane::tool_backend::ToolCallContext<'_>,
    ) -> Result<ish_data_plane::tool_backend::ToolOutput, ToolCallError> {
        use ish_data_plane::tool_backend::ToolOutput;
        let cancellation = context.cancellation.cloned().or_else(call_cancellation);
        let data = off_the_worker(|| {
            with_call_cancellation(cancellation.clone(), || self.invoke_data(&arguments))
        });
        let data = match data {
            Ok(data) => data,
            Err(_)
                if cancellation
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled) =>
            {
                // The run was cancelled and the operation stopped. The blocking wait above gave the
                // run no chance to see the cancel while it lasted: yield once so a caller waiting on
                // the token drops this call as cancelled. Otherwise the failure is the cancellation.
                tokio::task::yield_now().await;
                return Err(ToolCallError::Fatal(
                    "StreamCancelled: execution cancelled".to_string(),
                ));
            }
            Err(failure) => return Err(classify_operation_failure(failure)),
        };
        if let Some(parts) = self.result_parts(&data) {
            return Ok(ToolOutput::from_parts(parts));
        }
        operation_tool_result_text(self.result_text_field.as_deref(), &data)
            .map(ToolOutput::text)
            .map_err(|message| classify_operation_failure((message, None)))
    }
}

/// A failed operation tool call as the run sees it: a fatal tool code or `permission_denied`
/// ends the run, any other failure is shown to the model.
fn classify_operation_failure((message, code): (String, Option<String>)) -> ToolCallError {
    if code.as_deref() == Some(crate::caps::backend::SANDBOX_UNAVAILABLE) {
        ToolCallError::sandbox_unavailable(message)
    } else if code.as_deref().is_some_and(operation_failure_is_fatal) {
        ToolCallError::Fatal(message)
    } else {
        ToolCallError::Recoverable(ish_data_plane::callback_failure::strip_owned(message))
    }
}

/// Whether a failed operation tool (a Rust operation served as an agent tool) ends the run, by the
/// stable code of its error: the fatal tool codes and a path the tool may not read.
fn operation_failure_is_fatal(code: &str) -> bool {
    ish_data_plane::host_error::is_fatal_tool_code(code) || code == "permission_denied"
}

impl JsonOperationTool {
    /// The tool's parameters: `sandbox.bash` has more where a command of the running session may ask to run outside
    /// its sandbox.
    fn parameters_now(&self) -> Value {
        let mut schema = self.schema.clone();
        if self.operation == "sandbox.bash" && self.arguments_field.is_none() {
            let handle = self.base_payload["handle"].as_str().unwrap_or_default();
            let sandbox = global_registry().sandboxes.get(handle);
            if sandbox.is_some_and(|sandbox| sandbox.may_ask()) {
                crate::caps::coding_tools::offer_unconfined(&mut schema);
            }
        }
        schema
    }

    /// The sandbox its operation runs in, when that is a folder of this machine.
    fn sandbox(&self) -> Option<ish_caps::os_sandbox::LocalSandbox> {
        let handle = self.base_payload.get("handle")?.as_str()?;
        let sandbox = global_registry().sandboxes.get(handle)?;
        sandbox.local().cloned()
    }

    /// Run the operation: its answer text, or the error text with the error's stable code.
    fn invoke(&self, arguments: &Value) -> Result<String, (String, Option<String>)> {
        let data = self.invoke_data(arguments)?;
        operation_tool_result_text(self.result_text_field.as_deref(), &data)
            .map_err(|message| (message, None))
    }

    /// The `result_parts_field` list of `data` as message parts; `None` without the field, when
    /// it is not a non-empty list of parts.
    fn result_parts(&self, data: &Value) -> Option<Vec<ish_data_plane::types::MessagePart>> {
        let parts = data.get(self.result_parts_field.as_deref()?)?.clone();
        serde_json::from_value::<Vec<ish_data_plane::types::MessagePart>>(parts)
            .ok()
            .filter(|parts| !parts.is_empty())
    }

    /// Run the operation: its data, or the error text with the error's stable code.
    fn invoke_data(&self, arguments: &Value) -> Result<Value, (String, Option<String>)> {
        let payload = operation_tool_payload(
            &self.name,
            &self.parameters_now(),
            &self.base_payload,
            self.arguments_field.as_deref(),
            arguments,
        )
        .map_err(|message| (message, Some("invalid_argument".to_string())))?;
        let response: Value = serde_json::from_str(&ish_invoke_json_as_tool(
            &self.operation,
            &payload.to_string(),
        ))
        .map_err(|e| (format!("Invalid core operation response: {e}"), None))?;
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(response.get("data").cloned().unwrap_or(Value::Null))
        } else {
            let message = response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Core tool operation failed")
                .to_string();
            let code = response
                .get("code")
                .and_then(Value::as_str)
                .map(str::to_string);
            // A refused delegation (a fleet's `launch_subagent`) ends the run with the refusal's
            // own code and details, as a refused `task` call does.
            if matches!(
                code.as_deref(),
                Some("subagent_cycle" | "subagent_depth_exceeded")
            ) {
                let report =
                    json!({"message": message, "code": code, "details": response["details"]});
                if let ToolCallError::Fatal(error) =
                    classify_host_tool_failure(&self.name, &report.to_string(), None, false)
                {
                    return Err((error, code));
                }
            }
            Err((message, code))
        }
    }
}

/// A `bytes` member of a request (rule 27): standard-alphabet base64 text. `None` when absent or null;
/// anything else is `invalid_argument`.
pub(crate) fn bytes_member(args: &Value, name: &str) -> Result<Option<Vec<u8>>, String> {
    use base64::Engine as _;
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => base64::engine::general_purpose::STANDARD
            .decode(text)
            .map(Some)
            .map_err(|error| invalid_argument(format!("{name} must be standard base64: {error}"))),
        Some(_) => Err(invalid_argument(format!("{name} must be a base64 string"))),
    }
}

/// A `bytes` member of a response: standard-alphabet base64 text.
pub(crate) fn bytes_json(bytes: &[u8]) -> Value {
    use base64::Engine as _;
    Value::String(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// A mailbox found by handle: the one handle kind covers the in-memory mailbox and the durable one
/// (`events.mailbox.create` with a `path`).
enum MailboxRef<'a> {
    Bounded(dashmap::mapref::one::Ref<'a, String, BoundedMailbox>),
    Durable(dashmap::mapref::one::Ref<'a, String, SqliteMailbox>),
}

fn mailbox_ref<'a>(
    reg: &'a handles::UniversalHandleRegistry,
    handle: &str,
) -> Result<MailboxRef<'a>, String> {
    if let Some(mailbox) = reg.mailboxes.get(handle) {
        return Ok(MailboxRef::Bounded(mailbox));
    }
    reg.durable_mailboxes
        .get(handle)
        .map(MailboxRef::Durable)
        .ok_or_else(|| crate::ffi::invalid_argument("Invalid mailbox handle"))
}

/// The durable mailbox behind `handle`: `claim` and `ack` need the leases only a mailbox created with a
/// `path` has.
fn durable_mailbox<'a>(
    reg: &'a handles::UniversalHandleRegistry,
    handle: &str,
) -> Result<dashmap::mapref::one::Ref<'a, String, SqliteMailbox>, String> {
    match mailbox_ref(reg, handle)? {
        MailboxRef::Durable(mailbox) => Ok(mailbox),
        MailboxRef::Bounded(_) => Err(invalid_argument(
            "claim and ack need a durable mailbox: create the mailbox with a path",
        )),
    }
}

/// The flow-control limits a mailbox was opened with, defaults included.
pub(super) fn quota_json(quota: &FlowControlQuota) -> Value {
    json!({
        "max_queue_messages": quota.max_queue_messages,
        "max_queue_bytes": quota.max_queue_bytes,
        "max_message_bytes": quota.max_message_bytes,
        "max_tenant_backlog_bytes": quota.max_tenant_backlog_bytes,
    })
}

pub(super) fn next_handle(prefix: &str) -> String {
    format!("{}_{}", prefix, Uuid::new_v4().simple())
}

/// Marks an error as a rejected argument: `error_envelope` strips the prefix and sets the
/// stable code `invalid_argument`, so the envelope text is the bare message.
pub(crate) const INVALID_ARGUMENT_PREFIX: &str = "ISH_INVALID_ARGUMENT:";

/// Leading text of the error of a side effect whose intent needs manual reconciliation; the
/// envelope then carries `code: "manual_reconciliation_required"`.
pub(crate) const MANUAL_RECONCILIATION_PREFIX: &str = "ManualReconciliationRequired:";

/// An OTel exporter's resolved settings (`otel.exporter.create`, `otel.exporter.describe`): Rust's
/// defaults applied; credentials appear only inside the resolved headers.
fn otel_exporter_settings(exporter: &handles::OTelExporter) -> Value {
    json!({
        "endpoint": exporter.endpoint,
        "headers": exporter.headers,
        "service_name": exporter.service_name,
        "trace_export_data": exporter.mode,
        "export_to_memory": exporter.export_to_memory,
        "disabled": exporter.disabled,
        "genai": exporter.genai,
        "preset": exporter.preset,
        "export_timeout": exporter.export_timeout,
    })
}

/// `model.config`: the agent.run `model` configuration for one provider. A per-provider
/// constructor names the provider; without one Rust resolves it from the model name and endpoint
/// (`model.provider.resolve`), and `openai_compatible` is `openai_chat` at a required `base_url`.
/// The configuration carries only what the caller gave (the model name as `name`): every default
/// stays Rust's, applied when the model runs. It is checked against the request schema and built
/// once as a provider, so an invalid value fails here rather than at the first model call.
fn model_config(args: &Value) -> Result<Value, String> {
    if let Some(schema) = abi_operation_schemas()
        .get("operations")
        .and_then(|operations| operations.get("model.config"))
        .and_then(|entry| entry.get("request_schema"))
    {
        let errors = crate::data_plane::abi::validate_catalog_json(args, schema);
        if !errors.is_empty() {
            return Err(invalid_argument(format!(
                "Invalid model.config request: {}",
                errors.join("; ")
            )));
        }
    }
    let mut config = args.as_object().cloned().unwrap_or_default();
    config.retain(|_, value| !value.is_null());
    let model = config.remove("model");
    let base_url = config.get("base_url").and_then(Value::as_str);
    // The OpenAI chat wire at a caller-chosen base_url.
    const OPENAI_COMPATIBLE: &str = "openai_compatible";
    let provider = match config.get("provider").and_then(Value::as_str) {
        Some(OPENAI_COMPATIBLE) => {
            if base_url.is_none_or(str::is_empty) {
                return Err(invalid_argument(
                    "model.config: openai_compatible requires base_url",
                ));
            }
            "openai_chat"
        }
        Some(provider) => crate::models::config::resolve_provider(Some(provider), "", None)
            .map_err(invalid_argument)?,
        None => {
            let name = model.as_ref().and_then(Value::as_str).ok_or_else(|| {
                invalid_argument("model.config: resolving a provider requires model")
            })?;
            let configured = base_url.map(str::to_owned).or_else(|| {
                std::env::var("OPENAI_BASE_URL")
                    .ok()
                    .filter(|value| !value.is_empty())
            });
            crate::models::config::resolve_provider(None, name, configured.as_deref())?
        }
    };
    config.insert("provider".into(), json!(provider));
    if let Some(model) = model {
        config.insert("name".into(), model);
    }
    let config = Value::Object(config);
    crate::models::config::model_backend_from_config(&config, None).map_err(invalid_argument)?;
    Ok(json!({ "config": config }))
}

/// The accepted `message_class` names of a mailbox message.
const MESSAGE_CLASSES: [&str; 4] = [
    "best_effort_telemetry",
    "ordinary_notifications",
    "workflow_state_transitions",
    "durable_mailbox_messages",
];

/// The class one of [`MESSAGE_CLASSES`] names; unset is best-effort telemetry.
fn message_class(name: Option<&str>) -> MessageClass {
    match name.unwrap_or_default() {
        "ordinary_notifications" => MessageClass::OrdinaryNotifications,
        "workflow_state_transitions" => MessageClass::WorkflowStateTransitions,
        "durable_mailbox_messages" => MessageClass::DurableMailboxMessages,
        _ => MessageClass::BestEffortTelemetry,
    }
}

/// The accepted `preset` names of an OpenTelemetry exporter.
const OTEL_PRESETS: [&str; 4] = ["generic", "langfuse", "langtrace", "phoenix"];

/// How much of a value an exported span carries (`trace_export_data`, `mode`).
const OTEL_MODES: [&str; 3] = ["digest", "full", "none"];

/// Tags `message` so the error envelope carries `code: "invalid_argument"` (once: a tagged
/// message is returned as it is).
pub(crate) fn invalid_argument(message: impl std::fmt::Display) -> String {
    let message = message.to_string();
    if message.starts_with(INVALID_ARGUMENT_PREFIX) {
        message
    } else {
        format!("{INVALID_ARGUMENT_PREFIX}{message}")
    }
}

/// The code of a refused persistence backend (a DSN whose scheme is not SQLite): the feature is
/// not implemented in Rust, and a host may plug in its own persistence object instead.
pub(crate) const NOT_IMPLEMENTED: &str = "not_implemented";

/// Parse a persistence DSN; a non-SQLite backend is refused with [`NOT_IMPLEMENTED`].
pub(crate) fn parse_persistence_dsn(dsn: &str) -> Result<(String, Option<String>), String> {
    crate::persistence::parse_sqlite_dsn(dsn).map_err(|error| coded_error(NOT_IMPLEMENTED, error))
}

/// Whether a persistence path or DSN selects in-memory storage; a non-SQLite backend is refused
/// with [`NOT_IMPLEMENTED`].
pub(crate) fn persistence_path_is_memory(path: Option<&str>) -> Result<bool, String> {
    if path.is_some_and(crate::persistence::is_postgres_dsn) {
        return Ok(false);
    }
    crate::persistence::sqlite_path_is_memory(path)
        .map_err(|error| coded_error(NOT_IMPLEMENTED, error))
}

/// Marks an error with a stable code: `error_envelope` strips `ISH_ERROR_CODE:<code>:` and sets `code`.
pub(crate) const CODED_ERROR_PREFIX: &str = "ISH_ERROR_CODE:";

/// Tags `message` so the error envelope carries `code` (one of the codes listed in
/// schemas/error-codes.json); the envelope text is `message`.
pub(crate) fn coded_error(code: &str, message: impl std::fmt::Display) -> String {
    format!("{CODED_ERROR_PREFIX}{code}:{message}")
}

/// Tags `message` with a stable `code` and `details` (one of the codes listed in
/// schemas/error-codes.json); the envelope text is `message`. `details.message`, when set, is the text a host raises as
/// its own exception type for that code.
pub(crate) fn coded_error_with_details(
    code: &str,
    message: impl std::fmt::Display,
    details: Value,
) -> String {
    format!(
        "{TYPED_RUNNER_ERROR_PREFIX}{}",
        json!({"message": message.to_string(), "code": code, "details": details})
    )
}

/// A request value of the wrong JSON type (`code: "invalid_type"`). The envelope text keeps its historical
/// `TypeError: ` prefix; `details.message` is the bare message a host raises as its own type error.
pub(crate) fn invalid_type(message: impl std::fmt::Display) -> String {
    coded_error("invalid_type", format!("TypeError: {message}"))
}

/// Whether a request approves ([`ish_data_plane::protocols::approval_answer`]): no answer is `invalid_argument`, a value
/// that is not a boolean `invalid_type`.
pub(crate) fn approved(args: &Value) -> Result<bool, String> {
    ish_data_plane::protocols::approval_answer(args).map_err(answer_error)
}

/// A refusal of what the caller declared: `invalid_argument`, unless it has a code where it was made.
pub(crate) fn caller_mistake(error: String) -> String {
    if error.starts_with(CODED_ERROR_PREFIX) || error.starts_with(TYPED_RUNNER_ERROR_PREFIX) {
        error
    } else {
        invalid_argument(error)
    }
}

/// The code of a refused approval answer, or of a route that carries one: every other refusal is of the request's value.
fn answer_error(error: String) -> String {
    if error == ish_data_plane::protocols::APPROVAL_ANSWER_NOT_BOOLEAN {
        invalid_type(error)
    } else {
        invalid_argument(error)
    }
}

/// A JSON request field as the text a store keeps: `<field>_text` verbatim (non-JSON text and exact
/// formatting survive, as a host's raw JSON-text argument did in 0.1.2), else the JSON encoding of
/// `<field>`; `None` when both are absent or null. The two fields are mutually exclusive.
pub(crate) fn json_or_text_field(args: &Value, field: &str) -> Result<Option<String>, String> {
    let text_field = format!("{field}_text");
    match (args.get(&text_field), args.get(field)) {
        (Some(Value::Null) | None, None | Some(Value::Null)) => Ok(None),
        (Some(Value::Null) | None, Some(value)) => Ok(Some(value.to_string())),
        (Some(Value::String(text)), None | Some(Value::Null)) => Ok(Some(text.clone())),
        (Some(Value::String(_)), Some(_)) => Err(invalid_argument(format!(
            "{field} and {text_field} are mutually exclusive"
        ))),
        (Some(other), _) => Err(invalid_type(format!(
            "{text_field} must be a string, got {}",
            c_api::json_type_name(other)
        ))),
    }
}

/// Prefix of an agent run error that carries its typed `CoreRunnerError` data; `error_envelope`
/// turns the JSON that follows into `error`, `code` and `details`.
const TYPED_RUNNER_ERROR_PREFIX: &str = "ISH_RUNNER_ERROR:";

/// Encode a typed run error for [`error_envelope`]: its display text (`Approval required: <reason>`,
/// `Budget exceeded: <reason> (tokens: <n>, cost: $<x.xxxx>)`, ...), code and details (approval
/// details carry the full field set: history and the source-data registers too).
fn typed_runner_error_text(error: &crate::runner::CoreRunnerError) -> String {
    let message = error.to_string();
    let (code, details) = error.abi_error_details();
    format!(
        "{TYPED_RUNNER_ERROR_PREFIX}{}",
        json!({"message": message, "code": code, "details": details})
    )
}

/// The error envelope of a failed native call: `{"ok": false, "error", "code", "details"}` (`code` always a non-empty string, `unclassified_error` when Rust has no more specific one) with
/// `details` always a JSON object (`{}` when there is none). An error that came from a failed host
/// callback carries its id; the envelope names that callback and its text loses the marker (see
/// [`host_failure`]).
/// A member of a model configuration of the right type with a value that is not accepted: `invalid_argument`.
///
/// Read from the text: the model crate answers a plain text, and a mark in it would reach the callers of that crate.
/// `texts_a_code_is_read_from` pins the texts.
fn is_bad_model_value(message: &str) -> bool {
    message
        .strip_prefix("ModelConfigurationError: ")
        .and_then(|rest| rest.split_once(" must "))
        .is_some_and(|(member, _)| {
            [
                "temperature",
                "timeout",
                "retry_attempts",
                "max_output_tokens",
                "reasoning_display",
            ]
            .contains(&member)
        })
}

/// `message` without the value a decoder of JSON repeats in it (`invalid type: string "..."`): a value may be a secret.
fn without_values(message: &str) -> String {
    const AFTER: [(&str, &[&str]); 3] = [
        (
            "invalid type: ",
            &[
                "string",
                "boolean",
                "integer",
                "floating point",
                "character",
                "byte array",
            ],
        ),
        (
            "invalid value: ",
            &[
                "string",
                "boolean",
                "integer",
                "floating point",
                "character",
                "byte array",
            ],
        ),
        ("unknown variant ", &["`"]),
    ];
    let mut text = message.to_owned();
    for (lead, kinds) in AFTER {
        let mut from = 0;
        while let Some(found) = text[from..].find(lead) {
            let at = from + found + lead.len();
            from = at;
            let Some(kind) = kinds.iter().find(|kind| text[at..].starts_with(**kind)) else {
                continue;
            };
            // The value ends where the decoder says what it wanted; its own text may hold these words.
            let Some(end) = text[at..]
                .rfind(", expected")
                .or_else(|| text[at..].rfind(", there are no"))
            else {
                continue;
            };
            let kept = if *kind == "`" { "" } else { *kind };
            text.replace_range(at..at + end, kept);
        }
    }
    text.replace("unknown variant , ", "unknown variant, ")
}

fn error_envelope(error: String) -> Value {
    let (error, failure) = host_failure::split_envelope_error(error);
    let mut envelope = coded_error_envelope(error);
    host_failure::annotate(&mut envelope, failure);
    for at in ["/error", "/details/message"] {
        if let Some(Value::String(message)) = envelope.pointer_mut(at) {
            *message = without_values(message);
        }
    }
    if envelope.get("code").is_none_or(Value::is_null) {
        if let Some(message) = envelope["error"].as_str() {
            if is_bad_model_value(message) {
                envelope["code"] = json!("invalid_argument");
            }
        }
    }
    if envelope["code"] == "job_not_found" {
        if let Some(id) = envelope["error"]
            .as_str()
            .and_then(|text| text.strip_prefix(JOB_NOT_FOUND_PREFIX))
        {
            envelope["details"] = json!({"job_id": id});
        }
    }
    // Every failed envelope has a non-empty `error`; hosts use it verbatim.
    if envelope["error"]
        .as_str()
        .is_none_or(|text| text.trim().is_empty())
    {
        let text = match envelope["code"].as_str() {
            Some(code) => format!("native call failed with code {code}"),
            None => "native call failed".to_string(),
        };
        envelope["error"] = json!(text);
    }
    // `details` is always an object (`{}` when the failure has none), so a host never branches on
    // its presence or type.
    envelope::finish_failure(&mut envelope);
    // Whatever it was wrapped in, a thread that cannot start is one kind of failure.
    if envelope["code"] == "unclassified_error"
        && envelope["error"]
            .as_str()
            .is_some_and(is_thread_start_error)
    {
        envelope["details"]["kind"] = json!("thread_unavailable");
    }
    envelope
}

/// The text of [`spawn_thread`] and the other thread starts when the process can start no thread:
/// `failed to start <name> thread: <reason>`.
fn is_thread_start_error(message: &str) -> bool {
    message
        .split_once("failed to start ")
        .is_some_and(|(_, rest)| rest.contains(" thread: "))
}

/// The message of a request payload with a bare `NaN`, `Infinity` or `-Infinity` token.
pub(crate) const NON_FINITE_PAYLOAD: &str =
    "payload contains a non-finite number (NaN or Infinity)";

/// Whether `text` has a `NaN` / `Infinity` token outside JSON strings.
pub(crate) fn has_non_finite_token(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut in_string = false;
    let mut escaped = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        } else if bytes[index..].starts_with(b"NaN") || bytes[index..].starts_with(b"Infinity") {
            return true;
        }
        index += 1;
    }
    false
}

/// The message of a value with a number larger in magnitude than any 64-bit float.
const OUT_OF_RANGE_NUMBER: &str = "a number is too large for any 64-bit float";

/// Whether `value` holds a number no 64-bit float can hold (`1e400`): some hosts would read it as infinity and others fail, so
/// Rust refuses it, coming in and going out.
fn has_out_of_range_number(value: &Value) -> bool {
    match value {
        // No text of the number is built: `as_f64` answers from the literal itself.
        Value::Number(number) => number.as_f64().is_none_or(f64::is_infinite),
        Value::Array(items) => items.iter().any(has_out_of_range_number),
        Value::Object(members) => members.values().any(has_out_of_range_number),
        _ => false,
    }
}

/// Whether `text` can hold a number no 64-bit float can: one with an exponent or a run of 309 digits, outside its strings.
fn may_have_out_of_range_number(text: &str) -> bool {
    let (mut digits, mut in_string, mut escaped) = (0, false, false);
    text.bytes().any(|byte| {
        if in_string {
            in_string = escaped || byte != b'"';
            escaped = !escaped && byte == b'\\';
            return false;
        }
        in_string = byte == b'"';
        let exponent = digits > 0 && matches!(byte, b'e' | b'E');
        digits = if byte.is_ascii_digit() { digits + 1 } else { 0 };
        exponent || digits > 308
    })
}

/// [`has_out_of_range_number`] for the text of a host's answer; a text that cannot hold such a number is not parsed here.
fn answer_has_out_of_range_number(text: &str) -> bool {
    may_have_out_of_range_number(text)
        && parse_host_json(text).is_ok_and(|value| has_out_of_range_number(&value))
}

/// Decode a request payload: invalid JSON is code `invalid_argument` (a bare non-finite number
/// with the message [`NON_FINITE_PAYLOAD`]), and so is a number no 64-bit float can hold.
pub(crate) fn parse_request_json(text: &str) -> Result<Value, String> {
    parse_wrapped_request(text, 0)
}

/// Why a JSON text is refused. A text with a lone surrogate is refused in words that hold no position: each SDK writes the
/// same values in its own order and escapes, and one that cannot write such a text at all asks Rust for this refusal.
pub(crate) fn invalid_json(error: &serde_json::Error) -> String {
    format!("Invalid JSON payload: {}", json_reason(error))
}

/// [`invalid_json`]'s reason, also for a host's answer that cannot be read: serde's own text, except for a lone surrogate.
pub(crate) fn json_reason(error: &serde_json::Error) -> String {
    let text = error.to_string();
    let surrogate = [
        "lone leading surrogate in hex escape",
        "unexpected end of hex escape",
    ]
    .iter()
    .any(|reason| text.starts_with(reason));
    if surrogate {
        "a text holds a lone surrogate, which is not Unicode".to_string()
    } else {
        text
    }
}

/// `text`, JSON, with each `\u` escape of a surrogate that has no partner written as the replacement character.
pub(crate) fn replace_lone_surrogates(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let unit = |at: &str| {
        at.strip_prefix("\\u")
            .and_then(|hex| hex.get(..4))
            .and_then(|hex| u16::from_str_radix(hex, 16).ok())
    };
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // the length of this escape, and whether it is kept
        let (length, kept) = match unit(rest) {
            Some(0xD800..=0xDBFF)
                if matches!(rest.get(6..).and_then(unit), Some(0xDC00..=0xDFFF)) =>
            {
                (12, true)
            }
            Some(0xD800..=0xDFFF) => (6, false),
            Some(_) => (6, true),
            None => (rest.len().min(2), true),
        };
        let length = if rest.is_char_boundary(length) {
            length
        } else {
            rest.len()
        };
        out.push_str(if kept { &rest[..length] } else { "\\ufffd" });
        rest = &rest[length..];
    }
    out.push_str(rest);
    out
}

/// [`parse_request_json`] for a text in which Rust's own wrapper holds what the caller gave `wrapper` levels down: the
/// wrapper takes none of the caller's depth.
pub(crate) fn parse_wrapped_request(text: &str, wrapper: usize) -> Result<Value, String> {
    parse_folded_request(text, wrapper, |value| value)
}

/// [`parse_wrapped_request`] for a text that may hold host records: `fold` takes them out before the numbers are
/// judged, since the mark of a record is a number no request may otherwise hold.
pub(crate) fn parse_folded_request(
    text: &str,
    wrapper: usize,
    fold: impl FnOnce(Value) -> Value,
) -> Result<Value, String> {
    if let Err(error) = refuse_reserved_key(text) {
        return Err(invalid_argument(error));
    }
    let value = read_wrapped(text, wrapper).map_err(|error| {
        if has_non_finite_token(text) {
            invalid_argument(NON_FINITE_PAYLOAD)
        } else {
            invalid_argument(invalid_json(&error))
        }
    })?;
    let value = fold(value);
    if has_out_of_range_number(&value) {
        return Err(invalid_argument(OUT_OF_RANGE_NUMBER));
    }
    Ok(value)
}

/// The object key serde_json writes a number as inside Rust (its `arbitrary_precision`): read back as the first key of an
/// object, that object turns into a number or fails to read. No value may carry it as a key.
pub(crate) const RESERVED_KEY: &str = "$serde_json::private::Number";

/// Where `text` writes [`RESERVED_KEY`], in any spelling, as the key of an object: the ranges of those string literals.
pub(crate) fn reserved_keys(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut found = Vec::new();
    // Without an escape the key stands in the text as it is.
    if !text.contains('\\') && !text.contains(RESERVED_KEY) {
        return found;
    }
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'"' {
            at += 1;
            continue;
        }
        let start = at;
        at += 1;
        let mut escaped = false;
        while at < bytes.len() && bytes[at] != b'"' {
            escaped |= bytes[at] == b'\\';
            at += if bytes[at] == b'\\' { 2 } else { 1 };
        }
        if at >= bytes.len() {
            break; // Unterminated: the reader refuses the text.
        }
        at += 1;
        let literal = &text[start..at];
        let named = if escaped {
            serde_json::from_str::<String>(literal).is_ok_and(|key| key == RESERVED_KEY)
        } else {
            &literal[1..literal.len() - 1] == RESERVED_KEY
        };
        if named && text[at..].trim_start().starts_with(':') {
            found.push(start..at);
        }
    }
    found
}

/// Refuse a text a caller or a host gave that has [`RESERVED_KEY`] as a key.
fn refuse_reserved_key(text: &str) -> serde_json::Result<()> {
    if reserved_keys(text).is_empty() {
        return Ok(());
    }
    Err(serde::de::Error::custom(format!(
        "the object key \"{RESERVED_KEY}\" is reserved and cannot be carried"
    )))
}

/// Read a JSON text a host gave as it is, [`refuse_reserved_key`] first.
pub(crate) fn parse_json_text(text: &str) -> serde_json::Result<Value> {
    refuse_reserved_key(text)?;
    serde_json::from_str(text)
}

/// How deep the lists and objects of one JSON text may nest for serde_json to read it (`json_depth.read`).
const READ_DEPTH: usize = 127;

/// The most levels an internal wrapper (a host question of `ish_ffi_union_variant`, an envelope) adds around a value.
pub(crate) const WRAPPER_DEPTH: usize = 4;

/// Read JSON that may nest `wrapper` levels past [`READ_DEPTH`]. The nesting is counted before anything recurses, so a
/// deeper text is refused by serde_json's own limit and no text can overflow the stack.
pub(crate) fn read_wrapped<'a, T: serde::Deserialize<'a>>(
    text: &'a str,
    wrapper: usize,
) -> serde_json::Result<T> {
    if wrapper == 0 || !nests_within(text, READ_DEPTH + wrapper) {
        return serde_json::from_str(text);
    }
    let mut reader = serde_json::Deserializer::from_str(text);
    reader.disable_recursion_limit();
    let value = T::deserialize(&mut reader)?;
    reader.end()?;
    Ok(value)
}

/// Whether no more than `limit` lists and objects are open at once in `text`.
fn nests_within(text: &str, limit: usize) -> bool {
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    text.bytes().all(|byte| {
        if quoted {
            quoted = escaped || byte != b'"';
            escaped = !escaped && byte == b'\\';
        } else {
            match byte {
                b'"' => quoted = true,
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        depth <= limit
    })
}

/// Writes a number no 64-bit float can hold as its text where a model wrote it, in the `arguments` of a tool call: the run told the model,
/// and its events and its answer still show what the model sent.
pub(crate) fn readable_arguments(mut data: Value) -> Value {
    fn walk(value: &mut Value, written_by_model: bool) {
        match value {
            Value::Number(_) if written_by_model && has_out_of_range_number(value) => {
                *value = Value::String(value.to_string());
            }
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| walk(item, written_by_model)),
            Value::Object(members) => members
                .iter_mut()
                .for_each(|(key, member)| walk(member, written_by_model || key == "arguments")),
            _ => {}
        }
    }
    if has_out_of_range_number(&data) {
        walk(&mut data, false);
    }
    data
}

/// The envelope of an operation's data; data with a number no 64-bit float can hold is `decode_failed` in every host, except in the
/// arguments a model wrote ([`readable_arguments`]).
fn success_envelope(data: Value) -> Value {
    let data = readable_arguments(data);
    if has_out_of_range_number(&data) {
        return host_failure::host_code_envelope("decode_failed", json!({}));
    }
    // Moved in, not `json!`: that would serialize the whole answer into a second copy.
    let mut envelope = serde_json::Map::new();
    envelope.insert("ok".into(), Value::Bool(true));
    envelope.insert("data".into(), data);
    Value::Object(envelope)
}

/// The compact text of `value`, as `Value::to_string` writes it, without going through the formatter.
fn json_text(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

/// The same refusal as the failure report of a host request: whatever the request was for (a tool, a model, a lifecycle or
/// storage handler), its caller reads the code and the message as it reads a host's own report. `side` says whose number it was
/// (`classify_host_tool_failure`).
fn out_of_range_refusal(side: &str) -> String {
    let refusal = host_failure::host_code_envelope("decode_failed", json!({}));
    json!({"type": side, "message": refusal["error"], "code": refusal["code"]}).to_string()
}

/// The refusal of a request Rust did not send to the host.
fn out_of_range_request() -> String {
    out_of_range_refusal("RequestError")
}

/// The refusal of an answer the host gave.
fn out_of_range_answer() -> String {
    out_of_range_refusal("AnswerError")
}

/// The words of an error without the marks that tell [`coded_error_envelope`] its code: what goes into a typed
/// error, which has a code of its own and passes its message on as it is.
pub(crate) fn plain_text(error: String) -> String {
    let envelope = error_envelope(error);
    envelope["error"].as_str().unwrap_or_default().to_string()
}

fn coded_error_envelope(error: String) -> Value {
    if let Some(payload) = error.strip_prefix(TYPED_RUNNER_ERROR_PREFIX) {
        if let Ok(typed) = serde_json::from_str::<Value>(payload) {
            let mut message = typed["message"].as_str().unwrap_or_default().to_string();
            // A coded error (a failing lifecycle hook) keeps its code and bare message.
            let coded = message
                .strip_prefix(CODED_ERROR_PREFIX)
                .and_then(|rest| rest.split_once(':'))
                .map(|(code, text)| (code.to_string(), text.to_string()));
            if let Some((_, text)) = &coded {
                message = text.clone();
            }
            // Existing stable codes (timeouts, ...) keep their meaning. A cancellation does not take the place of a
            // hook's own code: a text that only begins like one is the hook's (a real one is not coded, see the
            // lifecycle call).
            let stable = stable_error_code(&message).map(str::to_string);
            let own = coded.as_ref().map(|(code, _)| code.clone());
            let code = match own {
                Some(own) if stable.as_deref() == Some("stream_cancelled") => Some(own),
                own => stable.or(own),
            }
            .or_else(|| typed["code"].as_str().map(str::to_string));
            let details = match &coded {
                Some((code, _)) => json!({"kind": code, "message": message}),
                None => typed["details"].clone(),
            };
            let mut envelope = json!({"ok": false, "error": message, "details": details});
            if let Some(code) = code {
                envelope["code"] = json!(code);
            }
            return envelope;
        }
    }
    if let Some(message) = error.strip_prefix(INVALID_ARGUMENT_PREFIX) {
        return json!({"ok": false, "error": message, "code": "invalid_argument"});
    }
    if let Some((code, message)) = error
        .strip_prefix(CODED_ERROR_PREFIX)
        .and_then(|rest| rest.split_once(':'))
    {
        let mut envelope = json!({"ok": false, "error": message, "code": code});
        if code == "invalid_type" {
            envelope["details"] =
                json!({"message": message.strip_prefix("TypeError: ").unwrap_or(message)});
        }
        return envelope;
    }
    if let Some(payload) = error.strip_prefix(SUBAGENT_GUARD_ERROR_PREFIX) {
        if let Ok(refusal) =
            serde_json::from_str::<crate::engine::subagents::DelegationRefusal>(payload)
        {
            let mut details = json!({
                "depth": refusal.depth,
                "max_depth": refusal.max_depth,
                "chain": refusal.chain,
            });
            if let Some(target_agent) = refusal.target_agent {
                details["target_agent"] = json!(target_agent);
            }
            return json!({
                "ok": false,
                "error": refusal.message,
                "code": refusal.code,
                "details": details,
            });
        }
    }
    if let Some(code) = stable_error_code(&error) {
        return json!({"ok": false, "error": error, "code": code});
    }
    json!({"ok": false, "error": error})
}

/// The text of `ish_caps::jobs::JobError::NotFound`: `end_job` named a job id the session does not know.
const JOB_NOT_FOUND_PREFIX: &str = "job not found: ";

/// Whether `error` is Rust's cancellation: it begins with the mark, also as the failure of a tool that ended a run.
/// A text that only quotes the mark further on is not one.
pub(crate) fn is_cancellation_text(error: &str) -> bool {
    error
        .trim_start_matches("ToolExecutionError: ")
        .starts_with("StreamCancelled:")
}

/// Machine codes for failures hosts must be able to recognise without matching message text.
/// Every code is also listed in `schemas/error-codes.json`.
///
/// * `invalid_argument`: a request argument was rejected (invalid capacity, limit, persistence
///   mode or overflow policy); the text is the validation message.
/// * `invalid_type` (via [`invalid_type`]): a request value has the wrong JSON type; `details.message`.
/// * `revision_conflict` (via [`coded_error`]): a context write lost an optimistic-concurrency race.
/// * `security_policy_violation` (via [`coded_error`]): secret unmasking was refused by the security policy.
/// * `manual_reconciliation_required`: a side effect intent is unreconciled and needs a person.
/// * `job_not_found`: `end_job` named a background job id the session does not know (`details.job_id`).
/// * `stream_cancelled`: the run or call was cancelled (a cancellation token fired, also before
///   the call started; a workflow run or step stopped by its token).
/// * `host_callback_not_registered`: a tool or side effect needs a host callback the host did
///   not register.
/// * `status_lookup_not_provided`: a `StatusLookup` side effect needs a status lookup callback.
/// * `stream_handler_failed`: the host reported through `ish_ffi_cancellation_token_fail` that a
///   stream or event handler failed.
/// * `handler_timeout`: a completion-mode host callback did not complete within its deadline.
/// * `catalog_page_limit` / `catalog_cursor_repeated`: an MCP catalog's pagination reached its page limit or
///   repeated a cursor.
///
/// Read from the text: these failures cross the lower crates as plain text, often inside another error, so a code
/// cannot travel with them without a change of those crates' error types. `texts_a_code_is_read_from` pins them.
fn stable_error_code(error: &str) -> Option<&'static str> {
    if error.starts_with(completion::STREAM_HANDLER_FAILED_PREFIX) {
        Some("stream_handler_failed")
    } else if error.starts_with(completion::HANDLER_TIMEOUT_PREFIX) {
        Some("handler_timeout")
    } else if is_cancellation_text(error)
        || matches!(
            error,
            "operation cancelled"
                | "workflow graph cancelled"
                | "workflow sequence cancelled"
                | "workflow step cancelled"
        )
    {
        Some("stream_cancelled")
    } else if error.starts_with(JOB_NOT_FOUND_PREFIX) {
        Some("job_not_found")
    } else if error.starts_with("no callback registered for ") {
        Some("host_callback_not_registered")
    } else if error.starts_with(MANUAL_RECONCILIATION_PREFIX) {
        Some("manual_reconciliation_required")
    } else if error.contains("Status lookup required but not provided") {
        Some("status_lookup_not_provided")
    } else if error.starts_with(crate::caps::mcp::CATALOG_PAGE_LIMIT_ERROR_PREFIX) {
        Some("catalog_page_limit")
    } else if error == crate::caps::mcp::CATALOG_REPEATED_CURSOR_ERROR {
        Some("catalog_cursor_repeated")
    } else {
        None
    }
}

/// The JSON error envelope the C ABI returns for an agent run error. Bindings
/// that build their own runner use it to report the same `error`, `code` and
/// `details` (approval required, refused delegation).
pub fn agent_run_error_envelope(error: String) -> Value {
    error_envelope(error)
}

#[doc(alias = "ish_stream_callback")]
pub type IshStreamEventCallback =
    unsafe extern "C" fn(event_json: *const c_char, user_data: *mut c_void);
/// Host tool callback receives an invocation JSON object containing `name` and
/// `arguments`. It returns status 0 for success or nonzero for tool failure,
/// and sets result_utf8 to a NUL-terminated UTF-8 result owned by the host.
/// Rust copies the result before calling release_result exactly once. Both
/// callbacks and user_data must remain valid and thread-safe for the run.
///
/// Tool names beginning `__ish_` are reserved for Rust-defined invocations.
/// When an agent request declares `host_subagents`, Rust owns the model-facing
/// `task` tool: it normalises the model's arguments, answers unknown names
/// itself, refuses circular delegation, and calls this callback with
/// tool_name `__ish_host_subagent` and arguments_json
/// {subagent_name,prompt,context,prepared_prompt,source_data,delegation}.
/// The result text becomes the `task` tool result. Pass `delegation`
/// unchanged on a nested agent run so Rust can apply the depth guard.
/// When an agent request declares `host_persistence` (true, or {"hooks":[...]}),
/// Rust calls this callback with tool_name `__ish_host_persistence` and
/// arguments_json {"hook": start_trace | get_session_history | log_span |
/// end_trace | save_session_message, ...fields} for each declared hook, at the
/// points of the run it decides (callbacks.host_persistence); the result is
/// the hook's JSON value (the session's messages for get_session_history).
/// When an agent request lists `registered_tools`, Rust fails the run with
/// "no callback registered for tool '<name>'" before the first model call for
/// any planned host tool that is not listed, and reports the same text when
/// the callback returns a nonzero status with an empty result. The contract is
/// published in crates/ish-core/schemas/host-callbacks.json
/// (entry_point_families.agent_run, callbacks.host_subagent, callbacks.host_persistence).
///
/// Host-language tool callback. Status 0 means success; a nonzero status makes
/// the result text the failure report: compact JSON {"type", "message"} plus
/// "code" and "details" (any JSON) for a typed ISH error ("type" only marks the report and is never
/// read; plain text is the message). Rust classifies it once: code
/// approval_required and the fatal codes end the run with that code,
/// tool_errors "raise" ends it with host_callback_failed, otherwise the model
/// sees "Error executing tool '<name>': <message>". The matching release
/// callback is invoked after Rust copies the result.
/// Lifetime: the callback, its release callback and user_data are used only until
/// the entry point that received them returns. A cancelled run stops waiting for
/// a tool call (a read-only tool at once, any other after a 10 s grace) and
/// records its outcome, but an agent run entry point still returns only after
/// every tool, model and lifecycle callback it started has returned and been
/// released, so user_data may be freed as soon as the call returns.
#[doc(alias = "ish_tool_callback")]
pub type IshToolCallCallback = unsafe extern "C" fn(
    tool_name: *const c_char,
    arguments_json: *const c_char,
    result_utf8: *mut *const c_char,
    user_data: *mut c_void,
) -> i32;
pub type IshToolResultFreeCallback =
    unsafe extern "C" fn(result_utf8: *const c_char, user_data: *mut c_void);
/// Storage callback responses are raw JSON values: get returns a record or
/// null, put any JSON value, put_if/delete booleans, and query an array.
/// The host callback and result-free callback must be thread-safe.
///
/// Host storage operation callback. It receives one JSON request and writes
/// one JSON response. The response is copied before its release callback runs.
pub type IshStorageCallback = unsafe extern "C" fn(
    request_json: *const c_char,
    response_json: *mut *const c_char,
    user_data: *mut c_void,
) -> i32;
pub type IshStorageResultFreeCallback =
    unsafe extern "C" fn(response_json: *const c_char, user_data: *mut c_void);
/// Called exactly once when the last Rust reference to a registered connector
/// is dropped after its persistence handle is closed.
pub type IshStorageCloseCallback = unsafe extern "C" fn(user_data: *mut c_void);
/// Lifecycle request JSON contains {event, context, chunk}. Return 0 and set
/// result_context_json to a host-owned, NUL-terminated LifecycleContext JSON
/// value to apply mutations; return 1 for no change; any other status fails
/// the run (a non-null result_context_json is then the failure text). Rust
/// calls release_context exactly once for each non-null result.
pub type IshLifecycleCallback = unsafe extern "C" fn(
    request_json: *const c_char,
    result_context_json: *mut *const c_char,
    user_data: *mut c_void,
) -> i32;
pub type IshLifecycleResultFreeCallback =
    unsafe extern "C" fn(context_json: *const c_char, user_data: *mut c_void);
/// Host model callback receives HostModelRequest JSON (messages, tool schemas,
/// output_schema, and model options) and returns ModelResponse JSON. Return 0
/// on success; Rust calls release_model exactly once for each non-null result.
/// It may be called on a native callback thread and concurrently with other callbacks.
#[doc(alias = "ish_model_callback")]
pub type IshModelCallCallback = unsafe extern "C" fn(
    request_json: *const c_char,
    response_json: *mut *const c_char,
    user_data: *mut c_void,
) -> i32;
pub type IshModelResultFreeCallback =
    unsafe extern "C" fn(response_json: *const c_char, user_data: *mut c_void);
pub type IshPolicyCheckCallback =
    unsafe extern "C" fn(request_json: *const c_char, user_data: *mut c_void) -> i32;
/// Decision callback returns a JSON bool or {"allowed":bool,"reason":string,
/// "sanitized_payload":string|null}. Rust validates the result and applies
/// sanitized replacements to resolved source references. The free callback
/// releases result_json after Rust copies it. Both callbacks and user_data must
/// remain valid and thread-safe for the duration of the run.
///
/// Host policy callback that writes a borrowed JSON decision through `result`.
/// Return 0 on success; the matching free callback releases the result.
pub type IshPolicyDecisionCallback = unsafe extern "C" fn(
    request_json: *const c_char,
    result_json: *mut *const c_char,
    user_data: *mut c_void,
) -> i32;
pub type IshPolicyDecisionFreeCallback =
    unsafe extern "C" fn(result_json: *const c_char, user_data: *mut c_void);
/// Completion-based host callbacks. In this mode Rust never blocks inside a
/// host function pointer. When it needs a handler or tool it calls `notify`
/// with a pending request (id, name, args_json) and waits on that id only; the
/// host returns from `notify` at once (it must not block or call back into the
/// same run synchronously) and completes the id later, from any thread, with
/// ish_ffi_callback_complete, ish_ffi_callback_fail or ish_ffi_callback_cancel.
/// Several requests of one run can be outstanding at the same time, so
/// asynchronous host handlers run concurrently and one handler may wait on
/// another. `name` and `args_json` are borrowed for the duration of `notify`
/// and must be copied. Ids are process-wide, start at 1 and are never reused.
/// The reserved name "__ish_cancel" with id 0 and {"id","reason"} tells the
/// host that pending request `id` was abandoned (reason "cancelled" or
/// "timeout"); no completion is expected for id 0 and a late completion of the
/// abandoned id returns status 2. The ish_ffi_callback_* functions return 0 on
/// success, 1 if the id was never issued, 2 if it already finished (completed,
/// cancelled, timed out or abandoned) and 3 for a NULL or non-UTF-8 string; they
/// are safe for any id. Completion text is a JSON text for named handlers and
/// the tool result text for agent tools; ish_ffi_callback_fail is the handler's
/// error (a nonzero status of the synchronous callbacks).
///
/// Completion-mode host callback notification `(id, name, args_json, user_data)`. The strings are
/// borrowed for the call. The host must return promptly and later complete `id` from any thread
/// with `ish_ffi_callback_complete`, `ish_ffi_callback_fail` or `ish_ffi_callback_cancel`.
pub type IshCompletionCallback = unsafe extern "C" fn(
    id: u64,
    name: *const c_char,
    args_json: *const c_char,
    user_data: *mut c_void,
);
/// Opaque, thread-safe cancellation handle for a Rust-owned agent stream.
pub struct IshCancellationToken {
    token: CancellationToken,
    failure: Arc<ParkingMutex<Option<String>>>,
}

/// The cancellation token of a run together with the failure slot of its host handlers.
#[derive(Clone)]
pub(crate) struct RunCancellation {
    pub(crate) token: CancellationToken,
    pub(crate) failure: Arc<ParkingMutex<Option<String>>>,
}

impl IshCancellationToken {
    pub(crate) fn run_cancellation(&self) -> RunCancellation {
        RunCancellation {
            token: self.token.clone(),
            failure: self.failure.clone(),
        }
    }
}

struct CDataPlaneAccessControl {
    callback: IshPolicyCheckCallback,
    user_data: usize,
}

// The public C contract requires callback state to be valid and thread-safe
// for concurrent invocation; storing the opaque pointer as an integer avoids
// exposing a raw pointer to Rust's Send/Sync auto-trait analysis.
unsafe impl Send for CDataPlaneAccessControl {}
unsafe impl Sync for CDataPlaneAccessControl {}

impl crate::permissions::DataPlaneAccessControl for CDataPlaneAccessControl {
    fn check_access(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload_length: usize,
    ) -> Result<bool, String> {
        let request = json!({
            "calling_agent": calling_agent,
            "source_tool": source_tool,
            "target_tool": target_tool,
            "payload_length": payload_length,
        });
        let request = CString::new(request.to_string())
            .map_err(|error| format!("Invalid policy request JSON: {error}"))?;
        let callback = self.callback;
        let user_data = self.user_data;
        let (decision, failure) =
            run_on_host_callback_thread_sync("ish-policy-callback", move || {
                let decision = unsafe { callback(request.as_ptr(), user_data as *mut c_void) };
                (decision, host_failure::take_pending())
            })?;
        match decision {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(host_failure::record_taken(
                failure,
                "policy",
                None,
                "C policy callback returned an invalid decision; expected 0 or 1".into(),
            )),
        }
    }
}

struct CJsonDataPlaneAccessControl {
    callback: IshPolicyDecisionCallback,
    release: IshPolicyDecisionFreeCallback,
    user_data: usize,
    /// Holds what `user_data` points to while a session turn uses it; `None` in a run.
    _keep: HostShare,
}

unsafe impl Send for CJsonDataPlaneAccessControl {}
unsafe impl Sync for CJsonDataPlaneAccessControl {}

/// A policy that answers an agent run's policy requests ({action, calling_agent, source_tool,
/// target_tool, payload or payload_length}); Rust normalizes each answer.
pub(crate) trait PolicyDecisions: Send + Sync {
    fn decision(
        &self,
        action: crate::permissions::PolicyCallbackAction,
        request: Value,
    ) -> Result<crate::permissions::PolicyCallbackDecision, String>;
}

/// An agent run's data-plane access control that asks a [`PolicyDecisions`].
pub(crate) struct DecisionAccessControl<P>(pub(crate) P);

impl PolicyDecisions for CJsonDataPlaneAccessControl {
    fn decision(
        &self,
        action: crate::permissions::PolicyCallbackAction,
        request: Value,
    ) -> Result<crate::permissions::PolicyCallbackDecision, String> {
        let request = CString::new(request.to_string())
            .map_err(|error| format!("Invalid policy request JSON: {error}"))?;
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let ask = move || {
            let mut result_ptr = std::ptr::null();
            let status =
                unsafe { callback(request.as_ptr(), &mut result_ptr, user_data as *mut c_void) };
            let failure = (status != 0).then(host_failure::take_pending).flatten();
            if result_ptr.is_null() {
                return Ok((status, None, failure));
            }
            let result_text = unsafe { CStr::from_ptr(result_ptr) }
                .to_str()
                .map(str::to_owned)
                .map_err(|error| format!("C policy callback returned invalid UTF-8: {error}"));
            unsafe { release(result_ptr, user_data as *mut c_void) };
            result_text.map(|text| (status, Some(text), failure))
        };
        // A session turn asks from a worker of the runtime, which other turns need meanwhile.
        let (status, result_text, failure) = off_the_worker(|| {
            run_on_host_callback_thread_sync("ish-policy-decision-callback", ask)
        })??;
        if status != 0 {
            // The host's failure report, when it left one, is the failure's message.
            let report = result_text
                .filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| {
                    format!("C policy decision callback failed with status {status}")
                });
            return Err(host_failure::record_taken(failure, "policy", None, report));
        }
        let result_text = result_text
            .ok_or_else(|| format!("C policy decision callback failed with status {status}"))?;
        let parsed = serde_json::from_str::<Value>(&result_text).map_err(|error| {
            format!(
                "C policy callback returned invalid JSON: {}",
                json_reason(&error)
            )
        });
        crate::permissions::normalize_policy_callback_result(action, &parsed?)
    }
}

impl<P: PolicyDecisions> crate::permissions::DataPlaneAccessControl for DecisionAccessControl<P> {
    fn check_access(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload_length: usize,
    ) -> Result<bool, String> {
        Ok(self
            .0
            .decision(
                crate::permissions::PolicyCallbackAction::Authorize,
                json!({
                    "action": "authorize",
                    "calling_agent": calling_agent,
                    "source_tool": source_tool,
                    "target_tool": target_tool,
                    "payload_length": payload_length,
                }),
            )?
            .allowed)
    }

    fn sanitize_payload(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload: &str,
    ) -> Result<Option<String>, String> {
        let decision = self.0.decision(
            crate::permissions::PolicyCallbackAction::Sanitize,
            json!({
                "action": "sanitize",
                "calling_agent": calling_agent,
                "source_tool": source_tool,
                "target_tool": target_tool,
                "payload": payload,
            }),
        )?;
        if !decision.allowed {
            return Err(decision
                .reason
                .unwrap_or_else(|| "Custom policy denied sanitization".to_string()));
        }
        Ok(decision.sanitized_payload)
    }
}

struct CJsonLifecycleObserver {
    callback: IshLifecycleCallback,
    release: IshLifecycleResultFreeCallback,
    user_data: usize,
    /// Holds what `user_data` points to while a session turn uses it; `None` in a run.
    _keep: HostShare,
}

unsafe impl Send for CJsonLifecycleObserver {}
unsafe impl Sync for CJsonLifecycleObserver {}

#[async_trait::async_trait]
impl crate::interceptors::LifecycleObserver for CJsonLifecycleObserver {
    async fn dispatch(
        &self,
        event: crate::interceptors::LifecycleEvent,
        context: &mut crate::interceptors::LifecycleContext,
        chunk: Option<&str>,
    ) -> Result<(), String> {
        let request = CString::new(
            json!({
                "event": event.as_str(),
                "context": context,
                "chunk": chunk,
            })
            .to_string(),
        )
        .map_err(|error| format!("Invalid lifecycle request JSON: {error}"))?;
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let (status, result_text, failure) =
            run_on_host_callback_thread_for("ish-lifecycle-callback", user_data, move || {
                let mut result_ptr = std::ptr::null();
                let status = unsafe {
                    callback(request.as_ptr(), &mut result_ptr, user_data as *mut c_void)
                };
                let failure = (status != 0 && status != 1)
                    .then(host_failure::take_pending)
                    .flatten();
                if result_ptr.is_null() {
                    return Ok((status, None, failure));
                }
                let text = unsafe { CStr::from_ptr(result_ptr) }
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|error| format!("Lifecycle context is not UTF-8: {error}"));
                unsafe { release(result_ptr, user_data as *mut c_void) };
                text.map(|text| (status, Some(text), failure))
            })
            .await??;
        if status == 0 {
            let result_text =
                result_text.ok_or("C lifecycle callback returned success without a context")?;
            if let Some(replaced) = lifecycle_replacement(context, &result_text)? {
                *context = replaced;
            }
            Ok(())
        } else {
            if status == 1 {
                Ok(())
            } else {
                // A failing host may leave its error text in the result: the run fails with that text
                // as its message and code `lifecycle_hook_failed`, like a failing model handler.
                let event = Some(event.as_str());
                match result_text.filter(|text| !text.trim().is_empty()) {
                    // Rust's own answer for a request it gave up: the run was cancelled, the hook did not fail.
                    Some(cause) if failure.is_none() && cause == completion::CANCELLED => {
                        Err(cause)
                    }
                    Some(cause) => Err(coded_error(
                        "lifecycle_hook_failed",
                        host_failure::record_taken(failure, "lifecycle", event, cause),
                    )),
                    None => Err(host_failure::record_taken(
                        failure,
                        "lifecycle",
                        event,
                        format!("C lifecycle callback failed with status {status}"),
                    )),
                }
            }
        }
    }

    fn dispatch_chunk(
        &self,
        context: &crate::interceptors::LifecycleContext,
        chunk: &str,
    ) -> Result<(), String> {
        let request = CString::new(
            json!({
                "event": "model_chunk",
                "context": context,
                "chunk": chunk,
            })
            .to_string(),
        )
        .map_err(|error| format!("Invalid lifecycle chunk request JSON: {error}"))?;
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let status = run_on_host_callback_thread_sync("ish-lifecycle-chunk-callback", move || {
            let mut result_ptr = std::ptr::null();
            let status =
                unsafe { callback(request.as_ptr(), &mut result_ptr, user_data as *mut c_void) };
            if !result_ptr.is_null() {
                unsafe { release(result_ptr, user_data as *mut c_void) };
            }
            status
        })?;
        match status {
            0 | 1 => Ok(()),
            status => Err(format!(
                "C lifecycle chunk callback failed with status {status}"
            )),
        }
    }
}

fn coerce_host_model_response_types(object: &mut serde_json::Map<String, Value>) {
    const COUNTS: [&str; 6] = [
        "prompt_tokens",
        "completion_tokens",
        "cached_prompt_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
        "total_tokens",
    ];
    if object
        .get("content")
        .is_some_and(|content| !content.is_string())
    {
        object.insert("content".into(), Value::Null);
    }
    for name in COUNTS {
        match object.get(name) {
            Some(Value::Bool(flag)) => {
                let count = u64::from(*flag);
                object.insert(name.into(), json!(count));
            }
            Some(count) if count.as_u64().is_none() => {
                object.remove(name);
            }
            _ => {}
        }
    }
    for name in ["provider", "model"] {
        if object.get(name).is_some_and(|field| !field.is_string()) {
            object.remove(name);
        }
    }
    for name in ["estimated_cost_usd", "latency_ms"] {
        let valid = |field: &Value| {
            field.is_null() || field.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0)
        };
        if object.get(name).is_some_and(|field| !valid(field)) {
            object.remove(name);
        }
    }
    if object
        .get("cost_rate_provenance")
        .filter(|field| !field.is_null())
        .is_some_and(|field| {
            serde_json::from_value::<crate::types::CostRateProvenance>(field.clone()).is_err()
        })
    {
        object.remove("cost_rate_provenance");
    }
    match object.get_mut("tool_calls") {
        Some(Value::Array(calls)) => {
            for call in calls.iter_mut() {
                if !call.is_object() {
                    *call = json!({});
                }
                let call = call.as_object_mut().expect("a tool call is an object here");
                if call
                    .get("id")
                    .is_some_and(|id| !id.is_null() && !id.is_string())
                {
                    call.remove("id");
                }
                if call
                    .get("name")
                    .is_some_and(|name| !name.is_null() && !name.is_string())
                {
                    call.remove("name");
                }
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => {
            object.remove("tool_calls");
        }
    }
}

/// JSON text a host callback returned, read as JSON; a bare `NaN`, `Infinity` or `-Infinity` (which
/// hosts such as Python write for non-finite floats) is read as null, as the 0.1.2 bindings did.
pub(crate) fn parse_host_json(text: &str) -> Result<Value, serde_json::Error> {
    refuse_reserved_key(text)?;
    serde_json::from_str(text).or_else(|error| {
        let mut out = String::with_capacity(text.len());
        let (mut in_string, mut escaped, mut rest) = (false, false, text);
        while let Some(ch) = rest.chars().next() {
            if in_string {
                in_string = escaped || ch != '"';
                escaped = !escaped && ch == '\\';
            } else if ch == '"' {
                in_string = true;
            } else if let Some(token) = ["-Infinity", "Infinity", "NaN"]
                .into_iter()
                .find(|token| rest.starts_with(token))
            {
                out.push_str("null");
                rest = &rest[token.len()..];
                continue;
            }
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
        serde_json::from_str(&out).map_err(|_| error)
    })
}

/// Synchronous C-ABI adapter for host model providers. The Rust model trait is
/// async, while the callback stays synchronous so C-ABI hosts share one buffer
/// ownership and lifetime contract.
struct CHostModelCallback {
    callback: IshModelCallCallback,
    release: IshModelResultFreeCallback,
    user_data: usize,
    /// Holds what `user_data` points to while a session turn uses it; `None` in a run.
    _keep: HostShare,
}

/// Fill optional host-model response fields with the shared defaults before
/// deserializing into the engine's required ModelResponse representation.
/// A host may report an absent field as null or an empty string: both take the default. Each tool
/// call gets the defaults a host object without that attribute reads as (`id` "tc_0", `name` "",
/// `arguments` {}).
///
/// A field of the wrong type also takes its default instead of failing the response (as the
/// 0.1.2 bindings read host objects): non-string `content`, an empty or non-string `provider` /
/// `model`, a token count that is not a non-negative integer (a boolean counts as 0 or 1), an
/// `estimated_cost_usd` / `latency_ms` that is not a finite non-negative number, a
/// `cost_rate_provenance` that does not parse, a non-array `tool_calls`, and a tool call's
/// non-string `id` / `name` (a non-object call reads as a call with every default).
pub fn normalize_host_model_response(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        coerce_host_model_response_types(object);
        // `content` keeps an empty string: that is a real (empty) answer.
        const DEFAULTED: [&str; 11] = [
            "tool_calls",
            "prompt_tokens",
            "completion_tokens",
            "cached_prompt_tokens",
            "cache_write_tokens",
            "reasoning_tokens",
            "provider",
            "model",
            "estimated_cost_usd",
            "cost_rate_provenance",
            "latency_ms",
        ];
        object.retain(|key, field| {
            !(DEFAULTED.contains(&key.as_str()) && (field.is_null() || field.as_str() == Some("")))
        });
        if let Some(Value::Array(calls)) = object.get_mut("tool_calls") {
            for call in calls.iter_mut().filter_map(Value::as_object_mut) {
                if call
                    .get("id")
                    .is_none_or(|id| id.is_null() || id.as_str() == Some(""))
                {
                    call.insert("id".into(), json!("tc_0"));
                }
                if call.get("name").is_none_or(Value::is_null) {
                    call.insert("name".into(), json!(""));
                }
                // Absent, or the empty text a provider sends for a call without arguments.
                if call.get("arguments").is_none_or(|arguments| {
                    arguments.is_null() || arguments.as_str().is_some_and(|t| t.trim().is_empty())
                }) {
                    call.insert("arguments".into(), json!({}));
                }
            }
        }
        object.entry("content").or_insert(Value::Null);
        object.entry("tool_calls").or_insert_with(|| json!([]));
        object.entry("prompt_tokens").or_insert_with(|| json!(0));
        object
            .entry("cached_prompt_tokens")
            .or_insert_with(|| json!(0));
        object
            .entry("cache_write_tokens")
            .or_insert_with(|| json!(0));
        object
            .entry("completion_tokens")
            .or_insert_with(|| json!(0));
        object.entry("reasoning_tokens").or_insert_with(|| json!(0));
        let prompt = object
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let completion = object
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        object
            .entry("total_tokens")
            .or_insert_with(|| json!(prompt.saturating_add(completion)));
        object.entry("latency_ms").or_insert_with(|| json!(0.0));
        object.entry("provider").or_insert_with(|| json!("host"));
        object.entry("model").or_insert_with(|| json!("custom"));
    }
}

#[cfg(test)]
mod host_model_response_tests {
    use super::normalize_host_model_response;
    use serde_json::{json, Value};

    #[test]
    fn a_call_with_empty_argument_text_has_no_arguments_and_other_text_is_kept() {
        let mut response: Value = json!({"tool_calls": [
            {"id": "a", "name": "t", "arguments": ""},
            {"id": "b", "name": "t", "arguments": "[1]"},
        ]});
        normalize_host_model_response(&mut response);
        assert_eq!(response["tool_calls"][0]["arguments"], json!({}));
        assert_eq!(response["tool_calls"][1]["arguments"], "[1]");
    }

    #[test]
    fn a_tool_operation_is_not_built_from_arguments_that_are_not_an_object() {
        let build = |arguments: Value| {
            super::operation_tool_payload(
                "web.fetch_page",
                &json!({"type": "object"}),
                &json!({"url": "https://example.test/"}),
                Some("params.arguments"),
                &arguments,
            )
        };
        for arguments in [json!(null), json!(""), json!({})] {
            assert_eq!(build(arguments).unwrap()["params"]["arguments"], json!({}));
        }
        for arguments in [json!([]), json!(42), json!("text")] {
            let refused = build(arguments.clone()).unwrap_err();
            assert!(
                refused.contains("must be a JSON object"),
                "{arguments}: {refused}"
            );
        }
    }

    #[test]
    fn host_model_defaults_are_normalized_in_rust() {
        let mut response: Value = json!({"prompt_tokens": 2, "completion_tokens": 3});
        normalize_host_model_response(&mut response);
        assert_eq!(response["content"], Value::Null);
        assert_eq!(response["tool_calls"], json!([]));
        assert_eq!(response["prompt_tokens"], 2);
        assert_eq!(response["completion_tokens"], 3);
        assert_eq!(response["total_tokens"], 5);
        assert_eq!(response["provider"], "host");
        assert_eq!(response["model"], "custom");
    }

    #[test]
    fn null_and_empty_host_fields_take_the_defaults() {
        let mut response: Value = json!({
            "content": "", "provider": "", "model": null, "prompt_tokens": null, "estimated_cost_usd": null,
            "tool_calls": [{"id": null, "name": null, "arguments": null}, {"id": "", "name": "t"}],
        });
        normalize_host_model_response(&mut response);
        assert_eq!(response["content"], "");
        assert_eq!(response["provider"], "host");
        assert_eq!(response["model"], "custom");
        assert_eq!(response["prompt_tokens"], 0);
        assert!(response.get("estimated_cost_usd").is_none());
        assert_eq!(
            response["tool_calls"],
            json!([{"id": "tc_0", "name": "", "arguments": {}}, {"id": "tc_0", "name": "t", "arguments": {}}])
        );
    }

    #[test]
    fn negative_or_non_finite_host_cost_is_dropped() {
        for raw in [
            r#"{"estimated_cost_usd": -0.5}"#,
            r#"{"estimated_cost_usd": Infinity}"#,
            r#"{"estimated_cost_usd": NaN}"#,
            r#"{"estimated_cost_usd": "1.0"}"#,
        ] {
            let mut response = super::parse_host_json(raw).unwrap();
            normalize_host_model_response(&mut response);
            assert!(response.get("estimated_cost_usd").is_none(), "{raw}");
            serde_json::from_value::<crate::types::ModelResponse>(response).unwrap();
        }
        let mut kept = json!({"estimated_cost_usd": 0.25});
        normalize_host_model_response(&mut kept);
        assert_eq!(kept["estimated_cost_usd"], 0.25);
    }

    #[test]
    fn wrongly_typed_host_fields_take_the_defaults() {
        let mut response = super::parse_host_json(
            r#"{"content": 5, "prompt_tokens": 2.0, "completion_tokens": true, "reasoning_tokens": -1,
                "provider": 7, "estimated_cost_usd": NaN, "latency_ms": -Infinity,
                "cost_rate_provenance": "x", "tool_calls": [3, {"id": 9, "name": [], "arguments": {"a": Infinity}}],
                "note": "NaN stays text"}"#,
        )
        .unwrap();
        normalize_host_model_response(&mut response);
        assert_eq!(response["content"], Value::Null);
        assert_eq!(response["prompt_tokens"], 0);
        assert_eq!(response["completion_tokens"], 1);
        assert_eq!(response["reasoning_tokens"], 0);
        assert_eq!(response["total_tokens"], 1);
        assert_eq!(response["provider"], "host");
        assert!(response.get("estimated_cost_usd").is_none());
        assert_eq!(response["latency_ms"], 0.0);
        assert!(response.get("cost_rate_provenance").is_none());
        assert_eq!(response["note"], "NaN stays text");
        assert_eq!(
            response["tool_calls"],
            json!([{"id": "tc_0", "name": "", "arguments": {}}, {"id": "tc_0", "name": "", "arguments": {"a": null}}])
        );
        serde_json::from_value::<crate::types::ModelResponse>(response).unwrap();
        let mut not_a_list = json!({"content": "x", "tool_calls": {"id": "c"}});
        normalize_host_model_response(&mut not_a_list);
        assert_eq!(not_a_list["tool_calls"], json!([]));
        assert!(super::parse_host_json("NaN-ish").is_err());
    }
}

unsafe impl Send for CHostModelCallback {}
unsafe impl Sync for CHostModelCallback {}

impl CHostModelCallback {
    /// One host model call with the request JSON `request`; `chunks` receives the partial output a
    /// completion-mode host delivers with `ish_ffi_callback_chunk`.
    async fn call(
        &self,
        request: Value,
        chunks: Option<completion::ChunkSink>,
    ) -> Result<crate::types::ModelResponse, String> {
        let request = CString::new(request.to_string())
            .map_err(|error| format!("Host model request contains a null byte: {error}"))?;
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let response_text =
            run_on_host_callback_thread_for("ish-host-model-callback", user_data, move || {
                let user_data = user_data as *mut c_void;
                let mut response_ptr = std::ptr::null();
                let mut invoke =
                    || unsafe { callback(request.as_ptr(), &mut response_ptr, user_data) };
                let status = match chunks {
                    Some(sink) => completion::with_chunk_sink(sink, invoke),
                    None => invoke(),
                };
                if response_ptr.is_null() {
                    return Err(host_failure::record(
                        "model",
                        None,
                        format!("Host model callback returned no response (status {status})"),
                    ));
                }
                let response_text = unsafe { CStr::from_ptr(response_ptr) }
                    .to_str()
                    .map(str::to_owned);
                unsafe { release(response_ptr, user_data) };
                let response_text = response_text.map_err(|error| {
                    format!("Host model callback returned invalid UTF-8: {error}")
                })?;
                if status != 0 {
                    return Err(host_failure::record("model", None, response_text));
                }
                Ok(response_text)
            })
            .await??;
        let mut value: Value = parse_host_json(&response_text).map_err(|error| {
            format!(
                "Host model callback returned invalid JSON: {}",
                json_reason(&error)
            )
        })?;
        normalize_host_model_response(&mut value);
        serde_json::from_value(value).map_err(|error| {
            format!("Host model callback returned an invalid ModelResponse: {error}")
        })
    }
}

#[async_trait]
impl crate::models::HostModelCallback for CHostModelCallback {
    async fn generate(
        &self,
        request: crate::models::HostModelRequest,
    ) -> Result<crate::types::ModelResponse, String> {
        let request = serde_json::to_value(&request)
            .map_err(|error| format!("Could not serialize host model request: {error}"))?;
        self.call(request, None).await
    }

    /// A streaming request carries `"stream": true`; a completion-mode host may answer it with
    /// text chunks (`ish_ffi_callback_chunk`) before the response. Without chunks the whole
    /// content is one chunk, as for a host that does not stream.
    async fn generate_stream(
        &self,
        request: crate::models::HostModelRequest,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<crate::types::ModelResponse, String> {
        let mut request = serde_json::to_value(&request)
            .map_err(|error| format!("Could not serialize host model request: {error}"))?;
        request["stream"] = Value::Bool(true);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
        let sink: completion::ChunkSink = Arc::new(move |text| {
            let _ = sender.send(text);
        });
        let call = self.call(request, Some(sink));
        tokio::pin!(call);
        let mut streamed = false;
        let response = loop {
            tokio::select! {
                response = &mut call => break response,
                Some(text) = receiver.recv() => {
                    streamed = true;
                    on_chunk(text);
                }
            }
        };
        while let Ok(text) = receiver.try_recv() {
            streamed = true;
            on_chunk(text);
        }
        let response = response?;
        if !streamed {
            if let Some(content) = response.content.as_ref().filter(|text| !text.is_empty()) {
                on_chunk(content.clone());
            }
        }
        Ok(response)
    }
}

/// `agent.run` with a `stream_handle` through the plain operation (stream mode, see `stream`): `run`
/// runs the agent with an event sink that feeds the stream and the run's token, once the consumer's
/// first pull started the stream. The stream is done on every path out of here, a panic in the run
/// included (its outcome is then the panic's error), so the consumer never waits for a run that is gone.
fn run_streamed_operation(
    handle: &str,
    run: impl FnOnce(
        &mut (dyn FnMut(crate::types::StreamEvent) + Send),
        CancellationToken,
    ) -> Result<Value, String>,
) -> Result<Value, String> {
    let parent = call_cancellation().map(|token| RunCancellation {
        token,
        failure: Arc::new(ParkingMutex::new(None)),
    });
    let (stream, cancellation) = stream::attach(handle, parent.as_ref())?;
    let _end = stream::RunEnd {
        stream: stream.clone(),
        failure: "Rust core panicked during operation",
    };
    let outcome = (|| {
        stream.wait_started();
        if cancellation.token.is_cancelled() {
            return Err(completion::CANCELLED.to_string());
        }
        let sink = stream.clone();
        let mut emit = move |event: crate::types::StreamEvent| {
            if let Ok(value) = serde_json::to_value(&event) {
                sink.push(value);
            }
        };
        run(&mut emit, cancellation.token.clone())
    })();
    stream.finish_and_wait_drained();
    let failure = cancellation.failure.lock().clone();
    let outcome = match failure {
        Some(message) => Err(format!(
            "{}{message}",
            completion::STREAM_HANDLER_FAILED_PREFIX
        )),
        None => outcome,
    };
    stream.record_outcome(&outcome);
    outcome
}

/// The `user_data` of a classic run's host callbacks: dropped when the run returns, it waits for
/// the host callback threads the run started on them (see [`host_callback_threads`]).
struct ClassicCallbacksReturned {
    user_data: Vec<usize>,
    /// [`host_callback_threads::next_number`] when the run started.
    since: u64,
}

impl ClassicCallbacksReturned {
    fn new(user_data: Vec<usize>) -> Self {
        Self {
            user_data,
            since: host_callback_threads::next_number(),
        }
    }
}

impl Drop for ClassicCallbacksReturned {
    fn drop(&mut self) {
        if !self.user_data.is_empty() {
            off_the_worker(|| host_callback_threads::wait_for(&self.user_data, self.since));
        }
    }
}

/// Whether the draft model of `request` is one the host serves.
fn host_draft(request: &Value) -> bool {
    request.pointer("/speculative_draft_model/host") == Some(&Value::Bool(true))
}

fn host_draft_unserved() -> String {
    invalid_argument("speculative_draft_model {\"host\": true} requires the draft-model handler (bit 16 of the completion `handlers` mask)")
}

/// The engine's configuration of a request. Every way into [`RunnerConfig::from_json`] from a request goes through
/// here, so that what a host serves is never read as Rust's own: the options of a host model provider (`host_model`)
/// are its own, its `timeout` included, and a host's draft model is set by whoever holds its function.
fn engine_config(request: &Value, host_model: bool) -> crate::runner::RunnerConfig {
    let mut read = request.clone();
    if host_model {
        if let Some(model) = read.get_mut("model").and_then(Value::as_object_mut) {
            model.remove("timeout");
        }
    }
    if host_draft(request) {
        if let Some(object) = read.as_object_mut() {
            object.remove("speculative_draft_model");
        }
    }
    crate::runner::RunnerConfig::from_json(&read.to_string())
}

/// Completion-mode features of one `agent.run`: staged host tools and a host draft model.
#[derive(Clone, Copy, Default)]
pub(crate) struct HostRunExtras {
    /// Handler bit 8: `"staged": true` host tools are served stage by stage.
    pub(crate) staged_tools: bool,
    /// Handler bit 16: the `speculative_draft_model: {"host": true}` model callback.
    pub(crate) draft_model: Option<(IshModelCallCallback, IshModelResultFreeCallback, usize)>,
}

/// The callbacks of the host application that serve one run, or one turn of a session.
#[derive(Default)]
struct HostCalls {
    tools: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
    lifecycle: Option<(IshLifecycleCallback, IshLifecycleResultFreeCallback, usize)>,
    model: Option<(IshModelCallCallback, IshModelResultFreeCallback, usize)>,
    extras: HostRunExtras,
    /// The turn these callbacks belong to: every adapter built on them holds a share of it.
    keep: HostShare,
}

/// The error of a model configuration that refuses every request, as the run's first model call answers it.
fn configuration_failure(error: String) -> String {
    typed_runner_error_text(&crate::runner::CoreRunnerError::ModelFailure(
        crate::models::ModelError::Configuration(error),
    ))
}

/// Refuses of a built model what its first request would refuse of its configuration.
fn refuse_built_model(model: &dyn crate::models::ModelBackend) -> Result<(), String> {
    model
        .refused_configuration()
        .or_else(|| model.unsendable_configuration())
        .map_or(Ok(()), |error| Err(configuration_failure(error)))
}

/// Refuses of a model configuration what a run of it refuses, without calling a model.
fn refuse_model_config(config: &Value) -> Result<(), String> {
    let model = crate::models::model_backend_from_config(config, None).map_err(caller_mistake)?;
    refuse_built_model(model.as_ref())
}

/// The refusal of a run, a launch or a job for a member that cannot be read.
pub(crate) fn refused_member(refusal: String) -> String {
    match crate::engine::request_members::of_type(&refusal) {
        (true, message) => invalid_type(message),
        (false, message) => invalid_argument(message),
    }
}

/// What a planned agent request runs with.
struct AgentParts {
    model: Arc<dyn crate::models::ModelBackend>,
    tools: Vec<Arc<dyn ToolBackend>>,
    config: RunnerConfig,
}

/// Build the model, the tools and the runner configuration of a planned request, the same for a run and
/// for a turn of a session. `args` is `planned_run.request`, after [`name_output_reader`];
/// `access_control` answers its policy requests.
fn agent_parts(
    planned_run: &PlannedAgentRun,
    args: &Value,
    reg: &UniversalHandleRegistry,
    calls: &HostCalls,
    access_control: Option<Arc<dyn crate::permissions::DataPlaneAccessControl>>,
    // set where the model layer refused the model: a session turn keeps that code
    refused_model: &mut bool,
) -> Result<AgentParts, String> {
    if let Some(unknown) = crate::engine::request_members::unknown_policy_member(args) {
        return Err(host_wire_shape::refusal(host_wire_shape::unknown_option(
            unknown.name,
            &unknown.path,
            Some(unknown.options),
        )));
    }
    crate::engine::request_members::check(args).map_err(refused_member)?;
    let rust_owned_missing_callback_error = args
        .get("registered_tools")
        .is_some_and(|value| !value.is_null());
    let raise_errors = raise_tool_errors(args)?;
    let model_cfg = args.get("model").cloned().unwrap_or_else(|| json!({}));
    let skill_catalog_handle = args
        .get("skill_catalog_handle")
        .and_then(Value::as_str)
        .or_else(|| {
            args.get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|tool| {
                    tool.get("operation").and_then(Value::as_str) == Some("skills.activate")
                })
                .and_then(|tool| tool.pointer("/base_payload/handle"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            args.get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|tool| tool.get("requires_skill").and_then(Value::as_str).is_some())
                .and_then(|tool| tool.get("skill_catalog_handle"))
                .and_then(Value::as_str)
        });
    let catalog_of = |handle: &str| {
        reg.skills
            .get(handle)
            .map(|catalog| catalog.clone())
            .ok_or_else(|| {
                crate::ffi::invalid_argument(format!("Invalid skill catalog handle: {handle}"))
            })
    };
    let skill_catalog = skill_catalog_handle.map(catalog_of).transpose()?;
    validate_unique_tool_names(
        args.get("tools")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default(),
    )?;
    let tools: Vec<Arc<dyn ToolBackend>> = args
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|tool| {
            let metadata = ish_data_plane::tool_backend::normalize_tool_execution_metadata(tool)?;
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let operation = tool.get("operation").and_then(Value::as_str).unwrap_or("");
            // A tool that names a catalog of its own is gated by that one, not the agent's.
            let own_catalog = tool
                .get("skill_catalog_handle")
                .and_then(Value::as_str)
                .map(catalog_of)
                .transpose()?;
            let skill_gate = tool
                .get("requires_skill")
                .and_then(Value::as_str)
                .map(|skill_name| {
                    let catalog = own_catalog
                        .as_ref()
                        .or(skill_catalog.as_ref())
                        .ok_or_else(|| crate::ffi::invalid_argument(format!("Tool '{name}' requires a skill catalog")))?;
                    if catalog.get(skill_name).is_none() {
                        return Err(crate::ffi::invalid_argument(format!("Tool '{name}' references unknown skill '{skill_name}'")));
                    }
                    Ok((catalog.clone(), skill_name.to_string()))
                })
                .transpose()?;
            let schema = tool
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type":"object","properties":{}}));
            if name.is_empty() {
                return Err(invalid_argument("Each agent tool requires a non-empty 'name' field"));
            }
            if matches!(operation, "agent.run" | "workflow.run_step") {
                return Err(
                    "agent.run and workflow.run_step cannot recursively invoke themselves as tools"
                        .to_string(),
                );
            }
            if operation.is_empty() {
                let Some((callback, release, user_data)) = calls.tools else {
                    return Err(crate::ffi::invalid_argument(format!(
                        "Tool '{name}' has no Rust operation; this run requires a host tool callback"
                    )));
                };
                let staged = tool.get("staged").and_then(Value::as_bool).unwrap_or(false);
                if staged && !calls.extras.staged_tools {
                    return Err(crate::ffi::invalid_argument(format!(
                        "Tool '{name}' is staged, which requires the tool-stage handler (bit 8 of the completion `handlers` mask)"
                    )));
                }
                if planned_run.is_host_dispatch_tool(tool) {
                    return planned_run.host_dispatch_tool(
                        tool,
                        Arc::new(CHostSubagentInvoker {
                            callback,
                            release,
                            user_data,
                            _keep: calls.keep.clone(),
                        }),
                    );
                }
                return Ok(Arc::new(HostCallbackTool {
                    workflow: tool.get("entity_type").and_then(Value::as_str)
                        == Some(agent_request::WORKFLOW_ENTITY),
                    name: name.clone(),
                    description: tool.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
                    schema,
                    callback,
                    release,
                    user_data,
                    read_only: metadata.read_only,
                    declared_read_only: ish_data_plane::tool_backend::declared_read_only(tool),
                    return_direct: tool.get("return_direct").and_then(Value::as_bool).unwrap_or(false),
                    exposed: tool.get("exposed_to_model").and_then(Value::as_bool).unwrap_or(true),
                    approval_required: tool.get("requires_approval").and_then(Value::as_bool).unwrap_or(false),
                    secret_paths: tool.get("secret_inputs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
                    raw_handles: tool.get("raw_handles").and_then(Value::as_bool).unwrap_or(false),
                    parallel_safe: metadata.parallel_safe.unwrap_or(metadata.read_only),
                    mutates: metadata.mutates,
                    unfoldable: descriptor_unfoldable(tool),
                    unfold_strategy: descriptor_unfold_strategy(tool),
                    skill_gate,
                    approved_arguments: Arc::new(ParkingMutex::new(
                        args.get("approved_actions")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter(|action| {
                                action.get("name").and_then(Value::as_str) == Some(name.as_str())
                            })
                            .filter_map(|action| action.get("arguments").cloned())
                            .collect(),
                    )),
                    rust_owned_missing_callback_error,
                    staged,
                    raise_errors,
                    _keep: calls.keep.clone(),
                    result_limit: overrides::nonnegative_u64(tool, "max_result_chars")?.map_or(
                        ish_data_plane::tool_backend::ResultLimit::Run,
                        |limit| ish_data_plane::tool_backend::ResultLimit::Chars(
                            usize::try_from(limit).unwrap_or(0),
                        ),
                    ),
                }) as Arc<dyn ToolBackend>);
            }
            json_operation_tool_with_skill_gate(
                tool,
                args.get("approved_actions")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
                skill_gate,
            )
        })
        .collect::<Result<Vec<_>, String>>()?;

    let agent_name = args
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_AGENT_NAME)
        .to_string();
    let mut config = engine_config(args, calls.model.is_some());
    if host_draft(args) {
        let Some((callback, release, user_data)) = calls.extras.draft_model else {
            return Err(host_draft_unserved());
        };
        config.speculative_draft_model =
            Some(Arc::new(crate::models::HostModelBackend::with_options(
                Arc::new(CHostModelCallback {
                    callback,
                    release,
                    user_data,
                    _keep: calls.keep.clone(),
                }),
                args.get("speculative_draft_model")
                    .cloned()
                    .unwrap_or_default(),
            )));
    }
    if let Some(error) = config.request_config_error.take() {
        return Err(refused_member(error));
    }
    config.agent_name = agent_name.clone();
    if let agent_request::WorkspaceRoot::Separate(sandbox) =
        agent_request::workspace_root(args, reg)?
    {
        crate::engine::workplace::set_files(&sandbox, &mut config);
    }
    config.data_plane_access_control = access_control;
    config.lifecycle_observer = calls.lifecycle.map(|(callback, release, user_data)| {
        Arc::new(CJsonLifecycleObserver {
            callback,
            release,
            user_data,
            _keep: calls.keep.clone(),
        }) as Arc<dyn crate::interceptors::LifecycleObserver>
    });
    configure_agent_handles(args, reg, &mut config)?;
    let model: Arc<dyn crate::models::ModelBackend> =
        if let Some((callback, release, user_data)) = calls.model {
            Arc::new(crate::models::HostModelBackend::with_options(
                Arc::new(CHostModelCallback {
                    callback,
                    release,
                    user_data,
                    _keep: calls.keep.clone(),
                }),
                model_cfg.clone(),
            ))
        } else {
            crate::models::model_backend_from_config(
                &model_cfg,
                args.get("timeout").and_then(Value::as_f64),
            )
            .inspect_err(|_| *refused_model = true)
            .map_err(caller_mistake)?
        };
    let mut tools = tools;
    mount_output_readers(args, reg, &mut tools);
    if let Some(definitions) = args.get("subagents") {
        let max_depth = args
            .get("max_depth")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_MAX_DELEGATION_DEPTH);
        let pass_by_reference = args
            .get("pass_by_reference")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let available = subagent_tools(args, reg, &tools);
        // A subagent of a session asks for the host's functions as the session itself does.
        let gated = calls
            .keep
            .is_some()
            .then(|| crate::engine::session::gate::host_functions_gated(&available));
        if let Some(dispatch) = crate::engine::subagents::build_dispatch_tool(
            definitions,
            &model,
            gated.as_ref().unwrap_or(&available),
            &config,
            0,
            Vec::new(),
            max_depth,
            pass_by_reference,
            0,
        )
        .map_err(caller_mistake)?
        {
            if tools.iter().any(|tool| tool.name() == "task") {
                return Err(MIXED_SUBAGENTS_ERROR.into());
            }
            tools.push(dispatch);
        }
    }
    Ok(AgentParts {
        model,
        tools,
        config,
    })
}

#[allow(clippy::too_many_arguments)] // The internal adapter keeps distinct FFI callback families explicit.
fn run_agent(
    args: &Value,
    reg: &UniversalHandleRegistry,
    stream_callback: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    access_control: Option<Arc<dyn crate::permissions::DataPlaneAccessControl>>,
    cancellation: Option<CancellationToken>,
    host_tool_callbacks: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
    lifecycle_callbacks: Option<(IshLifecycleCallback, IshLifecycleResultFreeCallback, usize)>,
    host_model_callbacks: Option<(IshModelCallCallback, IshModelResultFreeCallback, usize)>,
    extras: HostRunExtras,
) -> Result<Value, String> {
    // Declared first, so it is dropped last: a classic host's callback threads the run stopped
    // waiting for (a cancelled run) have returned before this call does.
    let _callbacks_returned = ClassicCallbacksReturned::new(
        [
            host_tool_callbacks.map(|(callback, _, user_data)| (callback as usize, user_data)),
            lifecycle_callbacks.map(|(callback, _, user_data)| (callback as usize, user_data)),
            host_model_callbacks.map(|(callback, _, user_data)| (callback as usize, user_data)),
            extras
                .draft_model
                .map(|(callback, _, user_data)| (callback as usize, user_data)),
        ]
        .into_iter()
        .flatten()
        .filter(|(callback, _)| !completion::is_rust_trampoline(*callback))
        .map(|(_, user_data)| user_data)
        .collect(),
    );
    // The agent definition is checked once, here (aliases, host members, model, tool parameters); the string members become
    // handles the run owns and releases when it ends.
    let mut prepared =
        agent_definition::prepare_agent_request_for(args, host_model_callbacks.is_some())?;
    // What the run waits for before its first model call (an MCP server that connects or lists its tools, the files of
    // a separate sandbox) ends with the run's token too.
    let preparing = cancellation.clone().or_else(call_cancellation);
    let _resources = with_call_cancellation(preparing.clone(), || {
        agent_definition::RunResources::acquire(&mut prepared)
    })?;
    let args = &prepared;
    check_approved_actions(args)?;
    // worker_id and timeout follow the same rule for a run and a stream in every SDK.
    let timeout = match args.get("timeout").filter(|value| !value.is_null()) {
        Some(value) => Some(
            (!value.is_boolean())
                .then(|| value.as_f64())
                .flatten()
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("timeout must be a positive finite number")
                })?,
        ),
        None => None,
    };
    validate_runner_execution_options(args.get("worker_id").unwrap_or(&Value::Null), timeout)?;
    let host_warnings = host_warnings(args)?;
    let request = normalize_agent_request(args)?;
    let planned_run = with_call_cancellation(preparing, || plan_agent_run(&request, reg))?;
    let args = &planned_run.request;
    // The output-folder reader's name reaches the sandbox tools before they are built.
    let named_reader = name_output_reader(args, reg);
    let args = named_reader.as_ref().unwrap_or(args);
    persistence_snapshots::spent_member(args)?;
    // 0 runs no model turn (an empty result), as the 0.1.2 runners did; a cap is taken as given. Absent or null keeps
    // Rust's default: 20 turns, no cap under the `coding` preset, at most 10 under `nano`.
    let max_turns = match args.get("max_turns").filter(|value| !value.is_null()) {
        None => None,
        Some(value) => Some(value.as_u64().map(turn_cap).ok_or_else(|| {
            invalid_argument(format!(
                "max_turns must be a non-negative integer, got {value}"
            ))
        })?),
    };
    let AgentParts {
        model,
        tools,
        config,
    } = agent_parts(
        &planned_run,
        args,
        reg,
        &HostCalls {
            tools: host_tool_callbacks,
            lifecycle: lifecycle_callbacks,
            model: host_model_callbacks,
            extras,
            keep: None,
        },
        access_control.or_else(|| host_ops::kept_policy_engine(args, reg, cancellation.clone())),
        &mut false,
    )?;
    let agent_name = config.agent_name.clone();

    let artifact_barrier = config.artifact_barrier.clone().unwrap_or_default();
    let max_turns = max_turns.unwrap_or(config.max_turns);
    let runner = CoreRunner::with_config(model, tools, max_turns, artifact_barrier, config);
    let trace_id = args
        .get("trace_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // The default trace id is `tr_` and 32 hex digits for every SDK (the 0.1.2 TypeScript format).
    let trace_id = if trace_id.is_empty() {
        format!("tr_{}", Uuid::new_v4().simple())
    } else {
        trace_id
    };
    let parent_context = parse_agent_trace_context(args)?;
    let system_prompt = Some(prepare_agent_system_prompt(args));
    let user_prompt = args
        .get("user_prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let history = args
        .get("history")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| invalid_argument(format!("Invalid history: {e}")))?;
    let session_id = args
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let host_persistence =
        host_persistence::HostPersistence::from_request(args, host_tool_callbacks)?;
    // The generic ABI owns provider configuration, so derive a stable
    // fingerprint while excluding credentials. Hosts with opaque callbacks
    // should supply execution_fingerprint explicitly.
    let checkpoint = runner_checkpoint_options(args)?;
    ensure_outside_tokio_runtime()?;
    // Streaming runs always carry a cancellation token; plain runs keep it optional.
    let cancellation = if stream_callback.is_some() {
        Some(cancellation.unwrap_or_default())
    } else {
        cancellation
    };
    let trace_id = parent_context
        .as_ref()
        .map(|context| context.traceparent.trace_id.clone())
        .unwrap_or(trace_id);
    // Background jobs the run's sandbox started are listed in the result; a run that is not isolated and has no
    // session ends them when it ends.
    let run_jobs = RunJobs::begin();
    let has_session = session_id.is_some();
    let outcome = (|| -> Result<Value, String> {
        let Some(host_persistence) = host_persistence else {
            let result =
                run_on_shared_ffi_runtime(run_jobs.scope(runner.run_with_history_events_typed(
                    trace_id,
                    system_prompt,
                    user_prompt,
                    history,
                    session_id,
                    stream_callback,
                    cancellation,
                    checkpoint,
                    parent_context,
                )))?
                .map_err(|error| typed_runner_error_text(&error))?;
            return serde_json::to_value(result).map_err(|e| e.to_string());
        };
        // A host persistence object owns the session: the runner gets the loaded history and no
        // session id (it has no Rust store to append to).
        let (history, persisted, caller_history) = host_persistence.begin(
            &trace_id,
            &agent_name,
            &user_prompt,
            session_id.as_deref(),
            history,
        )?;
        let history_before_run = history.clone().unwrap_or_default();
        let streaming = stream_callback.is_some();
        let result =
            run_on_shared_ffi_runtime(run_jobs.scope(runner.run_with_history_events_typed(
                trace_id.clone(),
                system_prompt,
                user_prompt.clone(),
                history,
                None,
                stream_callback,
                cancellation,
                checkpoint,
                parent_context,
            )))?
            .map_err(|error| {
                let text = typed_runner_error_text(&error);
                // The whole envelope: the code of a request the host cancelled is carried beside the text.
                if streaming && error_envelope(text.clone())["code"] == "stream_cancelled" {
                    host_persistence.cancelled(&trace_id);
                }
                text
            })?;
        let result = serde_json::to_value(result).map_err(|e| e.to_string())?;
        // A run the user cancelled returns a result with stop reason `cancelled`; its trace ends as cancelled.
        if result["stop_reason"] == "cancelled" {
            host_persistence.cancelled(&trace_id);
            return Ok(result);
        }
        host_persistence.finish(
            &trace_id,
            &result,
            &history_before_run,
            &user_prompt,
            session_id.as_deref(),
            &persisted,
            &caller_history,
        )?;
        Ok(result)
    })();
    let (background_jobs, left) = run_jobs.finish(has_session);
    if outcome.is_err() {
        log_left_by_failed_run(left.as_ref());
    }
    outcome.map(|result| with_run_extras(result, &host_warnings, background_jobs, left))
}

/// A failed run has no result to carry the warning about processes it could not end: it goes to the log.
fn log_left_by_failed_run(left: Option<&ish_data_plane::tool_backend::ToolWarning>) {
    if let Some(left) = left {
        crate::warnings::ish_warn!("{}: {}", left.code, left.message);
    }
}

/// The warnings a host reports with a run request (`host_warnings`: what `agent.host_runner.prepare` returned
/// as `warnings`): an array of strings. Rust returns each as a run warning with code `host`.
fn host_warnings(args: &Value) -> Result<Vec<String>, String> {
    match args.get("host_warnings") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => Ok(items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()),
        Some(_) => Err(invalid_argument(
            "host_warnings must be an array of strings",
        )),
    }
}

/// `result` with the members only this layer knows: `warnings` (the host's warnings, code `host`, before the
/// run's own `warning` events, and after them a `cleanup_incomplete` warning naming the processes of the run's
/// jobs that survived its end) and `background_jobs` (the jobs the run started).
fn with_run_extras(
    mut result: Value,
    host_warnings: &[String],
    background_jobs: Vec<Value>,
    left: Option<ish_data_plane::tool_backend::ToolWarning>,
) -> Value {
    if let Some(object) = result.as_object_mut() {
        let mut warnings: Vec<Value> = host_warnings
            .iter()
            .map(|message| json!({"code": "host", "message": message}))
            .collect();
        if let Some(Value::Array(run)) = object.remove("warnings") {
            warnings.extend(run);
        }
        if let Some(left) = left {
            warnings.push(json!({"code": left.code, "message": left.message}));
        }
        object.insert("warnings".into(), Value::Array(warnings));
        object.insert("background_jobs".into(), Value::Array(background_jobs));
    }
    result
}

#[cfg(test)]
thread_local! {
    /// How many sandboxes the ends of runs on this thread looked at.
    static LOOKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The background jobs of one run: the jobs its sandbox's shell calls started under the run's own id
/// ([`ish_caps::jobs::with_job_run`]), so another run or a session on the same sandbox keeps its jobs.
struct RunJobs {
    run_id: String,
    /// The sandboxes the run's shell calls used, recorded as the calls start.
    open: ish_caps::jobs::OpenRun,
}

impl RunJobs {
    fn begin() -> Self {
        let run_id = format!("run-{}", uuid::Uuid::new_v4().simple());
        Self {
            open: ish_caps::jobs::OpenRun::new(&run_id),
            run_id,
        }
    }

    /// `future` (the run) with this run's id on the shell calls it makes.
    fn scope<F: std::future::Future>(
        &self,
        future: F,
    ) -> impl std::future::Future<Output = F::Output> {
        // Boxed: a run's future is large, and each scope around it holds it by value.
        ish_caps::jobs::with_job_run(Some(self.run_id.clone()), Box::pin(future))
    }

    /// The run ended: end its jobs in every sandbox it used (a tool, a subagent's too, names its own sandbox),
    /// unless that sandbox is isolated or a session keeps them, then list them, with the warning naming the
    /// processes that survived the end.
    fn finish(
        &self,
        has_session: bool,
    ) -> (
        Vec<Value>,
        Option<ish_data_plane::tool_backend::ToolWarning>,
    ) {
        let (controllers, separate) = self.open.used();
        #[cfg(test)]
        LOOKED.with(|looked| looked.set(looked.get() + controllers.len() + separate.len()));
        let (mut jobs, mut left) = (Vec::new(), Vec::new());
        for of_sandbox in separate {
            let end = run_on_shared_ffi_runtime(of_sandbox.finish_run(&self.run_id, has_session))
                .unwrap_or_default();
            jobs.extend(end.jobs.iter().map(job_json));
            left.extend(end.left);
        }
        for controller in controllers {
            let end = run_on_shared_ffi_runtime(controller.finish_run(&self.run_id, has_session))
                .unwrap_or_default();
            jobs.extend(end.jobs.iter().map(job_json));
            left.extend(end.left);
        }
        // also what its other tools stored
        let _ = run_on_shared_ffi_runtime(ish_caps::output_mask::run_masked(&self.run_id));
        (jobs, ish_caps::jobs::survivors_warning(&left))
    }
}

/// A background job as the `Job` schema types it (the process list stays internal; the signal by name).
fn job_json(job: &ish_caps::jobs::JobInfo) -> Value {
    job.public_json()
}

/// `persistence.plan_run_spans`: the spans a host persistence store records for a run's new
/// messages. Model usages beyond the assistant messages (turns removed by history compaction)
/// come first as `compacted_<i>` model spans; then one model span per assistant message (with its
/// usage) and one tool span per tool message, indexed by message position.
pub(crate) fn plan_run_spans(history: &[Value], usages: &[Value]) -> Vec<Value> {
    let assistant_count = history
        .iter()
        .filter(|item| item.get("role").and_then(Value::as_str) == Some("assistant"))
        .count();
    let missing = usages.len().saturating_sub(assistant_count);
    let mut spans = Vec::new();
    for (index, usage) in usages.iter().take(missing).enumerate() {
        spans.push(json!({"entity_type":"model","entity_name":"model_generate","output":{"usage":usage,"history_compacted":true},"index":format!("compacted_{index}")}));
    }
    let mut model_index = missing;
    for (index, message) in history.iter().enumerate() {
        match message.get("role").and_then(Value::as_str).unwrap_or("") {
            "assistant" => {
                let usage = usages
                    .get(model_index)
                    .cloned()
                    .unwrap_or_else(|| json!({"prompt_tokens":0,"completion_tokens":0}));
                model_index += 1;
                spans.push(json!({"entity_type":"model","entity_name":"model_generate","output":{"content":message.get("content").cloned().unwrap_or(Value::Null),"tool_calls":message.get("tool_calls").cloned().unwrap_or_else(|| json!([])),"usage":usage},"index":index}));
            }
            "tool" => spans.push(json!({"entity_type":"tool","entity_name":message.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("tool"),"output":{"result":message.get("content").cloned().unwrap_or(Value::Null)},"index":index})),
            _ => {}
        }
    }
    spans
}

fn validate_cost_configuration(args: &Value) -> Result<(), String> {
    fn validate_rate_fields(value: &Value, prefix: &str) -> Result<(), String> {
        for key in [
            "prompt_cost_per_million_tokens",
            "completion_cost_per_million_tokens",
            "cached_prompt_cost_per_million_tokens",
            "cache_write_cost_per_million_tokens",
        ] {
            if let Some(raw) = value.get(key).filter(|raw| !raw.is_null()) {
                let valid = raw
                    .as_f64()
                    .is_some_and(|rate| rate.is_finite() && rate >= 0.0);
                if !valid {
                    return Err(format!(
                        "CostConfigurationError: {prefix}.{key} must be a finite non-negative number"
                    ));
                }
            }
        }
        if let Some(raw) = value
            .get("cost_rate_provenance")
            .filter(|raw| !raw.is_null())
        {
            let provenance: crate::types::CostRateProvenance = serde_json::from_value(raw.clone())
                .map_err(|error| {
                    format!(
                        "CostConfigurationError: {prefix}.cost_rate_provenance is invalid: {error}"
                    )
                })?;
            provenance.validate(0.0).map_err(|error| {
                format!("CostConfigurationError: {prefix}.cost_rate_provenance {error}")
            })?;
        }
        Ok(())
    }

    validate_rate_fields(args, "agent")?;
    if let Some(max_cost) = args.get("max_cost_usd").filter(|raw| !raw.is_null()) {
        if !max_cost
            .as_f64()
            .is_some_and(|limit| limit.is_finite() && limit >= 0.0)
        {
            return Err(
                "CostConfigurationError: max_cost_usd must be a finite non-negative number".into(),
            );
        }
    }
    let model = args.get("model").unwrap_or(&Value::Null);
    validate_rate_fields(model, "model")?;
    if let Some(providers) = model.get("providers").and_then(Value::as_array) {
        for (index, provider) in providers.iter().enumerate() {
            validate_rate_fields(provider, &format!("model.providers[{index}]"))?;
        }
    }
    Ok(())
}

thread_local! {
    /// Set by a C ABI entry for the one operation it runs on this thread; taken by the first `ish_invoke_json` below it.
    static FROM_HOST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `ish_invoke_json` for an operation a host called through the C ABI (`ish_ffi_call` and the calls it spawns). The trace
/// writes it under its own name; every operation the core calls itself, while running this one or on its own threads, is
/// written as `~core:<operation>` (and its `~nochange` row as `~core:~nochange:<operation>`), so conformance counts only
/// what an SDK really called. The hooks of `abi_hooks` act on host calls only.
pub(crate) fn ish_invoke_json_from_host(op: &str, payload_json: &str) -> String {
    /// Clears the mark when the call ends, a panic included, so it never reaches a later call of this thread.
    struct Cleared;
    impl Drop for Cleared {
        fn drop(&mut self) {
            FROM_HOST.with(|flag| flag.set(false));
        }
    }
    FROM_HOST.with(|flag| flag.set(true));
    let _cleared = Cleared;
    ish_invoke_json(op, payload_json)
}

/// Appends `operation<TAB>compact request JSON` to the file named by `ISH_ABI_TRACE_FILE`, when set.
/// Conformance uses it to prove every ABI operation is exercised by a case.
#[doc(hidden)]
pub fn trace_abi_operation(op: &str, payload_json: &str) {
    trace_abi_request(op, || payload_json);
}

/// [`trace_abi_operation`] for a text that is written only for the trace: `payload_json` is asked for it only when the
/// trace is on.
fn trace_abi_request<T: AsRef<str>>(op: &str, payload_json: impl FnOnce() -> T + Send) {
    static TRACE_FILE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let path = TRACE_FILE
        .get_or_init(|| std::env::var_os("ISH_ABI_TRACE_FILE").map(std::path::PathBuf::from));
    trace_request_to(path.as_deref(), op, payload_json);
}

/// Appends the line of one call to the trace at `path`, when there is one.
fn trace_request_to<T: AsRef<str>>(
    path: Option<&std::path::Path>,
    op: &str,
    payload_json: impl FnOnce() -> T + Send,
) {
    if let Some(path) = path {
        // On a thread of its own: the line is no part of the call, so a run that is traced allocates on the caller's
        // thread what one that is not does, and a test that counts what a call copies holds under the trace.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let payload = payload_json();
                append_trace_line(path, op, &trace_mask::request(op, payload.as_ref()));
            });
        });
    }
}

/// Appends the name of a union call to the file named by `ISH_ABI_UNION_TRACE_FILE`, when set: the SDK tests count with it the
/// native calls one request takes.
pub(crate) fn trace_union_call(name: &str) {
    static TRACE_FILE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    if let Some(path) = TRACE_FILE
        .get_or_init(|| std::env::var_os("ISH_ABI_UNION_TRACE_FILE").map(std::path::PathBuf::from))
    {
        append_trace_line(path, name, "null");
    }
}

/// `registered_handlers` names callbacks, in no order: a trace lists it in one order (sorted, once each) whatever order
/// the host listed the names in.
fn order_name_sets(value: &mut Value) {
    match value {
        Value::Object(members) => {
            for (key, member) in members.iter_mut() {
                match (key.as_str(), member) {
                    ("registered_handlers", Value::Array(names)) => {
                        names.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                        names.dedup();
                    }
                    (_, other) => order_name_sets(other),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(order_name_sets),
        _ => {}
    }
}

/// Appends one `operation<TAB>compact JSON` line as a single write under a process-wide lock.
/// Operations run on many threads at once (streams, async steps); a line written in pieces
/// interleaves with another thread's line and leaves rows whose operation name is empty or garbled.
fn append_trace_line(path: &std::path::Path, op: &str, json: &str) {
    use std::io::Write;
    static TRACE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let compact = serde_json::from_str::<Value>(json)
        .map(|mut value| {
            order_name_sets(&mut value);
            trace_mask::model_body_members(op, &mut value);
            value.to_string()
        })
        .unwrap_or_else(|_| json.replace(['\n', '\r'], " "));
    let line = format!("{op}\t{compact}\n");
    let _guard = TRACE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Appends `operation<TAB>compact response envelope` to the file named by
/// `ISH_ABI_RESPONSE_TRACE_FILE`, when set. The response-schema audit
/// (`sdks/conformance/check_response_schemas.py`) validates what Rust really returned against the
/// closed response schemas.
#[doc(hidden)]
pub fn trace_abi_response(op: &str, response_json: &str) {
    if let Some(path) = response_trace_file() {
        trace_response_to(path, op, response_json);
    }
}

fn trace_response_to(path: &std::path::Path, op: &str, response_json: &str) {
    append_trace_line(path, op, &trace_mask::response(op, response_json));
}

fn response_trace_file() -> Option<&'static std::path::PathBuf> {
    static TRACE_FILE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    TRACE_FILE
        .get_or_init(|| {
            std::env::var_os("ISH_ABI_RESPONSE_TRACE_FILE").map(std::path::PathBuf::from)
        })
        .as_ref()
}

/// [`trace_abi_response`] for the data of a call that answers outside `ish_invoke_json` (one with host handlers, a run).
/// Only success data is traced here: the failure answers of those calls are not, so the response audit does not see them.
fn trace_abi_data(op: &str, data: &Value) {
    if std::env::var_os("ISH_ABI_RESPONSE_TRACE_FILE").is_some() {
        trace_abi_response(op, &success_envelope(data.clone()).to_string());
    }
}

/// JSON-in / JSON-out entry point for language bindings.
/// Operations are added here when they can be expressed across language boundaries;
/// host callbacks and language-specific transports belong in the binding layer.
pub fn ish_invoke_json(op: &str, payload_json: &str) -> String {
    invoke_json(op, payload_json, true)
}

/// `ish_invoke_json` for an operation served to the model as an agent tool: the answer is the operation's own data, so an unset member
/// stays `null` exactly as the handler wrote it (the model reads that text; it is not a response a host decodes).
fn ish_invoke_json_as_tool(op: &str, payload_json: &str) -> String {
    invoke_json(op, payload_json, false)
}

/// What [`relate_handles`] needs of a call, as the call itself read and wrote it: the handles the request names and the
/// answer. A call that ended before reading its request leaves both unset.
#[derive(Default)]
struct Related {
    named: Vec<String>,
    answer: Option<Value>,
}

/// Whether the request `payload_json` can name a handle at all, told without reading it.
fn may_name_handles(payload_json: &str) -> bool {
    payload_json.contains("handle") || payload_json.contains("\"stream\"")
}

/// Keep `uses` current: what the handles of a successful operation use.
fn relate_handles(op: &str, payload_json: &str, response: &str, related: Related) {
    if matches!(op, "handle.close" | "handle.release") {
        return; // The close itself forgets the handle (`uses::forget`).
    }
    if !may_name_handles(payload_json) {
        return;
    }
    if let Some(answer) = related.answer {
        return uses::record_answer(&related.named, &answer);
    }
    let Ok(payload) = serde_json::from_str::<Value>(payload_json) else {
        return;
    };
    uses::record(&handles::handles_named(&payload), response);
}

/// A turn cap as the run counts it. One no `usize` holds is one no run reaches, which is no cap.
pub(crate) fn turn_cap(turns: u64) -> usize {
    usize::try_from(turns).unwrap_or(usize::MAX)
}

/// The refusal of a request text of `len` bytes that is longer than its operation takes.
fn over_request_limit(op: &str, len: usize) -> Option<String> {
    const MAX_ARTIFACT: usize = crate::eval_diff::MAX_EVAL_ARTIFACT_JSON_BYTES;
    let limit = match op {
        "sandbox.wasm.execute" => 34 * 1024 * 1024,
        "eval.diff" => MAX_ARTIFACT * 4 + 4 * 1024,
        "eval.quality_gate" | "eval.aggregate_by_tag" => MAX_ARTIFACT + 128 * 1024,
        _ => return None,
    };
    (len > limit).then(|| format!("{op} request exceeds {limit} bytes"))
}

fn invoke_json(op: &str, payload_json: &str, omit_unset: bool) -> String {
    let from_host = FROM_HOST.with(|flag| flag.replace(false));
    // a call the core makes itself is traced apart from the calls a host made (see `ish_invoke_json_from_host`)
    let origin = if from_host { "" } else { "~core:" };
    let mut related = Related::default();
    let response = ish_invoke_json_unmutated(op, payload_json, omit_unset, origin, &mut related);
    relate_handles(op, payload_json, &response, related);
    trace_abi_response(op, &response);
    // the hooks test what an SDK does with Rust's answer, so they act on host calls only
    if from_host {
        return abi_hooks::poison_answer(op, response);
    }
    response
}

fn ish_invoke_json_unmutated(
    op: &str,
    payload_json: &str,
    omit_unset: bool,
    origin: &str,
    related: &mut Related,
) -> String {
    // The byte limit is checked on the text as given, before anything reads it, so that it bounds memory.
    let over_limit = over_request_limit(op, payload_json.len());
    // A host's request is walked by the operation's type; a call of the core is what Rust wrote.
    let walked = (origin.is_empty() && over_limit.is_none())
        .then(|| request_walk::request(op, payload_json));
    match &walked {
        Some(Ok(args)) => trace_abi_request(op, || args.to_string()),
        _ => trace_abi_operation(&format!("{origin}{op}"), payload_json),
    }
    if let Some(fault) = origin.is_empty().then(|| abi_hooks::fault(op)).flatten() {
        let _given = agent_host::Given::unread(global_registry(), op, payload_json);
        return error_envelope(fault).to_string();
    }
    if let Some(refusal) = over_limit {
        // The request was not read, so it names no handle and `relate_handles` has nothing to read it for.
        related.answer = Some(Value::Null);
        return error_envelope(refusal).to_string();
    }
    let mut args: Value = match walked.unwrap_or_else(|| parse_request_json(payload_json)) {
        Ok(value) => value,
        Err(error) => {
            if op == "agent.run" {
                stream::refuse_run_in(payload_json, &error);
            }
            let _given = agent_host::Given::unread(global_registry(), op, payload_json);
            return error_envelope(error).to_string();
        }
    };
    // A model's arguments to an operation it has as a tool (the answers that keep unset members) are walked by no one.
    if let Some(refusal) = (!omit_unset)
        .then(|| request_walk::wrong_type(op, &mut args))
        .flatten()
    {
        return error_envelope(refusal).to_string();
    }
    // (dropped after the pins below)
    let _given = agent_host::Given::of(global_registry(), op, &args);
    if let Some(refusal) = envelope::cancelled_before_start(op) {
        return error_envelope(refusal).to_string();
    }
    // Every handle the request names stays open while the operation runs, even when the SDK object
    // that owned it is collected meanwhile (`handle.release`, see `handles::Pins`).
    let _pins = handles::Pins::of_operation(op, &args);
    // Read before `extra_members::fold` moves members about.
    let named = match may_name_handles(payload_json) {
        true => handles::handles_named(&args),
        false => Vec::new(),
    };
    if op == "abi.validate" {
        let schema = abi_operation_schemas()
            .get("operations")
            .and_then(|operations| operations.get("abi.validate"))
            .and_then(|entry| entry.get("request_schema"));
        if let Some(schema) = schema {
            let errors = crate::abi::validate_catalog_json(&args, schema);
            if !errors.is_empty() {
                return error_envelope(format!(
                    "Invalid abi.validate request: {}",
                    errors.join("; ")
                ))
                .to_string();
            }
        }
    }
    let members =
        extra_members::fold(op, &mut args).and_then(|()| required_members::require(op, &args));
    if let Err(error) = members {
        // A run refused for its request still ends the stream it names.
        if op == "agent.run" {
            stream::refuse_run_in(payload_json, &error);
        }
        return error_envelope(error).to_string();
    }
    let reg = global_registry();

    let res: Result<Value, String> = match agent_request::dispatch(op, &args, reg)
        .or_else(|| agent_runner_rules::dispatch(op, &args))
        .or_else(|| agui::dispatch(op, &args, reg))
        .or_else(|| eval::dispatch(op, &args, reg))
        .or_else(|| mcp::dispatch(op, &args, reg))
        .or_else(|| host_ops::dispatch(op, &args, reg, &host_ops::NoHost))
        .or_else(|| workflow::dispatch(op, &args, reg))
        .or_else(|| runner_registers::dispatch(op, &args, reg))
        .or_else(|| workflow_graph::dispatch(op, &args, reg))
        .or_else(|| events::dispatch(op, &args, reg))
        .or_else(|| context_memory::dispatch(op, &args, reg))
        .or_else(|| persistence_snapshots::dispatch(op, &args, reg))
        .or_else(|| persistence::dispatch(op, &args, reg))
        .or_else(|| async_jobs::dispatch(op, &args, reg))
        .or_else(|| async_fleet::dispatch(op, &args, reg))
        .or_else(|| sandbox_fs::dispatch(op, &args, reg))
        .or_else(|| permissions::dispatch(op, &args, reg))
        .or_else(|| portable_helpers::dispatch(op, &args, reg))
        .or_else(|| storage_rules::dispatch(op, &args))
        .or_else(|| host_argument_checks::dispatch(op, &args))
        .or_else(|| host_runner::dispatch(op, &args, reg))
        .or_else(|| control_plane::dispatch(op, &args))
        .or_else(|| stream::dispatch(op, &args))
        .or_else(|| sessions::dispatch(op, &args))
        .or_else(|| trajectory::dispatch(op, &args))
        .or_else(|| configuration::dispatch(op, &args, reg))
        .or_else(|| http_listener::dispatch(op, &args))
    {
        Some(result) => result,
        None => (|| match op {
            "schema.provider.normalize" => {
                let schema = args.get("schema").cloned().ok_or_else(|| {
                    crate::ffi::invalid_argument("schema.provider.normalize requires schema")
                })?;
                // `minify: true` first applies schema.minify (the model-facing form of a tool schema).
                let schema = if args.get("minify").and_then(Value::as_bool) == Some(true) {
                    crate::schema::minify_json_schema(&schema)
                } else {
                    schema
                };
                Ok(json!({"schema": strip_provider_annotations(schema)}))
            }
            "tool.openai_tool" => {
                // A tool definition as an OpenAI function tool: the parameters are the provider form
                // of the schema (schema.provider.normalize, minified unless minify is false).
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| {
                        invalid_argument("tool.openai_tool requires a non-empty name")
                    })?;
                let mut function = json!({"name": name});
                match args.get("description") {
                    None | Some(Value::Null) => {}
                    // An empty description is left out, like an absent one.
                    Some(Value::String(description)) if description.is_empty() => {}
                    Some(Value::String(description)) => {
                        function["description"] = json!(description);
                    }
                    Some(other) => {
                        return Err(invalid_type(format!(
                            "description must be a string, got {}",
                            c_api::json_type_name(other)
                        )))
                    }
                }
                match args.get("parameters_schema") {
                    None | Some(Value::Null) => {}
                    Some(schema @ Value::Object(_)) => {
                        let schema = if args.get("minify").and_then(Value::as_bool) != Some(false) {
                            crate::schema::minify_json_schema(schema)
                        } else {
                            schema.clone()
                        };
                        function["parameters"] = strip_provider_annotations(schema);
                    }
                    Some(other) => {
                        return Err(invalid_type(format!(
                            "parameters_schema must be an object, got {}",
                            c_api::json_type_name(other)
                        )))
                    }
                }
                Ok(json!({"tool": {"type": "function", "function": function}}))
            }
            "persistence.plan_run_spans" => {
                let field = |name: &str| {
                    args.get(name)
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                };
                Ok(json!({"spans": plan_run_spans(&field("history"), &field("model_usages"))}))
            }
            "server.configure_webhooks" => webhook::configure(&args),
            "server.notify_webhook" => webhook::notify(&args),
            "tool.accepts_secret_path" => {
                let paths: Vec<String> = serde_json::from_value(
                    args.get("secret_input_paths")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                )
                .map_err(|error| {
                    crate::ffi::invalid_argument(format!("Invalid secret input paths: {error}"))
                })?;
                let schema = args.get("schema");
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"accepted": crate::runner::accepts_secret_at_path(&paths, schema, path)}))
            }
            "tool.from_descriptors" => {
                // Tool descriptors (the `tools` of an agent_tools response) as the tools a host builds: each must be
                // an object with a non-empty name; every member is kept, so the host reads the descriptor as given.
                let descriptors = args
                    .get("descriptors")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        invalid_argument("tool.from_descriptors requires a descriptors array")
                    })?;
                let mut tools = Vec::with_capacity(descriptors.len());
                for (index, descriptor) in descriptors.iter().enumerate() {
                    let object = descriptor.as_object().ok_or_else(|| {
                        invalid_type(format!(
                            "descriptors[{index}] must be an object, got {}",
                            c_api::json_type_name(descriptor)
                        ))
                    })?;
                    if object
                        .get("name")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                    {
                        return Err(invalid_argument(format!(
                            "descriptors[{index}] requires a non-empty name"
                        )));
                    }
                    let mut descriptor = descriptor.clone();
                    agent_definition::expand_tool_parameters(
                        &mut descriptor,
                        &format!("descriptors[{index}]"),
                    )?;
                    tools.push(complete_tool_descriptor(descriptor));
                }
                Ok(json!({ "tools": tools }))
            }
            "host.handlers.add" => host_ops::host_handlers_add(&args),
            "model.cacheable_text" => {
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"block": crate::models::mark_prompt_cacheable(content)}))
            }
            "id.generate" => {
                let prefix = args.get("prefix").and_then(Value::as_str).unwrap_or("");
                let length = overrides::nonnegative_u64(&args, "hex_chars")?.unwrap_or(32) as usize;
                Ok(json!({"id": crate::protocols::new_id(prefix, length)}))
            }
            "remote_agent.run" => {
                let base = args
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| crate::ffi::invalid_type("RemoteAgent url must be a string"))?
                    .trim_end_matches('/')
                    .to_owned();
                let prompt = args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .ok_or_else(|| crate::ffi::invalid_type("RemoteAgent prompt must be a string"))?
                    .to_owned();
                let api_key = c_api::typed_option(&args, "api_key", "a string", Value::as_str)?
                    .filter(|key| !key.is_empty())
                    .map(str::to_owned);
                let timeout = c_api::typed_option(&args, "timeout", "a number", Value::as_f64)?
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .unwrap_or(60.0);
                let request = run_on_shared_ffi_runtime_no_enter(async move {
                    // The request carries the bearer key, so a redirect is never followed: it is
                    // a final error naming its status and target (see `redirect_refusal`).
                    let client = ish_models::transport::client_builder()?
                        .timeout(std::time::Duration::from_secs_f64(
                            timeout.clamp(0.001, 86400.0),
                        ))
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                        .map_err(|error| ish_data_plane::http_wire::error_chain_text(&error))?;
                    let mut request = client
                        .post(format!("{base}/run"))
                        .json(&json!({"prompt":prompt}));
                    if let Some(key) = api_key {
                        request = request.bearer_auth(key);
                    }
                    let response = request.send().await.map_err(|error| {
                        ish_data_plane::http_wire::redact_error_text_to_origin(
                            &ish_data_plane::http_wire::error_chain_text(&error),
                            error.url().map(reqwest::Url::as_str),
                        )
                    })?;
                    if let Some(refused) = redirect_refusal(&response) {
                        return Err(format!("RemoteAgent error: {refused}"));
                    }
                    let status = response.status();
                    let body = remote_agent_body(response, status.is_success()).await?;
                    if !status.is_success() {
                        return Err(format!(
                            "RemoteAgent error ({}): {}",
                            status.as_u16(),
                            String::from_utf8_lossy(&body)
                        ));
                    }
                    serde_json::from_slice::<Value>(&body)
                        .map_err(|error| format!("RemoteAgent returned invalid JSON: {error}"))
                })??;
                if !request.is_object() {
                    return Err(crate::ffi::invalid_type(
                        "RemoteAgent response must be a JSON object",
                    ));
                }
                Ok(json!({"result": request}))
            }
            "abi.schema" => {
                let catalog = abi_operation_schemas();
                if let Some(operation) = args.get("operation").and_then(Value::as_str) {
                    let schema = catalog
                        .get("operations")
                        .and_then(|operations| operations.get(operation))
                        .ok_or_else(|| {
                            format!("No published request/response schema for '{operation}'")
                        })?;
                    Ok(json!({
                        "abi_version": catalog.get("abi_version").cloned().unwrap_or(Value::Null),
                        "operation": operation,
                        "schema": schema,
                    }))
                } else {
                    Ok(catalog.clone())
                }
            }
            "abi.validate" => {
                let operation = args
                    .get("operation")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument("abi.validate requires a string 'operation'")
                    })?;
                // An absent payload is a null payload (a typed host cannot tell the two apart).
                let payload = args.get("payload").unwrap_or(&Value::Null);
                let schema = abi_operation_schemas()
                    .get("operations")
                    .and_then(|operations| operations.get(operation))
                    .and_then(|entry| entry.get("request_schema"));
                match schema {
                    Some(schema) => {
                        let errors = crate::abi::validate_catalog_json(payload, schema);
                        Ok(json!({
                            "operation": operation,
                            "schema_available": true,
                            "valid": errors.is_empty(),
                            "errors": errors,
                        }))
                    }
                    None => Ok(json!({
                        "operation": operation,
                        "schema_available": false,
                        "valid": false,
                        "errors": [format!("No request schema published for '{operation}'")],
                    })),
                }
            }
            "agent.run" => match stream::stream_handle(&args)? {
                // A plain run stops when the call's token is cancelled (`agent.run` is cancellable).
                None => run_agent(
                    &args,
                    reg,
                    None,
                    None,
                    call_cancellation(),
                    None,
                    None,
                    None,
                    HostRunExtras::default(),
                ),
                Some(handle) => run_streamed_operation(handle, |emit, token| {
                    run_agent(
                        &args,
                        reg,
                        Some(emit),
                        None,
                        Some(token),
                        None,
                        None,
                        None,
                        HostRunExtras::default(),
                    )
                }),
            },
            "runner.checkpoint.get" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let run_id = args.get("run_id").and_then(Value::as_str).unwrap_or("");
                if run_id.is_empty() {
                    return Err(crate::ffi::invalid_argument(
                        "runner.checkpoint.get requires run_id",
                    ));
                }
                let logger = reg
                    .persistence
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
                crate::persistence::validate_eval_run_id(run_id).map_err(invalid_argument)?;
                Ok(json!({"checkpoint": logger.get_runner_checkpoint(run_id)?}))
            }
            "runner.checkpoint.reconcile" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let run_id = args.get("run_id").and_then(Value::as_str).unwrap_or("");
                let revision = args
                    .get("expected_revision")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| crate::ffi::invalid_argument("expected_revision is required"))?;
                let sequence = args
                    .get("sequence")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| crate::ffi::invalid_argument("sequence is required"))?;
                let state = args
                    .get("state")
                    .ok_or_else(|| crate::ffi::invalid_argument("state object is required"))?;
                let logger = reg
                    .persistence
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?;
                crate::persistence::validate_eval_run_id(run_id).map_err(invalid_argument)?;
                if logger.get_runner_checkpoint(run_id)?.is_none() {
                    return Err(invalid_argument(format!(
                        "runner checkpoint '{run_id}' does not exist"
                    )));
                }
                let record = logger.reconcile_runner_checkpoint(
                    run_id,
                    revision,
                    sequence,
                    &state.to_string(),
                    chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
                )?;
                Ok(json!({"checkpoint": record}))
            }
            "agent.resume.plan" => {
                let snapshot = args.get("snapshot").ok_or_else(|| {
                    crate::ffi::invalid_argument("agent.resume.plan requires a snapshot object")
                })?;
                let snapshot_json = serde_json::to_string(snapshot).map_err(|e| e.to_string())?;
                // A snapshot that was resumed or finished is state, not a mistake of the call.
                let used_up = serde_json::from_str::<Value>(&snapshot_json).is_ok_and(|snapshot| {
                    snapshot["status"]
                        .as_str()
                        .is_some_and(|status| !crate::approvals::is_resumable_status(status))
                });
                crate::approvals::plan_agent_resume_json(
                    &snapshot_json,
                    approved(&args)?,
                    args.get("feedback").and_then(Value::as_str),
                )
                .map_err(|error| {
                    if used_up {
                        error
                    } else {
                        invalid_argument(error)
                    }
                })
            }
            // 1. Sandbox
            "data.object.create" => {
                // Unset keeps Rust's default retention bound (64 MiB); 0 means unbounded.
                let table = match overrides::nonnegative_u64(&args, "capacity_bytes")? {
                    None => ObjectTable::new(),
                    Some(bytes) => {
                        ObjectTable::with_capacity(usize::try_from(bytes).map_err(|_| {
                            invalid_argument("capacity_bytes must be a non-negative integer")
                        })?)
                    }
                };
                let capacity_bytes = table.capacity();
                let id = next_handle("obj");
                reg.object_tables.insert(id.clone(), table);
                Ok(json!({"handle": id, "capacity_bytes": capacity_bytes}))
            }
            "data.object.store" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid object table handle"))?;
                // `data` (base64 bytes) wins over `text`; one of them is required.
                let bytes = match bytes_member(&args, "data")? {
                    Some(bytes) => bytes,
                    None => args
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .as_bytes()
                        .to_vec(),
                };
                let reference = table
                    .store(&bytes)
                    .map_err(|error| invalid_argument(error.to_string()))?;
                Ok(json!({"reference": reference}))
            }
            "data.object.get" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid object table handle"))?;
                let bytes = table.get(reference);
                let text = bytes
                    .as_ref()
                    .and_then(|payload| String::from_utf8(payload.clone()).ok());
                Ok(json!({"data": bytes.as_deref().map(bytes_json), "text": text}))
            }
            "data.object.get_str" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid object table handle"))?;
                Ok(json!({"text": table.get_str(reference)}))
            }
            "data.object.contains" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid object table handle"))?;
                Ok(json!({"contains": table.contains(reference)}))
            }
            "data.object.len" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid object table handle"))?;
                Ok(json!({"count": table.len()}))
            }
            "data.object.clear" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid object table handle"))?;
                table.clear();
                Ok(json!({"cleared": true}))
            }
            "data.object.delete" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .object_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid object table handle"))?;
                Ok(json!({"deleted": table.delete(reference)}))
            }
            "data.blob.create" => {
                let directory = args
                    .get("directory")
                    .and_then(Value::as_str)
                    .map(std::path::PathBuf::from);
                let cache_capacity_bytes = match args.get("cache_capacity_bytes") {
                    None | Some(Value::Null) => {
                        crate::data_plane::DEFAULT_BLOB_CACHE_CAPACITY_BYTES
                    }
                    Some(value) => {
                        let capacity = value
                            .as_i64()
                            .map(i128::from)
                            .or_else(|| value.as_u64().map(i128::from))
                            .ok_or_else(|| {
                                crate::ffi::invalid_argument(
                                    "cache_capacity_bytes must be a non-negative integer",
                                )
                            })?;
                        crate::data_plane::normalize_blob_cache_capacity_bytes(capacity)
                            .map_err(invalid_argument)?
                    }
                };
                let id = next_handle("blob");
                let table =
                    BlobTable::with_cache_capacity(directory.as_deref(), cache_capacity_bytes);
                reg.blob_tables.insert(id.clone(), table);
                Ok(json!({"handle": id}))
            }
            "data.blob.store" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?;
                // `data` (base64 bytes) wins over `text`; one of them is required.
                let bytes = match bytes_member(&args, "data")? {
                    Some(bytes) => bytes,
                    None => args
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .as_bytes()
                        .to_vec(),
                };
                let reference = table
                    .store_with_metadata(
                        &bytes,
                        args.get("mime_type")
                            .and_then(Value::as_str)
                            .unwrap_or("application/octet-stream"),
                        args.get("filename").and_then(Value::as_str),
                    )
                    .map_err(|error| error.to_string())?;
                Ok(json!({"reference": reference, "metadata": table.metadata(&reference)}))
            }
            "data.blob.get" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?;
                let bytes = table
                    .get(reference)
                    .ok_or_else(|| coded_error("blob_not_found", "Blob reference not found"))?;
                Ok(json!({"data": bytes_json(&bytes), "text": String::from_utf8(bytes).ok()}))
            }
            "data.blob.delete" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?;
                Ok(json!({"deleted": table.delete(reference)}))
            }
            "data.blob.metadata" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?;
                let metadata = table
                    .metadata(reference)
                    .map(serde_json::to_value)
                    .transpose()
                    .map_err(|error| error.to_string())?
                    .map(|mut metadata| {
                        if let (Some(path), Some(object)) =
                            (table.path_for(reference).ok(), metadata.as_object_mut())
                        {
                            object.insert("path".to_string(), json!(path.to_string_lossy()));
                        }
                        metadata
                    });
                Ok(json!({"metadata": metadata}))
            }
            "data.blob.contains" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?;
                Ok(json!({"contains": table.contains(reference)}))
            }
            "data.blob.path" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let reference = args.get("reference").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?;
                let path = table.path_for(reference)?;
                Ok(json!({"path": path.to_string_lossy()}))
            }
            "data.blob.cache_stats" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?;
                Ok(
                    json!({"cached_bytes": table.cached_bytes(), "cache_capacity_bytes": table.cache_capacity_bytes()}),
                )
            }
            "data.blob.clear" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let table = reg
                    .blob_tables
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid blob table handle"))?;
                // Deletes everything: the cache, the index and the files on disk.
                table.purge_all();
                Ok(json!({"cleared": true}))
            }
            "events.mailbox.create" => {
                let defaults = FlowControlQuota::default();
                // A rejected limit is the caller's argument: `invalid_argument`.
                let limit = |field: &str, default: usize| {
                    crate::storage::mailbox::parse_flow_control_limit(
                        field,
                        args.get(field),
                        default,
                    )
                    .map_err(invalid_argument)
                };
                let quota = FlowControlQuota {
                    max_queue_messages: limit("max_queue_messages", defaults.max_queue_messages)?,
                    max_queue_bytes: limit("max_queue_bytes", defaults.max_queue_bytes)?,
                    max_message_bytes: limit("max_message_bytes", defaults.max_message_bytes)?,
                    max_tenant_backlog_bytes: limit(
                        "max_tenant_backlog_bytes",
                        defaults.max_tenant_backlog_bytes,
                    )?,
                };
                let quota_echo = quota_json(&quota);
                let id = next_handle("mailbox");
                // One mailbox kind: a `path` makes it durable (a SQLite file that survives restarts).
                match args.get("path") {
                    None | Some(Value::Null) => {
                        if args.get("sqlite_synchronous").is_some_and(|v| !v.is_null()) {
                            return Err(invalid_argument(
                                "sqlite_synchronous needs a durable mailbox (set path)",
                            ));
                        }
                        let policy = match overrides::choice(
                            &args,
                            "overflow_policy",
                            &["drop_oldest", "drop_newest", "reject", "block"],
                        )?
                        .unwrap_or_default()
                        {
                            "drop_newest" => EventOverflowPolicy::DropNewest,
                            "reject" => EventOverflowPolicy::Reject,
                            "block" => EventOverflowPolicy::Block,
                            _ => EventOverflowPolicy::DropOldest,
                        };
                        let mailbox = match args.get("tenant_id").and_then(Value::as_str) {
                            Some(tenant_id) => {
                                BoundedMailbox::new_for_tenant(quota, policy, tenant_id)
                            }
                            None => BoundedMailbox::new(quota, policy),
                        };
                        reg.mailboxes.insert(id.clone(), mailbox);
                        Ok(
                            json!({"handle": id, "quota": quota_echo, "sqlite_synchronous": Value::Null, "warnings": []}),
                        )
                    }
                    Some(path) => {
                        let path = path
                            .as_str()
                            .filter(|path| !path.trim().is_empty())
                            .ok_or_else(|| invalid_argument("path must be a non-empty string"))?;
                        if args.get("overflow_policy").is_some_and(|v| !v.is_null()) {
                            return Err(invalid_argument(
                                "overflow_policy applies to an in-memory mailbox; a durable mailbox keeps every message",
                            ));
                        }
                        // Unset keeps Rust's default SQLite synchronous setting (FULL).
                        let synchronous =
                            overrides::sqlite_synchronous(&args, "sqlite_synchronous")?;
                        let mailbox = match args.get("tenant_id").and_then(Value::as_str) {
                            Some(tenant_id) => SqliteMailbox::open_for_tenant_with_synchronous(
                                path,
                                quota,
                                tenant_id,
                                synchronous,
                            ),
                            None => SqliteMailbox::open_with_synchronous(path, quota, synchronous),
                        }
                        .map_err(|e| e.to_string())?;
                        let sqlite_synchronous =
                            mailbox.sqlite_synchronous().map_err(|e| e.to_string())?;
                        let created = json!({
                            "handle": id,
                            "quota": quota_echo,
                            "sqlite_synchronous": sqlite_synchronous,
                            "warnings": mailbox.warnings(),
                        });
                        reg.durable_mailboxes.insert(id, mailbox);
                        Ok(created)
                    }
                }
            }
            "events.mailbox.send" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let topic = args.get("topic").and_then(Value::as_str).unwrap_or("");
                let payload = encode_mailbox_payload(args.get("payload").unwrap_or(&Value::Null));
                let class = overrides::choice(&args, "message_class", &MESSAGE_CLASSES)?;
                let sequence = match mailbox_ref(reg, handle)? {
                    MailboxRef::Bounded(mailbox) => mailbox
                        .send(message_class(class), topic, &payload)
                        .map_err(|e| e.to_string())?,
                    MailboxRef::Durable(mailbox) => {
                        if class.is_some_and(|class| class != "durable_mailbox_messages") {
                            return Err(invalid_argument(
                                "a durable mailbox sends DurableMailboxMessages only; leave message_class unset",
                            ));
                        }
                        mailbox.send(topic, &payload).map_err(|e| e.to_string())?
                    }
                };
                Ok(json!({"sequence": sequence}))
            }
            "events.mailbox.pop" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                match mailbox_ref(reg, handle)? {
                    MailboxRef::Bounded(mailbox) => Ok(json!({"message": mailbox.pop()})),
                    MailboxRef::Durable(mailbox) => {
                        Ok(json!({"message": mailbox.pop().map_err(|e| e.to_string())?}))
                    }
                }
            }
            "events.mailbox.stats" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                match mailbox_ref(reg, handle)? {
                    MailboxRef::Bounded(mailbox) => {
                        // One snapshot of the queue: len, is_empty and current_bytes always agree.
                        let (len, current_bytes) = mailbox.stats();
                        Ok(json!({
                            "len": len,
                            "is_empty": len == 0,
                            "current_bytes": current_bytes,
                            "quota": quota_json(&mailbox.quota),
                            "overflow_policy": serde_json::to_value(mailbox.overflow_policy).unwrap_or(Value::Null),
                        }))
                    }
                    MailboxRef::Durable(mailbox) => {
                        let len = mailbox.len().map_err(|e| e.to_string())?;
                        Ok(json!({
                            "len": len,
                            "is_empty": len == 0,
                            "current_bytes": mailbox.current_bytes().map_err(|e| e.to_string())?,
                            "quota": quota_json(mailbox.quota()),
                            "overflow_policy": Value::Null,
                        }))
                    }
                }
            }
            "events.mailbox.delivery_gaps" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let gaps = match mailbox_ref(reg, handle)? {
                    MailboxRef::Bounded(mailbox) => mailbox.drain_delivery_gaps(),
                    // A durable mailbox keeps every message (nothing is dropped), so it has no gaps.
                    MailboxRef::Durable(_) => Vec::new(),
                };
                Ok(json!({"delivery_gaps": gaps}))
            }
            "events.mailbox.telemetry_tags" => {
                let class =
                    message_class(overrides::choice(&args, "message_class", &MESSAGE_CLASSES)?);
                let status = match args
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                {
                    "success" => "success",
                    "error" => "error",
                    "gap" => "gap",
                    _ => "unknown",
                };
                let tags = BoundedMailbox::static_telemetry_tags(class, status);
                Ok(json!({"tags": {"event_class": tags[0].1, "status": tags[1].1}}))
            }
            "events.durable_mailbox.claim" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = durable_mailbox(reg, handle)?;
                let lease_seconds = match args.get("lease_seconds") {
                    None => ish_data_plane::DEFAULT_LEASE_SECONDS,
                    Some(value) => value.as_f64().ok_or_else(|| {
                        crate::ffi::invalid_type("lease_seconds must be a JSON number")
                    })?,
                };
                let claim = mailbox.claim(lease_seconds)?;
                Ok(json!({"claim": claim}))
            }
            "events.durable_mailbox.ack" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let mailbox = durable_mailbox(reg, handle)?;
                let seq = args.get("seq").and_then(Value::as_u64).ok_or_else(|| {
                    crate::ffi::invalid_argument("seq must be a non-negative integer")
                })?;
                let lease_token = args
                    .get("lease_token")
                    .and_then(Value::as_str)
                    .ok_or_else(|| crate::ffi::invalid_type("lease_token must be a string"))?;
                Ok(
                    json!({"acknowledged": mailbox.ack(seq, lease_token).map_err(|e| e.to_string())?}),
                )
            }
            // 2. Permissions & Security
            "bm25.create" => {
                let k1 = args.get("k1").and_then(|v| v.as_f64()).unwrap_or(1.5);
                let b = args.get("b").and_then(|v| v.as_f64()).unwrap_or(0.75);
                let id = next_handle("bm25");
                reg.bm25.insert(id.clone(), Bm25Index::new(k1, b));
                Ok(json!({"handle": id}))
            }
            "bm25.tokenize" => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"tokens": Bm25Index::tokenize(text)}))
            }
            "bm25.add" => {
                let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
                let idx = reg
                    .bm25
                    .get(h)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid bm25 handle"))?;
                let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let metadata = args.get("metadata").cloned().unwrap_or(Value::Null);
                Ok(json!({"doc_id": idx.add_document_with_metadata(text, metadata)}))
            }
            "bm25.search" => {
                let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
                let idx = reg
                    .bm25
                    .get(h)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid bm25 handle"))?;
                let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let top_k = overrides::nonnegative_u64(&args, "top_k")?.unwrap_or(5) as usize;
                let hits: Vec<Value> = idx
                    .search_with_metadata(q, top_k)
                    .into_iter()
                    .map(|(id, score, metadata)| json!({"doc_id": id, "score": score, "metadata": metadata}))
                    .collect();
                Ok(json!({"results": hits}))
            }
            "bm25.num_docs" => {
                let h = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let idx = reg
                    .bm25
                    .get(h)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid bm25 handle"))?;
                Ok(json!({"num_docs": idx.num_docs()}))
            }
            "plan.create" => {
                let id = next_handle("plan");
                reg.plans.insert(id.clone(), PlanState::new());
                Ok(json!({"handle": id}))
            }
            "plan.update" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let plan = reg
                    .plans
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid plan handle"))?;
                let raw = args
                    .get("steps")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                plan.update_steps_from_values(&raw);
                Ok(json!({"markdown": plan.to_markdown()}))
            }
            "plan.steps" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let plan = reg
                    .plans
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid plan handle"))?;
                let steps: Vec<Value> = plan
                    .steps()
                    .into_iter()
                    .map(|step| {
                        json!({
                            "id": step.id,
                            "title": step.description,
                            "status": step.status,
                            "notes": step.note,
                        })
                    })
                    .collect();
                Ok(json!({"steps": steps}))
            }
            "plan.agent_tools" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                reg.plans
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid plan handle"))?;
                Ok(json!({"tools": [crate::update_plan_tool_descriptor(handle)]}))
            }
            "plan.markdown" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let plan = reg
                    .plans
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid plan handle"))?;
                Ok(json!({
                    "markdown": plan.to_markdown(),
                    "tools": [crate::update_plan_tool_descriptor(handle)]
                }))
            }
            "cycle_detector.create" => {
                let max =
                    overrides::nonnegative_u64(&args, "max_repeated_calls")?.unwrap_or(3) as usize;
                let window =
                    overrides::nonnegative_u64(&args, "window_size")?.unwrap_or(10) as usize;
                let id = next_handle("cycle");
                reg.cycle_detectors
                    .insert(id.clone(), CycleDetector::new(max, window));
                Ok(json!({"handle": id}))
            }
            // The one record operation: Rust hashes the payload (callers never pass a hash).
            "cycle_detector.record" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let detector = reg
                    .cycle_detectors
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid cycle detector handle"))?;
                let name = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
                let payload_json = args
                    .get("payload")
                    .map_or_else(|| "null".to_string(), Value::to_string);
                let (cycle, repeated_calls, record) =
                    detector.record_and_check_payload(name, &payload_json);
                Ok(json!({"cycle": cycle, "repeated_calls": repeated_calls, "record": record}))
            }
            "cycle_detector.before_tool" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let detector = reg
                    .cycle_detectors
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid cycle detector handle"))?;
                let name = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
                let payload = args
                    .get("payload")
                    .cloned()
                    .unwrap_or(Value::Null)
                    .to_string();
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("raise");
                let (cycle, repeated_calls, record) =
                    detector.record_and_check_payload(name, &payload);
                let message =
                    crate::interceptors::cycle_detection_message(name, repeated_calls, action);
                Ok(
                    json!({"cycle":cycle,"repeated_calls":repeated_calls,"record":record,"message":message}),
                )
            }
            "cycle_detector.history" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let detector = reg
                    .cycle_detectors
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid cycle detector handle"))?;
                Ok(json!({"cycles": detector.detected_cycles()}))
            }
            "metrics.create" => {
                Ok(json!({"handle": reg.register_metrics(MetricsAccumulator::default())}))
            }
            "metrics.record_call" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let metrics = reg
                    .metrics
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid metrics handle"))?;
                let entity_type = args
                    .get("entity_type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let duration_ms = args.get("duration_ms").and_then(Value::as_f64);
                metrics.record_call(entity_type, duration_ms);
                Ok(json!({"recorded": true}))
            }
            "metrics.record_error" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let metrics = reg
                    .metrics
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid metrics handle"))?;
                metrics.record_error();
                Ok(json!({"recorded": true}))
            }
            "metrics.on_lifecycle" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let metrics = reg
                    .metrics
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid metrics handle"))?;
                let request = args.get("request").ok_or_else(|| {
                    crate::ffi::invalid_argument("metrics.on_lifecycle requires request")
                })?;
                metrics.on_lifecycle(request);
                Ok(json!({"recorded": true}))
            }
            "metrics.snapshot" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let metrics = reg
                    .metrics
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid metrics handle"))?;
                serde_json::to_value(metrics.snapshot()).map_err(|error| error.to_string())
            }
            "metrics.observer" => lifecycle::observer_descriptor("metrics", &args, reg),
            "guardrail.create" => {
                let strings = |key: &str| {
                    args.get(key)
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                };
                let block_list = |key: &str| {
                    let entries = strings(key);
                    match entries.iter().position(|entry| entry.trim().is_empty()) {
                        Some(at) => Err(crate::ffi::invalid_argument(format!(
                            "{key}[{at}] must not be empty"
                        ))),
                        None => Ok(entries),
                    }
                };
                let checker = GuardrailChecker::new(
                    block_list("denied_commands")?,
                    block_list("blocked_keywords")?,
                );
                let id = next_handle("guardrail");
                reg.guardrails.insert(id.clone(), checker);
                Ok(json!({"handle": id}))
            }
            "guardrail.check" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let checker = reg
                    .guardrails
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid guardrail handle"))?;
                let payload = args.get("payload").and_then(Value::as_str).unwrap_or("");
                Ok(
                    json!({"violation": checker.check(payload).map(|(kind, message)| json!({"type": kind, "message": message}))}),
                )
            }
            "sandbox.assess" => {
                let profile: crate::sandbox::SandboxProfile =
                    serde_json::from_value(args.get("profile").cloned().ok_or_else(|| {
                        crate::ffi::invalid_argument("sandbox.assess requires profile")
                    })?)
                    .map_err(|error| {
                        crate::ffi::invalid_argument(format!("Invalid sandbox profile: {error}"))
                    })?;
                let capabilities: crate::sandbox::SandboxCapabilities =
                    serde_json::from_value(args.get("capabilities").cloned().ok_or_else(|| {
                        crate::ffi::invalid_argument("sandbox.assess requires capabilities")
                    })?)
                    .map_err(|error| {
                        crate::ffi::invalid_argument(format!(
                            "Invalid sandbox capabilities: {error}"
                        ))
                    })?;
                serde_json::to_value(crate::sandbox::assess_sandbox_profile(
                    profile,
                    &capabilities,
                )?)
                .map_err(|error| error.to_string())
            }
            "sandbox.wasm.execute" => {
                #[cfg(feature = "wasm")]
                {
                    let request: crate::sandbox_wasm::WasmExecutionAbiRequest =
                        serde_json::from_value(args.clone()).map_err(|error| {
                            crate::ffi::invalid_argument(format!(
                                "Invalid WASI sandbox request: {error}"
                            ))
                        })?;
                    let result =
                        crate::sandbox_wasm::execute_wasm(request.into_execution_request()?)?;
                    use base64::Engine as _;
                    Ok(json!({
                        "exit_code": result.exit_code,
                        "timed_out": result.timed_out,
                        "output_truncated": result.output_truncated,
                        "stdout": base64::engine::general_purpose::STANDARD.encode(result.stdout),
                        "stderr": base64::engine::general_purpose::STANDARD.encode(result.stderr),
                    }))
                }
                #[cfg(not(feature = "wasm"))]
                {
                    Err("WASM sandbox support is disabled; enable the `wasm` feature to use sandbox.wasm.execute".to_string())
                }
            }
            "a2a.create" => {
                let read_limit = |name: &str, default: usize| -> Result<usize, String> {
                    match args.get(name) {
                        None | Some(Value::Null) => Ok(default),
                        Some(value) => value
                            .as_u64()
                            .and_then(|number| usize::try_from(number).ok())
                            .ok_or_else(|| {
                                format!("{name} must be a non-negative integer in range")
                            }),
                    }
                };
                let max_messages = read_limit(
                    "max_messages",
                    crate::protocols::DEFAULT_A2A_MESSAGE_LOG_CAPACITY,
                )?;
                let max_bytes = read_limit(
                    "max_bytes",
                    crate::protocols::DEFAULT_A2A_MESSAGE_LOG_MAX_BYTES,
                )?;
                let id = next_handle("a2a");
                reg.a2a_logs.insert(
                    id.clone(),
                    A2AMessageLog::with_limits(max_messages, max_bytes),
                );
                Ok(json!({"handle": id}))
            }
            "a2a.message.create" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let log = reg
                    .a2a_logs
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid A2A log handle"))?;
                let message = log.create_message(
                    args.get("sender").and_then(Value::as_str).unwrap_or(""),
                    args.get("recipient").and_then(Value::as_str).unwrap_or(""),
                    args.get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("query"),
                    args.get("payload").cloned().unwrap_or(Value::Null),
                    args.get("correlation_id").and_then(Value::as_str),
                );
                Ok(json!({"message": message}))
            }
            "a2a.endpoint.register" => {
                // `has_handler` is the host fact the SDK reports; Rust decides that an endpoint needs one.
                if args.get("has_handler") == Some(&Value::Bool(false)) {
                    return Err(invalid_argument("endpoint handler is required"));
                }
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                let log = reg
                    .a2a_logs
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid A2A log handle"))?;
                log.register_endpoint(name).map_err(invalid_argument)?;
                Ok(json!({"registered": true}))
            }
            "a2a.endpoint.unregister" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                let log = reg
                    .a2a_logs
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid A2A log handle"))?;
                Ok(json!({"removed": log.unregister_endpoint(name)}))
            }
            "a2a.message.route" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let log = reg
                    .a2a_logs
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid A2A log handle"))?;
                let message = ish_data_plane::protocols::build_a2a_message(
                    args.get("message").unwrap_or(&Value::Null),
                )
                .map_err(invalid_argument)?;
                Ok(log.prepare_route(message))
            }
            "a2a.message.append" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let log = reg
                    .a2a_logs
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid A2A log handle"))?;
                let message = ish_data_plane::protocols::build_a2a_message(
                    args.get("message").unwrap_or(&Value::Null),
                )
                .map_err(invalid_argument)?;
                let appended = log.try_append(message);
                Ok(json!({"appended": appended}))
            }
            "a2a.history" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let log = reg
                    .a2a_logs
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid A2A log handle"))?;
                let correlation_id = args.get("correlation_id").and_then(Value::as_str);
                let messages = match args.get("limit") {
                    None | Some(Value::Null) => log.history(correlation_id),
                    Some(value) => {
                        let limit = value
                            .as_u64()
                            .and_then(|number| usize::try_from(number).ok())
                            .ok_or_else(|| {
                                crate::ffi::invalid_argument(
                                    "limit must be a non-negative integer in range",
                                )
                            })?;
                        log.history_limited(correlation_id, limit)
                    }
                };
                Ok(json!({"messages": messages}))
            }
            "a2a.clear" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let log = reg
                    .a2a_logs
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid A2A log handle"))?;
                log.clear();
                Ok(json!({"cleared": true}))
            }
            // 4. Plan, Skills, OTel, Eval
            "env.fingerprint" => {
                let requested_dir = args
                    .get("base_dir")
                    .filter(|value| !value.is_null())
                    .map(|value| {
                        value
                            .as_str()
                            .ok_or_else(|| crate::ffi::invalid_type("base_dir must be a string"))
                    })
                    .transpose()?;
                let dir = requested_dir.unwrap_or(".");
                let max_f = match args.get("max_files") {
                    None | Some(Value::Null) => {
                        if requested_dir.is_some() {
                            5000usize
                        } else {
                            100usize
                        }
                    }
                    Some(value) => {
                        let count = value.as_u64().ok_or_else(|| {
                            crate::ffi::invalid_argument("max_files must be a non-negative integer")
                        })?;
                        if count > 9_007_199_254_740_991 {
                            return Err(crate::ffi::invalid_argument(
                                "max_files exceeds the cross-SDK safe integer range",
                            ));
                        }
                        usize::try_from(count)
                            .map_err(|_| "max_files exceeds this platform's range")?
                    }
                };
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or_default();
                Ok(json!({
                    "file_hashes": capture_environment_fingerprint(dir, max_f),
                    "timestamp": timestamp,
                }))
            }
            "context.format_host_entries" => {
                let prompt = args.get("prompt").and_then(Value::as_str).unwrap_or("");
                let entries = args
                    .get("entries")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "context.format_host_entries requires entries array",
                        )
                    })?;
                let mut lines = Vec::with_capacity(entries.len());
                let mut formatted_entries = Vec::with_capacity(entries.len());
                for entry in entries {
                    let key = entry.get("key").and_then(Value::as_str).ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "context.format_host_entries entries require string key",
                        )
                    })?;
                    let text = entry.get("text").and_then(Value::as_str).ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "context.format_host_entries entries require string text",
                        )
                    })?;
                    let preview = text.chars().take(120).collect::<String>();
                    let preview = if text.chars().count() > 120 {
                        format!("{preview}...")
                    } else {
                        preview
                    };
                    lines.push(format!("- `{key}`: {preview}"));
                    formatted_entries.push(json!({"key": key, "preview": preview}));
                }
                let output = if lines.is_empty() {
                    prompt.to_string()
                } else {
                    let block = format!(
                        "[Host Context Active ({} items)]:\n{}",
                        lines.len(),
                        lines.join("\n")
                    );
                    if prompt.is_empty() {
                        block
                    } else {
                        format!("{prompt}\n\n{block}")
                    }
                };
                Ok(json!({"prompt": output, "entries": formatted_entries}))
            }
            "skills.attach_prompt" => {
                let prompt = args.get("prompt").and_then(Value::as_str).unwrap_or("");
                let block = args
                    .get("catalog_prompt")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let output = if block.is_empty()
                    || prompt.contains("### Available Skills (Progressive Disclosure)")
                {
                    prompt.to_string()
                } else if prompt.trim().is_empty() {
                    block.to_string()
                } else {
                    format!("{prompt}\n\n{block}").trim().to_string()
                };
                Ok(json!({"prompt": output}))
            }
            "model.cascade.normalize" => {
                let providers =
                    args.get("providers")
                        .and_then(Value::as_array)
                        .ok_or_else(|| {
                            crate::ffi::invalid_argument(
                                "model.cascade.normalize requires providers array",
                            )
                        })?;
                // A null entry is a host provider without a Rust model configuration.
                if providers.iter().any(Value::is_null) {
                    return Err(invalid_type(
                        "ModelCascade members must be Rust-backed provider models",
                    ));
                }
                if providers.is_empty() {
                    return Err(crate::ffi::invalid_argument(
                        "ModelCascade requires at least one provider",
                    ));
                }
                refuse_cost_configuration(&json!({"model": {"providers": providers}}))?;
                let mut normalized = Vec::with_capacity(providers.len());
                for (index, provider) in providers.iter().enumerate() {
                    host_argument_checks::model_config_members(
                        "model.cascade.normalize",
                        &format!("request.providers[{index}]"),
                        &mut provider.clone(),
                        true,
                    )?;
                    let mut item = provider.as_object().cloned().ok_or_else(|| {
                        crate::ffi::invalid_type("Model cascade providers must be objects")
                    })?;
                    if item.contains_key("providers") {
                        return Err(crate::ffi::invalid_argument(
                            "Model cascade providers cannot themselves be cascades",
                        ));
                    }
                    let model = item
                        .remove("name")
                        .or_else(|| item.get("model").cloned())
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .filter(|value| !value.trim().is_empty())
                        .ok_or_else(|| {
                            crate::ffi::invalid_argument(
                                "Model cascade providers require a model name",
                            )
                        })?;
                    item.insert("model".into(), Value::String(model));
                    refuse_model_config(provider)?;
                    normalized.push(Value::Object(item));
                }
                Ok(json!({"providers": normalized}))
            }
            "model.provider.normalize" => {
                let provider = args
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("openai_chat");
                let env_value = |names: &[&str]| {
                    names
                        .iter()
                        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
                };
                let supplied = |key: &str| {
                    args.get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                };
                // The API key is never read here: Rust reads the provider's key variables when the
                // model runs (ish_models::config::default_api_key), the same for every SDK.
                let (default_model, default_url, env_model, env_url): (
                    &str,
                    &str,
                    &[&str],
                    &[&str],
                ) = match provider {
                    "openai_chat" | "openai_responses" => (
                        "gpt-4o-mini",
                        "https://api.openai.com/v1",
                        &["OPENAI_MODEL", "AZURE_AI_MODEL"],
                        &["OPENAI_BASE_URL", "AZURE_AI_ENDPOINT"],
                    ),
                    "anthropic" => (
                        "claude-3-5-sonnet",
                        "https://api.anthropic.com/v1",
                        &["ANTHROPIC_MODEL"],
                        &["ANTHROPIC_BASE_URL"],
                    ),
                    "gemini" => (
                        "gemini-2.5-flash",
                        "https://generativelanguage.googleapis.com/v1beta",
                        &["GEMINI_MODEL"],
                        &["GEMINI_BASE_URL"],
                    ),
                    _ => {
                        return Err(crate::ffi::invalid_argument(format!(
                            "Unsupported model provider '{provider}'"
                        )))
                    }
                };
                if args.get("max_tokens").is_some_and(|value| !value.is_null()) {
                    return Err(crate::ffi::invalid_argument(
                        "unknown option 'max_tokens'; the limit of a reply is max_output_tokens",
                    ));
                }
                let mut result = args.as_object().cloned().unwrap_or_default();
                // The refusals of a run's model_config under `extra`, by the code a run uses.
                host_argument_checks::flat_model_config_extra(
                    "model.provider.normalize",
                    &mut result,
                )?;
                if let Some(error) = crate::models::extra::config_error(&args) {
                    return Err(crate::ffi::invalid_argument(error));
                }
                if let Some(error) = args
                    .get("extra_body")
                    .filter(|value| !value.is_null())
                    .and_then(|body| crate::models::extra::body_error(provider, body))
                {
                    return Err(configuration_failure(error));
                }
                let defer_runtime_validation = args
                    .get("defer_runtime_validation")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let model = supplied("model")
                    .or_else(|| env_value(env_model))
                    .unwrap_or_else(|| default_model.to_owned());
                let base_url = supplied("base_url")
                    .or_else(|| env_value(env_url))
                    .unwrap_or_else(|| default_url.to_owned());
                result.insert("model".into(), Value::String(model));
                result.insert(
                    "base_url".into(),
                    Value::String(base_url.trim_end_matches('/').to_owned()),
                );
                result.insert(
                    "api_key".into(),
                    supplied("api_key").map_or(Value::Null, Value::String),
                );
                if let Some(value) = result.get("max_output_tokens").filter(|v| !v.is_null()) {
                    if value.as_i64().is_none() && value.as_u64().is_none() {
                        return Err("ModelConfigurationError: max_output_tokens must be a positive 32-bit integer".into());
                    }
                    if !defer_runtime_validation
                        && !value
                            .as_u64()
                            .is_some_and(|number| number > 0 && number <= u32::MAX as u64)
                    {
                        return Err("ModelConfigurationError: max_output_tokens must be a positive 32-bit integer".into());
                    }
                }
                if let Some(value) = result.get("retry_attempts").filter(|v| !v.is_null()) {
                    if value.as_i64().is_none() && value.as_u64().is_none() {
                        return Err(
                            "ModelConfigurationError: retry_attempts must be an integer".into()
                        );
                    }
                }
                let fields: &[&str] = if defer_runtime_validation {
                    &[
                        "prompt_cost_per_million_tokens",
                        "completion_cost_per_million_tokens",
                    ]
                } else {
                    &[
                        "prompt_cost_per_million_tokens",
                        "completion_cost_per_million_tokens",
                        "cached_prompt_cost_per_million_tokens",
                        "cache_write_cost_per_million_tokens",
                    ]
                };
                for field in fields {
                    if let Some(value) = result.get(*field).filter(|v| !v.is_null()) {
                        let Some(rate) = value.as_f64() else {
                            return Err(crate::ffi::invalid_argument(format!(
                                "{field} must be a finite number"
                            )));
                        };
                        if !rate.is_finite() || rate < 0.0 {
                            return Err(crate::ffi::invalid_argument(format!(
                                "{field} must be non-negative"
                            )));
                        }
                    }
                }
                // Provider options a host validates when it builds a provider.
                if let Some(value) = result.get("temperature").filter(|v| !v.is_null()) {
                    if !value.as_f64().is_some_and(f64::is_finite) {
                        return Err(invalid_argument("temperature must be finite"));
                    }
                }
                // Transport overrides; unset keeps Rust's defaults (30 s connect timeout, 300 s wait for
                // response headers, 1800 s between streamed chunks, 0.5 s backoff doubling up to 60 s,
                // 16 MiB SSE lines).
                let options = Value::Object(result.clone());
                for field in [
                    "connect_timeout",
                    "headers_timeout",
                    "idle_timeout",
                    "retry_backoff_base",
                    "retry_backoff_max",
                ] {
                    overrides::positive_f64(&options, field)?;
                }
                overrides::positive_usize(&options, "sse_max_line_bytes")?;
                for field in [
                    "store",
                    "anthropic_prompt_caching",
                    "stream_options_include_usage",
                    "preserve_thinking",
                    "images",
                ] {
                    if result
                        .get(field)
                        .is_some_and(|value| !value.is_null() && !value.is_boolean())
                    {
                        return Err(invalid_type(format!("{field} must be a boolean")));
                    }
                }
                // A URL no request can be sent to and a key no header can carry, as a run of this
                // configuration refuses them.
                if !defer_runtime_validation {
                    refuse_model_config(&json!({
                        "provider": provider,
                        "base_url": result["base_url"],
                        "api_key": result["api_key"],
                    }))?;
                }
                Ok(Value::Object(result))
            }
            "model.config" => model_config(&args),
            "sqlite.dsn.parse" => {
                let dsn = args
                    .get("dsn")
                    .and_then(Value::as_str)
                    .ok_or_else(|| crate::ffi::invalid_type("dsn must be a string"))?;
                let (scheme, path) = parse_persistence_dsn(dsn)?;
                Ok(json!({"scheme": scheme, "path": path}))
            }
            "statistics.percentiles" => {
                let mut values = args
                    .get("values")
                    .and_then(Value::as_array)
                    .ok_or_else(|| crate::ffi::invalid_type("values must be an array"))?
                    .iter()
                    .map(|v| {
                        v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
                            crate::ffi::invalid_argument("values must contain finite numbers")
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                values.sort_by(f64::total_cmp);
                let n = values.len();
                let percentile = |p: usize| {
                    if n == 0 {
                        0.0
                    } else {
                        values[((n - 1) * p / 100).min(n - 1)]
                    }
                };
                Ok(
                    json!({"count": n, "p50": percentile(50), "p95": percentile(95), "p99": percentile(99)}),
                )
            }
            "env.verify" => {
                let dir = args.get("base_dir").and_then(|v| v.as_str()).unwrap_or(".");
                let mut expected = HashMap::new();
                // Dropped, an unreadable hash would leave its file unverified.
                let hashes = match args.get("file_hashes") {
                    None | Some(Value::Null) => None,
                    Some(Value::Object(hashes)) => Some(hashes),
                    Some(_) => return Err(invalid_type("file_hashes must be an object")),
                };
                for (file, hash) in hashes.into_iter().flatten() {
                    let hash = hash.as_str().ok_or_else(|| {
                        invalid_type(format!("file_hashes.{file} must be a string"))
                    })?;
                    expected.insert(file.clone(), hash.to_string());
                }
                Ok(json!({"drift": verify_environment_integrity(&expected, dir)}))
            }
            "otel.resolve_exporter" => {
                let preset =
                    overrides::choice(&args, "preset", &OTEL_PRESETS)?.unwrap_or("generic");
                let mut endpoint = args
                    .get("endpoint")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let mut headers = args
                    .get("headers")
                    .and_then(Value::as_object)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(|(key, value)| {
                                value
                                    .as_str()
                                    .map(|value| (key.clone(), Value::String(value.to_owned())))
                            })
                            .collect::<serde_json::Map<String, Value>>()
                    })
                    .unwrap_or_default();
                let endpoint_was_supplied = endpoint.is_some();
                match preset {
                    "langfuse" => {
                        if !endpoint_was_supplied {
                            let host = args
                                .get("langfuse_host")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                                .or_else(|| std::env::var("LANGFUSE_HOST").ok())
                                .unwrap_or_else(|| "http://localhost:3000".to_owned());
                            endpoint = Some(format!(
                                "{}/api/public/otel/v1/traces",
                                host.trim_end_matches('/')
                            ));
                        }
                        let public_key = args
                            .get("api_key")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| std::env::var("LANGFUSE_PUBLIC_KEY").ok());
                        let secret_key = args
                            .get("secret_key")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| std::env::var("LANGFUSE_SECRET_KEY").ok());
                        if let (Some(public_key), Some(secret_key)) = (public_key, secret_key) {
                            if !public_key.is_empty() && !secret_key.is_empty() {
                                use base64::Engine;
                                let encoded = base64::engine::general_purpose::STANDARD
                                    .encode(format!("{public_key}:{secret_key}"));
                                headers.insert(
                                    "Authorization".to_owned(),
                                    Value::String(format!("Basic {encoded}")),
                                );
                            }
                        }
                    }
                    "langtrace" => {
                        if !endpoint_was_supplied {
                            endpoint = Some("https://api.langtrace.ai/api/trace".to_owned());
                        }
                        let api_key = args
                            .get("api_key")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| std::env::var("LANGTRACE_API_KEY").ok());
                        if let Some(api_key) = api_key.filter(|value| !value.is_empty()) {
                            headers.insert("x-api-key".to_owned(), Value::String(api_key));
                        }
                    }
                    "phoenix" if !endpoint_was_supplied => {
                        endpoint = Some("http://localhost:6006/v1/traces".to_owned());
                    }
                    _ => {}
                }
                Ok(json!({
                    "endpoint": endpoint.unwrap_or_else(|| "http://localhost:4318/v1/traces".to_owned()),
                    "headers": headers,
                }))
            }
            "otel.exporter.create" => {
                overrides::choice(&args, "preset", &OTEL_PRESETS)?;
                let mode = overrides::choice_any_case(&args, "trace_export_data", &OTEL_MODES)?
                    .unwrap_or_else(|| "digest".to_owned());
                let resolution = args.clone();
                let resolved_text =
                    ish_invoke_json("otel.resolve_exporter", &resolution.to_string());
                let resolved: Value =
                    serde_json::from_str(&resolved_text).map_err(|error| error.to_string())?;
                let resolved = resolved
                    .get("data")
                    .ok_or("OTel exporter resolution failed")?;
                let headers = resolved
                    .get("headers")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                // `otel.resolve_exporter` keeps the string values only.
                let given = args.get("headers").and_then(Value::as_object);
                for (name, value) in given.into_iter().flatten() {
                    if !value.is_string() && !value.is_null() {
                        match reqwest::header::HeaderName::from_bytes(name.as_bytes()) {
                            Ok(header) => crate::warnings::ish_warn!(
                                "OTel exporter: the header '{header}' is not sent: its value is not a string"
                            ),
                            Err(_) => crate::warnings::ish_warn!(
                                "OTel exporter: a header is not sent: its name is not an HTTP header name"
                            ),
                        }
                    }
                }
                let mut header_map = reqwest::header::HeaderMap::new();
                for (name, value) in &headers {
                    // A header that cannot be sent is reported; its value is never printed, and neither is a name
                    // that is not a header name (it can be a whole `name: value` line).
                    let Ok(header) = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                    else {
                        crate::warnings::ish_warn!(
                            "OTel exporter: a header is not sent: its name is not an HTTP header name"
                        );
                        continue;
                    };
                    match value
                        .as_str()
                        .and_then(|value| reqwest::header::HeaderValue::from_str(value).ok())
                    {
                        Some(value) => {
                            header_map.insert(header, value);
                        }
                        None => crate::warnings::ish_warn!(
                            "OTel exporter: the header '{header}' is not sent: its value is not an HTTP header value"
                        ),
                    }
                }
                let timeout_seconds = otel_exporter_timeout_seconds(&args);
                // The headers can hold API keys, so an export never follows a redirect: the
                // export ends there and logs `redirect_refusal`'s error (see lifecycle.rs).
                let client = ish_models::transport::client_builder()?
                    .timeout(std::time::Duration::from_secs_f64(timeout_seconds))
                    .default_headers(header_map)
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|error| ish_data_plane::http_wire::error_chain_text(&error))?;
                let handle = next_handle("otel_exporter");
                let service_name = args
                    .get("service_name")
                    .and_then(Value::as_str)
                    .unwrap_or("ish-agent")
                    .to_owned();
                reg.otel_exporters.insert(
                    handle.clone(),
                    Arc::new(ParkingMutex::new(handles::OTelExporter {
                        endpoint: resolved
                            .get("endpoint")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        headers: headers.clone(),
                        service_name: service_name.clone(),
                        mode: mode.clone(),
                        export_to_memory: args
                            .get("export_to_memory")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        disabled: args
                            .get("disabled")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        genai: args.get("genai").and_then(Value::as_bool).unwrap_or(false),
                        preset: args
                            .get("preset")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        export_timeout: timeout_seconds,
                        client,
                        spans: Default::default(),
                        in_flight: Arc::new(tokio::sync::Semaphore::new(
                            handles::MAX_OTEL_EXPORTS_IN_FLIGHT,
                        )),
                        cancellation: CancellationToken::new(),
                        failures: Default::default(),
                    })),
                );
                let exporter = reg
                    .otel_exporters
                    .get(&handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid OTel exporter handle"))?;
                let mut created = otel_exporter_settings(&exporter.lock());
                drop(exporter);
                created["handle"] = json!(handle);
                Ok(created)
            }
            "otel.exporter.on_lifecycle" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let exporter = reg
                    .otel_exporters
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid OTel exporter handle"))?
                    .clone();
                let request = args.get("request").ok_or_else(|| {
                    crate::ffi::invalid_argument("otel.exporter.on_lifecycle requires request")
                })?;
                Ok(lifecycle::record_otel_lifecycle(&exporter, request))
            }
            "otel.exporter.spans" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let exporter = reg
                    .otel_exporters
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid OTel exporter handle"))?;
                let answer = exporter.lock().spans.snapshot();
                Ok(answer)
            }
            "otel.exporter.observer" => lifecycle::observer_descriptor("otel_exporter", &args, reg),
            "otel.exporter.describe" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let exporter = reg
                    .otel_exporters
                    .get(handle)
                    .ok_or_else(|| crate::ffi::invalid_argument("Invalid OTel exporter handle"))?;
                let settings = otel_exporter_settings(&exporter.lock());
                Ok(settings)
            }
            "otel.project" => {
                let val = args.get("value").cloned().unwrap_or(Value::Null);
                let mode = overrides::choice(&args, "mode", &OTEL_MODES)?.unwrap_or("digest");
                Ok(json!({"projected": project_otel_value(&val, mode)}))
            }
            "otel.build_span" => {
                let svc = args
                    .get("service_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("ish-agent");
                let mode = overrides::choice(&args, "mode", &OTEL_MODES)?.unwrap_or("digest");
                let tid = args
                    .get("trace_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tr_0");
                let sid = args
                    .get("span_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("sp_0");
                let pid = args.get("parent_span_id").and_then(|v| v.as_str());
                let et = args
                    .get("entity_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool");
                let en = args
                    .get("entity_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("op");
                let dur = args.get("duration_ms").and_then(|v| v.as_f64());
                let err = args.get("error").and_then(|v| v.as_str());
                let now_ns = overrides::nonnegative_u64(&args, "now_ns")?
                    .unwrap_or(1_700_000_000_000_000_000);
                let mut attrs = HashMap::new();
                if let Some(obj) = args.get("attributes").and_then(|v| v.as_object()) {
                    for (k, v) in obj {
                        attrs.insert(k.clone(), v.clone());
                    }
                }
                Ok(build_otlp_span_json(
                    svc, mode, tid, sid, pid, et, en, dur, err, attrs, now_ns,
                ))
            }
            "otel.lifecycle_span" => {
                let context = args
                    .get("context")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "otel.lifecycle_span requires a context object",
                        )
                    })?;
                let service_name = args
                    .get("service_name")
                    .and_then(Value::as_str)
                    .unwrap_or("ish-agent");
                let mode = overrides::choice(&args, "mode", &OTEL_MODES)?.unwrap_or("digest");
                let trace_id =
                    context
                        .get("trace_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            crate::ffi::invalid_argument(
                                "otel.lifecycle_span context.trace_id is required",
                            )
                        })?;
                let span_id = context
                    .get("span_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "otel.lifecycle_span context.span_id is required",
                        )
                    })?;
                let parent_span_id = context.get("parent_span_id").and_then(Value::as_str);
                let entity_type = context
                    .get("entity_type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "otel.lifecycle_span context.entity_type is required",
                        )
                    })?;
                let entity_name = context
                    .get("entity_name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "otel.lifecycle_span context.entity_name is required",
                        )
                    })?;
                let duration_ms = context.get("duration_ms").and_then(Value::as_f64);
                let error = context.get("error").and_then(Value::as_str);
                let mut attributes = HashMap::new();
                attributes.insert("service.name".to_string(), json!(service_name));
                attributes.insert("entity.name".to_string(), json!(entity_name));
                attributes.insert("entity.type".to_string(), json!(entity_type));
                if let Some(input) = context
                    .get("input_payload")
                    .filter(|value| !value.is_null())
                {
                    attributes.insert("input.payload".to_string(), input.clone());
                    // Standard OpenTelemetry GenAI / OpenLLMetry / Langfuse attributes
                    let val_str = if input.is_string() {
                        input.as_str().unwrap().to_string()
                    } else {
                        serde_json::to_string(input).unwrap_or_default()
                    };
                    attributes.insert("input.value".to_string(), json!(val_str));
                    attributes.insert("langfuse.observation.input".to_string(), json!(val_str));
                }
                if let Some(output) = context
                    .get("output_payload")
                    .filter(|value| !value.is_null())
                {
                    attributes.insert("output.payload".to_string(), output.clone());
                    // Standard OpenTelemetry GenAI / OpenLLMetry / Langfuse attributes
                    let val_str = if output.is_string() {
                        output.as_str().unwrap().to_string()
                    } else {
                        serde_json::to_string(output).unwrap_or_default()
                    };
                    attributes.insert("output.value".to_string(), json!(val_str));
                    attributes.insert("langfuse.observation.output".to_string(), json!(val_str));
                }
                if let Some(error) = error {
                    attributes.insert("error".to_string(), json!(true));
                    attributes.insert("error.message".to_string(), json!(error));
                }
                if args.get("genai").and_then(Value::as_bool).unwrap_or(false) {
                    attributes.insert("gen_ai.system".to_string(), json!("ish"));
                    attributes.insert(
                        "traceloop.span.kind".to_string(),
                        json!(if entity_type == "model" {
                            "agent"
                        } else {
                            "tool"
                        }),
                    );
                    attributes.insert("traceloop.entity.name".to_string(), json!(entity_name));
                    if entity_type == "model" {
                        attributes.insert("gen_ai.request.model".to_string(), json!(entity_name));
                        if let Some(Value::Array(messages)) = context
                            .get("input_payload")
                            .filter(|value| !value.is_null())
                        {
                            let projected = project_otel_value(&json!(messages), mode);
                            attributes.insert(
                                "gen_ai.prompt".to_string(),
                                json!(serde_json::to_string(&projected).unwrap_or_default()),
                            );
                        }
                        if let Some(output) = context
                            .get("output_payload")
                            .filter(|value| !value.is_null())
                        {
                            let projected = project_otel_value(output, mode);
                            attributes.insert(
                                "gen_ai.completion".to_string(),
                                json!(serde_json::to_string(&projected).unwrap_or_default()),
                            );
                        }
                        if let Some(metadata) = context.get("metadata").and_then(Value::as_object) {
                            for name in ["prompt_tokens", "completion_tokens"] {
                                if let Some(value) =
                                    metadata.get(name).filter(|value| value.is_number())
                                {
                                    let key = if name == "prompt_tokens" {
                                        "gen_ai.usage.prompt_tokens"
                                    } else {
                                        "gen_ai.usage.completion_tokens"
                                    };
                                    attributes.insert(key.to_string(), value.clone());
                                }
                            }
                        }
                    }
                }
                if let Some(extra) = args.get("attributes").and_then(Value::as_object) {
                    for (key, value) in extra {
                        attributes.insert(key.clone(), value.clone());
                    }
                }
                let now_ns = overrides::nonnegative_u64(&args, "now_ns")?.unwrap_or_else(|| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|duration| duration.as_nanos().min(u64::MAX as u128) as u64)
                        .unwrap_or(0)
                });
                Ok(build_otlp_span_json(
                    service_name,
                    mode,
                    trace_id,
                    span_id,
                    parent_span_id,
                    entity_type,
                    entity_name,
                    duration_ms,
                    error,
                    attributes,
                    now_ns,
                ))
            }
            "otel.export_payload" => {
                let service_name = args
                    .get("service_name")
                    .and_then(Value::as_str)
                    .unwrap_or("ish-agent");
                let spans = args.get("spans").and_then(Value::as_array).ok_or_else(|| {
                    crate::ffi::invalid_argument("otel.export_payload requires a spans array")
                })?;
                Ok(json!({
                    "resourceSpans": [{
                        "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": service_name}}]},
                        "scopeSpans": [{"scope": {"name": "ish-agent-harness", "version": "1.0.0"}, "spans": spans}]
                    }]
                }))
            }
            "trace.context.parse" => {
                let traceparent =
                    args.get("traceparent")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            crate::ffi::invalid_type("traceparent is required and must be a string")
                        })?;
                let tracestate = args.get("tracestate").and_then(Value::as_str);
                let context = crate::interceptors::TraceContext::parse(traceparent, tracestate)
                    .map_err(str::to_string)?;
                serde_json::to_value(context).map_err(|error| error.to_string())
            }
            "trace.context.format" => {
                // The context is the trace parent `trace.context.parse` returns: its ids and flags.
                let context = args
                    .get("context")
                    .and_then(Value::as_object)
                    .ok_or_else(|| invalid_argument("trace.context.format requires context"))?;
                let trace_id =
                    context
                        .get("trace_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            "context.trace_id is required and must be a string".to_string()
                        })?;
                let parent_id = context
                    .get("parent_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        "context.parent_id is required and must be a string".to_string()
                    })?;
                let flags = context
                    .get("trace_flags")
                    .and_then(Value::as_str)
                    .unwrap_or("01");
                Ok(
                    json!({"traceparent": crate::interceptors::TraceParent::format(trace_id, parent_id, flags).map_err(str::to_string)?}),
                )
            }
            "trace.context.child" => {
                // The parent is a trace context (`traceparent` text and optional `tracestate`). Rust makes the
                // child's span id unless the caller supplies one.
                let parent = args
                    .get("parent")
                    .and_then(Value::as_object)
                    .ok_or_else(|| invalid_argument("trace.context.child requires parent"))?;
                let traceparent = parent
                    .get("traceparent")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        invalid_type("parent.traceparent is required and must be a string")
                    })?;
                let tracestate = parent.get("tracestate").and_then(Value::as_str);
                let child_span_id = match args.get("child_span_id") {
                    None | Some(Value::Null) => {
                        Uuid::new_v4().simple().to_string()[..16].to_string()
                    }
                    Some(Value::String(id)) => id.clone(),
                    Some(_) => return Err(invalid_argument("child_span_id must be a string")),
                };
                let context = crate::interceptors::TraceContext::parse(traceparent, tracestate)
                    .and_then(|context| context.child(&child_span_id))
                    .map_err(invalid_argument)?;
                serde_json::to_value(context).map_err(|error| error.to_string())
            }
            "prompt.assemble" => {
                let base = args
                    .get("base_instructions")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let parse_pairs = |field: &str, key: &str, value: &str| {
                    args.get(field)
                        .map(|entries| {
                            entries
                                .as_array()
                                .ok_or_else(|| {
                                    crate::ffi::invalid_type(format!("{field} must be an array"))
                                })?
                                .iter()
                                .map(|entry| {
                                    let entry = entry.as_object().ok_or_else(|| {
                                        format!("{field} entries must be objects")
                                    })?;
                                    let key_value =
                                        entry.get(key).and_then(Value::as_str).ok_or_else(
                                            || format!("{field} entries require string {key}"),
                                        )?;
                                    let content_value =
                                        entry.get(value).and_then(Value::as_str).ok_or_else(
                                            || format!("{field} entries require string {value}"),
                                        )?;
                                    Ok((key_value.to_string(), content_value.to_string()))
                                })
                                .collect::<Result<Vec<_>, String>>()
                        })
                        .unwrap_or_else(|| Ok(Vec::new()))
                };
                let subagents = parse_pairs("subagents", "name", "description")?;
                let context_projections = parse_pairs("context_projections", "key", "value")?;
                let context_block = match args.get("context_block") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(value)) => Some(value.as_str()),
                    _ => {
                        return Err(crate::ffi::invalid_type(
                            "context_block must be a string or null",
                        ))
                    }
                };
                Ok(json!({"prompt": assemble_system_prompt(
                    base,
                    &subagents,
                    &context_projections,
                    context_block,
                )}))
            }
            "subagent.task.schema" => {
                request_walk::tools(&args, "host_subagents")?;
                let host_descriptors = args
                    .get("host_subagents")
                    .filter(|value| value.is_array())
                    .map(crate::subagents::parse_host_subagent_descriptors)
                    .transpose()
                    .map_err(caller_mistake)?;
                if args.get("standalone").and_then(Value::as_bool) == Some(true) {
                    let Some([descriptor]) = host_descriptors.as_deref() else {
                        return Err(crate::ffi::invalid_argument(
                            "A standalone host subagent tool requires one descriptor",
                        ));
                    };
                    let parameters = json!({
                        "type": "object",
                        "properties": {
                            "task": {"type": "string", "description": "Task for the child agent."},
                            "context": {"type": "string", "description": "Optional context for the task."}
                        },
                        "required": ["task"]
                    });
                    return Ok(json!({
                        "parameters": parameters,
                        "tool": {
                            "name": descriptor.name,
                            "description": descriptor.description,
                            "parameters": parameters,
                            "return_direct": descriptor.return_direct,
                            "requires_approval": descriptor.requires_approval
                        }
                    }));
                }
                let (agents, host_metadata) = if let Some(descriptors) = host_descriptors {
                    crate::subagents::ensure_unique_host_subagent_names(&descriptors)
                        .map_err(caller_mistake)?;
                    (
                        descriptors
                            .iter()
                            .map(|descriptor| {
                                (descriptor.name.clone(), descriptor.description.clone())
                            })
                            .collect::<Vec<_>>(),
                        Some(descriptors),
                    )
                } else {
                    let agents: std::collections::BTreeMap<String, String> =
                        serde_json::from_value(
                            args.get("subagents").cloned().unwrap_or_else(|| json!({})),
                        )
                        .map_err(|error| {
                            crate::ffi::invalid_argument(format!(
                                "Invalid subagent descriptors: {error}"
                            ))
                        })?;
                    (agents.into_iter().collect::<Vec<_>>(), None)
                };
                let names = agents
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>();
                let description = crate::subagents::host_task_tool_description(&names);
                let mut result = json!({
                    "parameters": crate::subagents::task_tool_parameters_schema(&agents),
                });
                if args.get("include_description").and_then(Value::as_bool) == Some(true) {
                    result["description"] = json!(description);
                }
                if let Some(name) = args.get("unknown_name").and_then(Value::as_str) {
                    result["unknown_message"] = json!(
                        crate::subagents::unknown_host_subagent_message(name, &names)
                    );
                }
                if let Some(descriptors) = host_metadata {
                    let return_direct = descriptors.len() == 1 && descriptors[0].return_direct;
                    let requires_approval = descriptors
                        .iter()
                        .any(|descriptor| descriptor.requires_approval);
                    result["tool"] = json!({
                        "name": "task",
                        "description": description,
                        "parameters": result["parameters"],
                        "return_direct": return_direct,
                        "requires_approval": requires_approval
                    });
                }
                Ok(result)
            }
            "subagent.definition.normalize" => {
                let definition = args
                    .get("definition")
                    .ok_or_else(|| crate::ffi::invalid_argument("definition is required"))?;
                let mut checked = definition.clone();
                agent_definition::subagent_model_members(&mut checked, "request.definition")?;
                if !definition.is_object() {
                    return Err(invalid_type("a subagent definition must be an object"));
                }
                // as the one child of a run, whose model is then made
                let child = json!({"subagents": [checked]});
                agent_definition::make_subagent_models(&child, None)?;
                let definition = crate::subagents::normalize_definition(&child["subagents"][0])
                    .map_err(caller_mistake)?;
                Ok(json!({"definition": definition}))
            }
            "subagent.task.normalize" => {
                let arguments = args.get("arguments").unwrap_or(&Value::Null);
                if args.get("standalone").and_then(Value::as_bool) == Some(true) {
                    let arguments = arguments.as_object().ok_or_else(|| {
                        crate::ffi::invalid_type("Subagent arguments must be an object")
                    })?;
                    let prompt =
                        arguments
                            .get("task")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                crate::ffi::invalid_type("Subagent task must be a string")
                            })?;
                    return Ok(json!({
                        "subagent_name": "",
                        "prompt": prompt,
                        "context": arguments.get("context").and_then(Value::as_str)
                    }));
                }
                let normalized = crate::subagents::normalize_task_arguments(arguments)?;
                serde_json::to_value(normalized).map_err(|error| error.to_string())
            }
            "subagent.task.prepare" => {
                let prompt = args.get("prompt").and_then(Value::as_str).ok_or_else(|| {
                    crate::ffi::invalid_argument("subagent.task.prepare requires a string prompt")
                })?;
                let source_data: Vec<(String, String)> = args
                    .get("source_data")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|item| {
                        let key = item.get("key").and_then(Value::as_str).ok_or_else(|| {
                            "source_data entries require a string key".to_string()
                        })?;
                        let value = item.get("value").and_then(Value::as_str).ok_or_else(|| {
                            "source_data entries require a string value".to_string()
                        })?;
                        Ok((key.to_string(), value.to_string()))
                    })
                    .collect::<Result<_, String>>()?;
                let mut prepared = crate::subagents::prepare_task_prompt(
                    prompt,
                    &source_data,
                    args.get("pass_by_reference")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    args.get("subagent_instructions")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                );
                // The host reports how the subagent runs; Rust decides how the task is handed over.
                if let Some(executor) = args.get("executor").filter(|value| !value.is_null()) {
                    let fact = |name: &str| {
                        executor.get(name).and_then(Value::as_bool).ok_or_else(|| {
                            invalid_argument(format!(
                                "subagent.task.prepare executor needs a boolean {name}"
                            ))
                        })
                    };
                    let (execute, agent) = (fact("execute")?, fact("agent")?);
                    agent_runner_rules::require_executor_facts(execute, agent)?;
                    let context = args
                        .get("context")
                        .and_then(Value::as_str)
                        .is_some_and(|context| !context.is_empty());
                    let accepts_context = executor
                        .get("accepts_context")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    // An execute handler wins over an agent instance. A nested agent inherits the task's
                    // source data; a handler gets the context only when it takes one and there is one.
                    let run = if execute { "execute" } else { "agent" };
                    prepared["run"] = json!(run);
                    prepared["pass_context"] = json!(execute && accepts_context && context);
                    prepared["inherited_source_data"] = if run == "agent" {
                        prepared["source_data"].clone()
                    } else {
                        json!({})
                    };
                }
                Ok(prepared)
            }
            "subagent.task.virtualized_reference" => {
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let handle = args
                    .get("handle")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .replace("$BLOB:", "$DATA:");
                let chars = overrides::nonnegative_u64(&args, "chars")?.unwrap_or(0);
                Ok(
                    json!({"text": format!("[Source Data Reference — {key}]: Virtualized payload ({chars} chars) stored as handle `{handle}`. Pass `{handle}` to analytical tools to dereference in-memory.")}),
                )
            }
            "subagent.task.virtualization_plan" => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                let threshold =
                    overrides::nonnegative_u64(&args, "threshold")?.unwrap_or(600) as usize;
                Ok(
                    json!({"virtualize":text.chars().count() > threshold,"chars":text.chars().count()}),
                )
            }
            "subagent.task.format_report" => {
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let agent = args.get("agent").and_then(Value::as_str).unwrap_or("");
                let report = args.get("report").and_then(Value::as_str).unwrap_or("");
                let preview = report
                    .chars()
                    .take(600)
                    .collect::<String>()
                    .trim()
                    .to_string();
                let truncated = report.chars().count() > 600;
                Ok(
                    json!({"text": format!("[Subagent Report stored by reference in Context: key='{key}' ({} chars)]\nSummary Preview:\n{}{}\nUse `read_context('{key}')` to inspect full details as needed.", report.chars().count(), preview, if truncated { "..." } else { "" }), "agent": agent}),
                )
            }
            "approval.snapshot.prepare" => {
                let snapshot_id = args
                    .get("snapshot_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let action = args.get("action").filter(|value| !value.is_null()).cloned();
                let mut history = args
                    .get("history")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let pending_actions = action.as_ref().map(|value| vec![json!({
                    "name": value.get("name").cloned().unwrap_or(Value::Null),
                    "arguments": value.get("arguments").cloned().unwrap_or_else(|| json!({})),
                    "id": value.get("id").cloned().unwrap_or(Value::Null)
                })]).unwrap_or_default();
                if let Some(action) = action {
                    let action_id = action.get("id").and_then(Value::as_str).unwrap_or("");
                    let exists = history.iter().any(|message| {
                        message.get("role").and_then(Value::as_str) == Some("assistant")
                            && message
                                .get("tool_calls")
                                .and_then(Value::as_array)
                                .is_some_and(|calls| {
                                    calls.iter().any(|call| {
                                        call.get("id").and_then(Value::as_str) == Some(action_id)
                                    })
                                })
                    });
                    if !exists {
                        history
                            .push(json!({"role":"assistant","content":"","tool_calls":[action]}));
                    }
                }
                Ok(json!({
                    "snapshot_data":{"snapshot_id":snapshot_id},
                    "status":"pending_approval",
                    "history":history,
                    "pending_actions":pending_actions
                }))
            }
            "subagent.guard.check" => {
                let target_agent = args
                    .get("target_agent")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument("subagent.guard.check requires target_agent")
                    })?;
                let depth = args.get("depth").and_then(Value::as_i64).ok_or_else(|| {
                    crate::ffi::invalid_argument("subagent.guard.check requires integer depth")
                })?;
                let max_depth = args
                    .get("max_depth")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "subagent.guard.check requires integer max_depth",
                        )
                    })?;
                let chain: Vec<String> =
                    serde_json::from_value(args.get("chain").cloned().unwrap_or_else(|| json!([])))
                        .map_err(|error| {
                            crate::ffi::invalid_argument(format!(
                                "Invalid delegation chain: {error}"
                            ))
                        })?;
                let decision =
                    crate::subagents::check_recursion_guard(target_agent, depth, &chain, max_depth);
                // `enforce`: a refusal is the call's error (code subagent_cycle or
                // subagent_depth_exceeded, Rust's text and details), as agent.run reports it.
                let enforce = match args.get("enforce") {
                    None | Some(Value::Null) => false,
                    Some(value) => value
                        .as_bool()
                        .ok_or_else(|| invalid_type("enforce must be a boolean"))?,
                };
                match crate::subagents::delegation_refusal(&decision, max_depth, target_agent) {
                    Some(refusal) if enforce => {
                        let mut details = json!({
                            "depth": refusal.depth,
                            "max_depth": refusal.max_depth,
                            "chain": refusal.chain,
                        });
                        if let Some(target_agent) = &refusal.target_agent {
                            details["target_agent"] = json!(target_agent);
                        }
                        Err(coded_error_with_details(
                            &refusal.code,
                            &refusal.message,
                            details,
                        ))
                    }
                    _ => Ok(decision),
                }
            }
            "server.validate_bind" => (|| {
                if matches!(args.get("host"), Some(Value::Null)) {
                    return Err(crate::ffi::invalid_type(
                        "server.validate_bind host must be a string",
                    ));
                }
                let has_auth_token = match args.get("has_auth_token") {
                    None => false,
                    Some(value) => value.as_bool().ok_or_else(|| {
                        "server.validate_bind has_auth_token must be a boolean".to_string()
                    })?,
                };
                let bind = server_host::BindSettings::parse(&args, "server.validate_bind ")?;
                validate_http_server_bind(&bind.host, has_auth_token)?;
                let mut resolved = bind.to_json();
                resolved["allowed"] = json!(true);
                Ok(resolved)
            })()
            .map_err(invalid_argument),
            "server.validate_request" => {
                let token = match args.get("auth_token") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or_else(|| {
                        "server.validate_request auth_token must be a string or null".to_string()
                    })?),
                };
                let authorization = match args.get("authorization") {
                    None => "",
                    Some(value) => value.as_str().ok_or_else(|| {
                        "server.validate_request authorization must be a string".to_string()
                    })?,
                };
                let content_length = match args.get("content_length") {
                    None => 0,
                    Some(value) => value.as_i64().ok_or_else(|| {
                        "server.validate_request content_length must be an integer".to_string()
                    })?,
                };
                let transfer_encoding = match args.get("transfer_encoding") {
                    None | Some(Value::Null) => "",
                    Some(value) => value.as_str().ok_or_else(|| {
                        "server.validate_request transfer_encoding must be a string".to_string()
                    })?,
                };
                let has_content_length = match args.get("has_content_length") {
                    None => false,
                    Some(value) => value.as_bool().ok_or_else(|| {
                        "server.validate_request has_content_length must be a boolean".to_string()
                    })?,
                };
                let max_body_bytes = match args.get("max_body_bytes") {
                    None => DEFAULT_HTTP_MAX_BODY_BYTES,
                    Some(value) => usize::try_from(value.as_u64().ok_or_else(|| {
                        "server.validate_request max_body_bytes must be a non-negative integer"
                            .to_string()
                    })?)
                    .map_err(|_| {
                        "server.validate_request max_body_bytes exceeds the platform limit"
                            .to_string()
                    })?,
                };
                let result =
                    validate_http_request(authorization, token, content_length, max_body_bytes)
                        .and_then(|()| {
                            validate_http_request_framing(transfer_encoding, has_content_length)
                        });
                match result {
                    Ok(()) => Ok(json!({"allowed": true, "status": 200})),
                    Err((status, error)) => {
                        Ok(json!({"allowed": false, "status": status, "error": error}))
                    }
                }
            }
            "server.route" => {
                let method = args.get("method").and_then(Value::as_str).ok_or_else(|| {
                    crate::ffi::invalid_type("server.route method must be a string")
                })?;
                let target = args.get("target").and_then(Value::as_str).ok_or_else(|| {
                    crate::ffi::invalid_type("server.route target must be a string")
                })?;
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                let accept = args.get("accept").and_then(Value::as_str).unwrap_or("");
                plan_http_route(method, target, body.as_bytes(), accept).map_err(answer_error)
            }
            "server.sse_frame" => {
                if let Some(comment) = args.get("comment") {
                    if args.get("event_type").is_some() || args.get("data").is_some() {
                        return Err(crate::ffi::invalid_argument(
                            "server.sse_frame comment cannot be combined with event_type or data",
                        ));
                    }
                    let comment = comment.as_str().ok_or_else(|| {
                        crate::ffi::invalid_type("server.sse_frame comment must be a string")
                    })?;
                    return Ok(json!({"frame": crate::http_server::format_sse_comment(comment)}));
                }
                let event_type = match args.get("event_type") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or_else(|| {
                        "server.sse_frame event_type must be a string or null".to_string()
                    })?),
                };
                // An omitted `data` is JSON null: hosts never send an unset field.
                let data = args.get("data").unwrap_or(&Value::Null);
                let frame = crate::http_server::format_sse_frame(event_type, data)
                    .map_err(invalid_argument)?;
                Ok(json!({"frame": frame}))
            }
            "server.json_body" => {
                // An omitted `data` is JSON null: hosts never send an unset field.
                let data = args.get("data").unwrap_or(&Value::Null);
                let body = crate::http_server::format_json_response_body(data)?;
                Ok(json!({"body": body, "content_type": "application/json; charset=utf-8"}))
            }
            "server.response_plan" => match (args.get("outcome"), args.get("status")) {
                (Some(outcome), None) => {
                    let outcome = outcome.as_str().ok_or_else(|| {
                        "server.response_plan outcome must be a string".to_string()
                    })?;
                    crate::http_server::response_plan(outcome, &args)
                }
                (None, Some(status)) => {
                    let status = status.as_i64().ok_or_else(|| {
                        "server.response_plan status must be an integer".to_string()
                    })?;
                    // An omitted `data` is JSON null: hosts never send an unset field.
                    let data = args.get("data").unwrap_or(&Value::Null);
                    crate::http_server::response_plan_for_status(status, data)
                }
                _ => Err(crate::ffi::invalid_argument(
                    "server.response_plan requires exactly one of outcome or status",
                )),
            },
            "server.stream_plan" => {
                let format = args.get("format").and_then(Value::as_str).ok_or_else(|| {
                    crate::ffi::invalid_type("server.stream_plan format must be a string")
                })?;
                crate::http_server::stream_plan(format)
            }
            "server.stream_record" => {
                let format = args.get("format").and_then(Value::as_str).ok_or_else(|| {
                    crate::ffi::invalid_type("server.stream_record format must be a string")
                })?;
                let event_type = match args.get("event_type") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or_else(|| {
                        "server.stream_record event_type must be a string or null".to_string()
                    })?),
                };
                let comment = match args.get("comment") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or_else(|| {
                        "server.stream_record comment must be a string or null".to_string()
                    })?),
                };
                let event_source = match args.get("event_source") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str().ok_or_else(|| {
                        "server.stream_record event_source must be a string or null".to_string()
                    })?),
                };
                // An omitted `data` is JSON null: hosts never send an unset field.
                let data = args.get("data").unwrap_or(&Value::Null);
                let record = crate::http_server::format_stream_record(
                    format,
                    event_type,
                    event_source,
                    data,
                    comment,
                )?;
                // `chunked`: the record as one HTTP/1.1 transfer chunk (a socket host's NDJSON stream).
                let chunked = match args.get("chunked") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(value)) => *value,
                    Some(_) => {
                        return Err(crate::ffi::invalid_type(
                            "server.stream_record chunked must be a boolean",
                        ))
                    }
                };
                if chunked {
                    return Ok(json!({"record": crate::http_server::http_chunk(&record)}));
                }
                Ok(json!({"record": record}))
            }
            "crypto.sha256" => {
                if let Some(detailed) = portable_helpers::sha256_bytes(&args)? {
                    return Ok(detailed);
                }
                let data = args.get("text").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"sha256": crate::crypto::hash_sha256(data.as_bytes())}))
            }
            "crypto.info" => crate::crypto::info_from_args(&args).map_err(invalid_argument),
            "model.decide" => {
                if let Some(refusal) = request_walk::wrong_type(op, &mut args.clone()) {
                    return Err(refusal);
                }
                run_on_shared_ffi_runtime(ish_models::decisions::decide_from_args_reporting(&args))?
                    .map_err(|failure| match failure.billed {
                        // a failed decision has no result to carry what it was billed
                        Some(billed) => coded_error_with_details(
                            "unclassified_error",
                            &failure.message,
                            json!(billed),
                        ),
                        None => failure.message,
                    })
            }
            // A close is never stopped half-way by the call's token (an agent calling `handle.close`
            // as an operation tool in a run that is cancelled): a session ends its jobs, MCP
            // connections and state, a server its connections, whatever the caller's token does.
            // Where the close runs on a task of its own, a cancelled caller stops waiting for it.
            "handle.close" => with_uncancellable_close(|| {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                test_pause::at("handle.close.dispatch", handle);
                handles::close_handle_now(reg, handle)
            }),
            "handle.release" => with_uncancellable_close(|| {
                // The SDK object was collected: closed now, or when the last core object that names
                // the handle ends (see `handles::Pins`).
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"closed": handles::release_handle(reg, handle)?}))
            }),
            _ => Err(invalid_argument(format!("Unknown operation '{}'", op))),
        })(),
    };

    let answer = match res {
        Ok(mut val) => {
            agent_definition::tool_descriptors_carry_schema(op, &mut val);
            if omit_unset {
                unset_members::omit(op, &mut val);
            }
            success_envelope(val)
        }
        Err(err) => error_envelope(err),
    };
    let text = json_text(&answer);
    *related = Related {
        named,
        answer: Some(answer),
    };
    text
}

pub mod c_api;
pub use c_api::*;

#[cfg(test)]
mod error_details_tests {
    use super::*;

    #[test]
    fn a_number_no_float_can_hold_is_refused_coming_in_and_going_out() {
        let huge = format!("1{}", "0".repeat(400));
        for text in ["1e400", "-1e400", huge.as_str()] {
            let refused = parse_request_json(&format!(r#"{{"k": [{text}]}}"#)).unwrap_err();
            assert!(refused.contains(OUT_OF_RANGE_NUMBER), "{refused}");
            let data: Value = serde_json::from_str(&format!("[{text}]")).unwrap();
            let answered = success_envelope(data);
            assert_eq!(answered["code"], "decode_failed", "{text}");
            assert_eq!(
                answered["error"], "a JSON value does not have the expected type",
                "the catalogue's message (error-codes.json)"
            );
        }
        for text in ["1e308", "18446744073709551616", "-0.0"] {
            assert!(parse_request_json(text).is_ok(), "{text}");
        }
    }

    /// The text scan that spares most answers a parse lets every number no float can hold through to it.
    #[test]
    fn an_answer_with_a_number_no_float_can_hold_is_found() {
        let huge = format!("1{}", "0".repeat(400));
        for number in ["1e400", "-1E+400", "1.5e999", huge.as_str()] {
            for text in [
                number.to_string(),
                format!(r#"{{"a": [{number}]}}"#),
                format!(r#"{{"a": NaN, "b": {number}}}"#),
            ] {
                assert!(answer_has_out_of_range_number(&text), "{text}");
            }
        }
        let digits = "1".repeat(308);
        for text in [
            "1e308",
            r#""1e400""#,
            r#"{"id": "3e400"}"#,
            "",
            "1e400 words",
            "null",
            digits.as_str(),
        ] {
            assert!(!answer_has_out_of_range_number(text), "{text}");
        }
    }

    /// An identifier or a hash in a string is no number: such an answer is not parsed a second time.
    #[test]
    fn the_scan_for_a_huge_number_skips_the_strings() {
        let digits = "7".repeat(400);
        for text in [
            r#"{"id": "3e8a"}"#.to_string(),
            r#""a \" 1e400""#.to_string(),
            r#"["\\", "2E9", 1.5]"#.to_string(),
            format!(r#"{{"hash": "{digits}"}}"#),
        ] {
            assert!(!may_have_out_of_range_number(&text), "{text}");
        }
        for text in [r#"{"a": "\\", "b": 1e400}"#, r#"["\"", 3e8]"#] {
            assert!(may_have_out_of_range_number(text), "{text}");
        }
    }

    /// `json_depth.read` of the catalogue is the depth the reader takes, and no deeper one.
    #[test]
    fn a_request_is_read_as_deep_as_the_catalogue_says() {
        let read = abi_operation_schemas()["json_depth"]["read"]
            .as_u64()
            .unwrap() as usize;
        let nested = |levels: usize| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
        assert!(parse_request_json(&nested(read)).is_ok());
        let refused = parse_request_json(&nested(read + 1)).unwrap_err();
        assert!(refused.contains("INVALID_ARGUMENT"), "{refused}");
        let written = abi_operation_schemas()["json_depth"]["written"].as_u64();
        assert!(written.unwrap() as usize > read);
    }

    /// Every failed envelope has `details`, always a JSON object.
    #[test]
    fn details_of_every_error_envelope_is_an_object() {
        let typed = format!(
            "{TYPED_RUNNER_ERROR_PREFIX}{}",
            json!({"message": "m", "code": "budget_exceeded", "details": null})
        );
        for error in [
            "boom".to_string(),
            invalid_argument("bad"),
            coded_error("revision_conflict", "lost"),
            coded_error("invalid_type", "TypeError: nope"),
            "operation cancelled".to_string(),
            typed,
            String::new(),
        ] {
            let envelope = error_envelope(error.clone());
            assert_eq!(envelope["ok"], false);
            assert!(envelope["details"].is_object(), "{error}: {envelope}");
        }
        assert_eq!(error_envelope("boom".into())["details"], json!({}));
        // Through the ABI entry point, including a refused operation.
        for (op, payload) in [("no.such.operation", "{}"), ("crypto.sha256", "not json")] {
            let out: Value = serde_json::from_str(&ish_invoke_json(op, payload)).unwrap();
            assert_eq!(out["ok"], false, "{op}");
            assert_eq!(out["details"], json!({}), "{op}: {out}");
        }
        // A typed run error keeps its own details.
        let typed = format!(
            "{TYPED_RUNNER_ERROR_PREFIX}{}",
            json!({"message": "m", "code": "budget_exceeded", "details": {"kind": "budget"}})
        );
        assert_eq!(error_envelope(typed)["details"], json!({"kind": "budget"}));
    }
}

#[cfg(test)]
mod subagent_abi_tests {
    use serde_json::{json, Value};

    #[test]
    fn abi_operations_expose_the_shared_schema_and_argument_normalizer() {
        let schema_envelope = crate::ffi::ish_invoke_json(
            "subagent.task.schema",
            r#"{"subagents":{"shard_analyst":"Analyze telemetry"}}"#,
        );
        let schema_envelope: Value = serde_json::from_str(&schema_envelope).unwrap();
        assert_eq!(schema_envelope["ok"], true);
        assert_eq!(
            schema_envelope["data"]["parameters"]["required"],
            json!(["subagent_name", "prompt"])
        );

        let normalized_envelope = crate::ffi::ish_invoke_json(
            "subagent.task.normalize",
            r#"{"arguments":{"subagent_type":"shard_analyst","description":"Inspect the incident","extra":"ignored"}}"#,
        );
        let normalized_envelope: Value = serde_json::from_str(&normalized_envelope).unwrap();
        assert_eq!(normalized_envelope["ok"], true);
        assert_eq!(
            normalized_envelope["data"],
            json!({
                "subagent_name":"shard_analyst",
                "prompt":"Inspect the incident"
            })
        );

        let prepared_envelope = crate::ffi::ish_invoke_json(
            "subagent.task.prepare",
            r#"{"prompt":"Review invoice totals","source_data":[{"key":"invoice_data","value":"total = 12"},{"key":"private_notes","value":"secret"}]}"#,
        );
        let prepared_envelope: Value = serde_json::from_str(&prepared_envelope).unwrap();
        assert_eq!(prepared_envelope["ok"], true);
        assert_eq!(
            prepared_envelope["data"]["source_data"]["invoice_data"],
            "total = 12"
        );
        assert!(prepared_envelope["data"]["source_data"]
            .get("private_notes")
            .is_none());

        let abi_envelope = crate::ffi::ish_invoke_json(
            "abi.validate",
            r#"{"operation":"subagent.task.prepare","payload":{"prompt":"Analyze","source_data":[]}}"#,
        );
        let abi_envelope: Value = serde_json::from_str(&abi_envelope).unwrap();
        assert_eq!(abi_envelope["ok"], true);
        assert_eq!(abi_envelope["data"]["valid"], true);

        let guard_envelope = crate::ffi::ish_invoke_json(
            "subagent.guard.check",
            r#"{"target_agent":"parent","depth":1,"chain":["parent"],"max_depth":4}"#,
        );
        let guard_envelope: Value = serde_json::from_str(&guard_envelope).unwrap();
        assert_eq!(guard_envelope["ok"], true);
        assert_eq!(guard_envelope["data"]["allowed"], false);
        assert_eq!(guard_envelope["data"]["reason"], "cycle");
    }
}

#[cfg(test)]
mod prompt_abi_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    #[test]
    fn prompt_assembly_shares_subagents_and_context_projections() {
        let response = ish_invoke_json(
            "prompt.assemble",
            r#"{"base_instructions":"Base rules","subagents":[{"name":"researcher","description":"Find sources"}],"context_projections":[{"key":"ticket","value":"T-42"}],"context_block":"Context tools available"}"#,
        );
        let envelope: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(envelope["ok"], true);
        assert_eq!(envelope["data"]["prompt"], "Base rules\n\n### Available Subagents\nDelegate to subagents using the `task` tool:\n- `researcher`: Find sources\n\n### Shared Context: `ticket`\nT-42\n\nContext tools available");

        let invalid = ish_invoke_json(
            "prompt.assemble",
            r#"{"subagents":[{"name":"missing-description"}]}"#,
        );
        let envelope: Value = serde_json::from_str(&invalid).unwrap();
        assert_eq!(envelope["ok"], false);
    }
}

#[cfg(test)]
mod agui_abi_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    #[test]
    fn agui_validation_and_sse_formatting_are_shared() {
        let response = ish_invoke_json(
            "agui.event.sse",
            r#"{"event_type":"thought","data":"Analyzing query requirements...","timestamp":1.25}"#,
        );
        let envelope: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(envelope["ok"], true);
        assert_eq!(envelope["data"]["sse"], "event: thought\ndata: {\"event_type\": \"thought\", \"data\": \"Analyzing query requirements...\", \"timestamp\": 1.25}\n\n");

        let defaulted = ish_invoke_json(
            "agui.event.validate",
            r#"{"event_type":"token","data":"hello"}"#,
        );
        let envelope: Value = serde_json::from_str(&defaulted).unwrap();
        assert_eq!(envelope["ok"], true);
        let timestamp = envelope["data"]["timestamp"].as_f64().unwrap();
        assert!(timestamp.is_finite() && timestamp > 0.0);

        let explicit = ish_invoke_json(
            "agui.event.validate",
            r#"{"event_type":"token","data":"hello","timestamp":0.0}"#,
        );
        let envelope: Value = serde_json::from_str(&explicit).unwrap();
        assert_eq!(envelope["data"]["timestamp"], 0.0);

        let invalid = ish_invoke_json(
            "agui.event.validate",
            r#"{"event_type":"unknown","data":null,"timestamp":1.0}"#,
        );
        let envelope: Value = serde_json::from_str(&invalid).unwrap();
        assert_eq!(envelope["ok"], false);
        assert!(envelope["error"]
            .as_str()
            .unwrap()
            .contains("Unsupported AG-UI event type"));
    }
}

#[cfg(test)]
mod validate_request_tests {
    use super::ish_invoke_json;
    use serde_json::{json, Value};

    fn validate(args: Value) -> Value {
        let out: Value = serde_json::from_str(&ish_invoke_json(
            "server.validate_request",
            &args.to_string(),
        ))
        .expect("FFI returns a JSON envelope");
        out["data"].clone()
    }

    /// A blank token admits nobody: `validate_http_request` itself refuses it, so no caller can
    /// treat `""` as "a token is set" and accept `Bearer ` (with nothing after it).
    #[test]
    fn a_blank_token_admits_nobody() {
        for (token, authorization) in [("", "Bearer "), (" ", "Bearer  "), ("", "")] {
            let answer = validate(json!({
                "auth_token": token, "authorization": authorization, "max_body_bytes": 10,
            }));
            assert_eq!(
                (answer["allowed"].clone(), answer["status"].clone()),
                (json!(false), json!(401)),
                "{token:?} {authorization:?}"
            );
        }
        let answer = validate(json!({
            "auth_token": "t", "authorization": "Bearer t", "max_body_bytes": 10,
        }));
        assert_eq!(answer["allowed"], true);
    }
}

#[cfg(test)]
mod a2a_limit_validation_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    fn invoke(op: &str, args: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &args.to_string()))
            .expect("FFI returns a JSON envelope")
    }

    #[test]
    fn a2a_create_rejects_invalid_limits_and_preserves_defaults_and_zero() {
        for (field, value) in [
            ("max_messages", serde_json::json!(-1)),
            ("max_messages", serde_json::json!("bad")),
            ("max_bytes", serde_json::json!(-1)),
            ("max_bytes", serde_json::json!("bad")),
        ] {
            let response = invoke("a2a.create", serde_json::json!({field: value}));
            assert_eq!(response["ok"], false);
            assert_eq!(
                response["error"],
                format!("{field} must be a non-negative integer in range")
            );
        }

        let omitted = invoke("a2a.create", serde_json::json!({}));
        assert_eq!(omitted["ok"], true);
        let handle = omitted["data"]["handle"].as_str().unwrap();
        let history = invoke("a2a.history", serde_json::json!({"handle": handle}));
        assert_eq!(history["ok"], true);
        assert_eq!(history["data"]["messages"].as_array().unwrap().len(), 0);
        let _ = invoke("handle.close", serde_json::json!({"handle": handle}));

        let zero = invoke(
            "a2a.create",
            serde_json::json!({"max_messages": 0, "max_bytes": 0}),
        );
        assert_eq!(zero["ok"], true);
        let handle = zero["data"]["handle"].as_str().unwrap();
        let _ = invoke("handle.close", serde_json::json!({"handle": handle}));
    }

    #[test]
    fn a2a_history_rejects_invalid_limit_and_preserves_zero() {
        let created = invoke("a2a.create", serde_json::json!({}));
        let handle = created["data"]["handle"].as_str().unwrap();
        for value in [serde_json::json!(-1), serde_json::json!("bad")] {
            let response = invoke(
                "a2a.history",
                serde_json::json!({"handle": handle, "limit": value}),
            );
            assert_eq!(response["ok"], false);
            assert_eq!(
                response["error"],
                "limit must be a non-negative integer in range"
            );
        }

        let zero = invoke(
            "a2a.history",
            serde_json::json!({"handle": handle, "limit": 0}),
        );
        assert_eq!(zero["ok"], true);
        assert_eq!(zero["data"]["messages"].as_array().unwrap().len(), 0);
        let _ = invoke("handle.close", serde_json::json!({"handle": handle}));
    }

    #[test]
    fn a2a_route_operations_own_endpoint_lookup_and_history_decision() {
        let created = invoke("a2a.create", serde_json::json!({}));
        let handle = created["data"]["handle"].as_str().unwrap();

        let invalid = invoke(
            "a2a.endpoint.register",
            serde_json::json!({"handle": handle, "name": "  "}),
        );
        assert_eq!(invalid["ok"], false);
        assert_eq!(invalid["error"], "A2A endpoint name must not be blank");

        let registered = invoke(
            "a2a.endpoint.register",
            serde_json::json!({"handle": handle, "name": "worker"}),
        );
        assert_eq!(registered["data"]["registered"], true);
        let unknown = invoke(
            "a2a.message.route",
            serde_json::json!({"handle": handle, "message": {"sender":"ann","recipient":"other","action":"query","payload":null,"message_id":"m1","correlation_id":null,"timestamp":1.0}}),
        );
        assert_eq!(unknown["data"]["status"], "unknown_recipient");
        let routed = invoke(
            "a2a.message.route",
            serde_json::json!({"handle": handle, "message": {"sender":"ann","recipient":"worker","action":"query","payload":null,"message_id":"m1","correlation_id":null,"timestamp":1.0}}),
        );
        assert_eq!(routed["data"]["status"], "dispatched");
        let history = invoke("a2a.history", serde_json::json!({"handle": handle}));
        assert_eq!(history["data"]["messages"].as_array().unwrap().len(), 1);

        let removed = invoke(
            "a2a.endpoint.unregister",
            serde_json::json!({"handle": handle, "name": "worker"}),
        );
        assert_eq!(removed["data"]["removed"], true);
        let _ = invoke("handle.close", serde_json::json!({"handle": handle}));
    }
}

#[cfg(test)]
mod bounded_mailbox_limit_validation_tests {
    use super::ish_invoke_json;
    use serde_json::{json, Value};

    fn invoke(args: Value) -> Value {
        serde_json::from_str(&ish_invoke_json("events.mailbox.create", &args.to_string()))
            .expect("FFI returns a JSON envelope")
    }

    #[test]
    fn bounded_mailbox_rejects_invalid_limits_and_preserves_defaults_and_zero() {
        for field in [
            "max_queue_messages",
            "max_queue_bytes",
            "max_message_bytes",
            "max_tenant_backlog_bytes",
        ] {
            for value in [json!(-1), json!("bad"), json!(1.5)] {
                let response = invoke(json!({field: value}));
                assert_eq!(response["ok"], false, "{field} accepted {value}");
                assert_eq!(
                    response["error"],
                    format!("{field} must be a non-negative integer in range")
                );
            }

            let zero = invoke(json!({field: 0}));
            assert_eq!(zero["ok"], true, "{field} rejected zero");
            let handle = zero["data"]["handle"].as_str().unwrap();
            let _ = ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
        }

        let omitted = invoke(json!({}));
        assert_eq!(omitted["ok"], true);
        let handle = omitted["data"]["handle"].as_str().unwrap();
        let _ = ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
    }
}

#[cfg(test)]
mod otel_exporter_lifecycle_tests {
    use super::{global_registry, ish_invoke_json};
    use serde_json::{json, Value};

    #[test]
    fn exporter_bounds_in_flight_work_and_close_cancels_handle() {
        let created: Value = serde_json::from_str(&ish_invoke_json(
            "otel.exporter.create",
            r#"{"endpoint":"http://127.0.0.1:1/v1/traces"}"#,
        ))
        .expect("create returns an envelope");
        assert_eq!(created["ok"], true);
        let handle = created["data"]["handle"].as_str().unwrap();
        let exporter = global_registry()
            .otel_exporters
            .get(handle)
            .unwrap()
            .clone();
        let (semaphore, cancellation) = {
            let exporter = exporter.lock();
            (exporter.in_flight.clone(), exporter.cancellation.clone())
        };

        let permits = (0..super::handles::MAX_OTEL_EXPORTS_IN_FLIGHT)
            .map(|_| semaphore.clone().try_acquire_owned().unwrap())
            .collect::<Vec<_>>();
        assert!(semaphore.clone().try_acquire_owned().is_err());
        let saturated: Value = serde_json::from_str(&ish_invoke_json(
            "otel.exporter.on_lifecycle",
            &json!({
                "handle": handle,
                "request": {
                    "event": "after_model",
                    "context": {
                        "trace_id": "trace-test", "span_id": "span-test",
                        "entity_type": "model", "entity_name": "fixture-model",
                        "duration_ms": 1.0, "input_payload": "request", "output_payload": "response"
                    }
                }
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(saturated["ok"], true);
        assert_eq!(saturated["data"]["recorded"], false);

        let closed: Value = serde_json::from_str(&ish_invoke_json(
            "handle.close",
            &json!({"handle": handle}).to_string(),
        ))
        .unwrap();
        assert_eq!(closed["data"]["closed"], true);
        assert!(cancellation.is_cancelled());
        assert!(!global_registry().otel_exporters.contains_key(handle));
        drop(permits);
    }

    #[test]
    fn an_exporter_in_memory_keeps_the_newest_spans_and_counts_the_dropped() {
        let invoke = |op: &str, args: Value| -> Value {
            let answer: Value =
                serde_json::from_str(&ish_invoke_json(op, &args.to_string())).unwrap();
            assert_eq!(answer["ok"], true, "{answer}");
            answer["data"].clone()
        };
        let created = invoke("otel.exporter.create", json!({"export_to_memory": true}));
        let handle = created["handle"].clone();
        for number in 0..4099 {
            let context = json!({"trace_id": "trace-test", "span_id": "span-test",
                "entity_type": "tool", "entity_name": format!("tool-{number}")});
            invoke(
                "otel.exporter.on_lifecycle",
                json!({"handle": handle, "request": {"event": "after_tool", "context": context}}),
            );
        }
        let answer = invoke("otel.exporter.spans", json!({"handle": handle}));
        let spans = answer["spans"].as_array().unwrap();
        assert_eq!(spans.len(), 4096);
        assert_eq!(answer["dropped"], 3);
        assert_eq!(spans[0]["name"], "tool:tool-3");
        assert_eq!(spans[4095]["name"], "tool:tool-4098");
        invoke("handle.close", json!({"handle": handle}));
    }
}

#[cfg(test)]
mod subagent_task_schema_format_tests {
    use super::ish_invoke_json;
    use serde_json::{json, Value};

    #[test]
    fn host_task_prompt_and_unknown_error_are_rust_owned() {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "subagent.task.schema",
            &json!({"subagents":{"reviewer":"Reviews code","explorer":"Finds files"},
                "include_description":true,"unknown_name":"missing"})
            .to_string(),
        ))
        .expect("valid response");
        assert_eq!(response["ok"], true);
        assert_eq!(response["data"]["description"],
            "Delegate a task to a specialized autonomous subagent ('explorer', 'reviewer'). Provide subagent_name and prompt.");
        assert_eq!(
            response["data"]["unknown_message"],
            "Error: Unknown subagent 'missing'. Available: explorer, reviewer"
        );
    }

    #[test]
    fn host_task_descriptor_flags_and_duplicate_validation_are_rust_owned() {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "subagent.task.schema",
            &json!({
                "host_subagents": [
                    {"name":"reviewer", "description":"Reviews code", "return_direct":true},
                    {"name":"explorer", "description":"Finds files", "requires_approval":true}
                ],
                "include_description":true
            })
            .to_string(),
        ))
        .expect("valid response");
        assert_eq!(response["ok"], true);
        assert_eq!(response["data"]["tool"]["name"], "task");
        assert_eq!(response["data"]["tool"]["return_direct"], false);
        assert_eq!(response["data"]["tool"]["requires_approval"], true);

        let duplicate: Value = serde_json::from_str(&ish_invoke_json(
            "subagent.task.schema",
            r#"{"host_subagents":[{"name":"reviewer"},{"name":"reviewer"}]}"#,
        ))
        .expect("valid error envelope");
        assert_eq!(duplicate["ok"], false);
        assert!(duplicate["error"]
            .as_str()
            .unwrap()
            .contains("host subagent names must be unique"));

        let blank = ish_invoke_json(
            "subagent.task.schema",
            r#"{"host_subagents":[{"name":"   "}]}"#,
        );
        let blank: Value = serde_json::from_str(&blank).expect("valid error envelope");
        assert_eq!(blank["ok"], false);
        assert!(blank["error"].as_str().unwrap().contains("non-empty name"));
    }
}

#[cfg(test)]
mod webhook_url_validation_tests {
    use super::ish_invoke_json;
    use super::webhook::timeout_seconds as normalize_webhook_timeout_seconds;
    use serde_json::{json, Value};

    #[test]
    fn webhook_rejects_invalid_or_non_http_urls_before_acceptance() {
        for url in [
            "not a url",
            "file:///tmp/webhook.json",
            "ftp://example.test/hook",
        ] {
            let result: Value = serde_json::from_str(&ish_invoke_json(
                "server.notify_webhook",
                &json!({"url": url}).to_string(),
            ))
            .expect("operation returns an envelope");
            assert_eq!(result["ok"], false, "URL unexpectedly accepted: {url}");
            assert!(result["error"].as_str().is_some());
        }
    }

    #[test]
    fn webhook_rejects_private_and_mapped_targets_before_acceptance() {
        for url in [
            "http://127.0.0.1:8080/hook",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:127.0.0.1]:8080/hook",
        ] {
            let request = json!({
                "url": url,
                "snapshot_id": "snapshot-test",
                "reason": "needs approval",
                "action": {"tool":"write_file"}
            });
            let result: Value = serde_json::from_str(&ish_invoke_json(
                "server.notify_webhook",
                &request.to_string(),
            ))
            .expect("operation returns an envelope");
            assert_eq!(result["ok"], false, "private URL accepted: {url}");
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("non-public address"),
                "{url}: {result}"
            );
        }
    }

    #[test]
    fn webhook_private_host_override_is_internal_and_explicit() {
        let request = json!({
            "url": "http://127.0.0.1:1/hook",
            "allow_private_hosts": true,
            "snapshot_id": "snapshot-test",
            "reason": "needs approval",
            "action": {"tool":"write_file"}
        });
        let result: Value = serde_json::from_str(&ish_invoke_json(
            "server.notify_webhook",
            &request.to_string(),
        ))
        .expect("operation returns an envelope");
        assert_eq!(result["ok"], true, "{}", result);
        assert_eq!(result["data"]["accepted"], true);
    }

    #[test]
    fn webhook_redirect_validator_rejects_private_302_location() {
        let source = reqwest::Url::parse("https://example.com/hook").unwrap();
        let result = super::ssrf::validate_redirect(
            &source,
            reqwest::StatusCode::FOUND,
            "http://127.0.0.1:8080/internal",
            false,
        );
        assert!(result.unwrap_err().contains("non-public address"));
    }

    #[test]
    fn webhook_timeout_default_and_bounds_are_rust_owned() {
        assert_eq!(normalize_webhook_timeout_seconds(None).unwrap(), 5.0);
        assert_eq!(normalize_webhook_timeout_seconds(Some(-1.0)).unwrap(), 0.1);
        assert_eq!(normalize_webhook_timeout_seconds(Some(0.05)).unwrap(), 0.1);
        assert_eq!(normalize_webhook_timeout_seconds(Some(30.0)).unwrap(), 30.0);
        assert_eq!(normalize_webhook_timeout_seconds(Some(35.0)).unwrap(), 30.0);
        assert!(normalize_webhook_timeout_seconds(Some(f64::NAN)).is_err());
    }
}

#[cfg(test)]
mod server_timeout_normalization_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    fn normalized(payload: &str) -> Value {
        let envelope: Value =
            serde_json::from_str(&ish_invoke_json("server.validate_bind", payload))
                .expect("valid JSON envelope");
        assert_eq!(envelope["ok"], true, "{envelope}");
        envelope["data"]["request_timeout_seconds"].clone()
    }

    #[test]
    fn request_timeout_default_and_lower_bound_are_rust_owned() {
        assert_eq!(normalized(r#"{}"#), 15.0);
        assert_eq!(normalized(r#"{"request_timeout_seconds":-5.0}"#), 0.1);
        assert_eq!(normalized(r#"{"request_timeout_seconds":0.05}"#), 0.1);
        assert_eq!(normalized(r#"{"request_timeout_seconds":1.25}"#), 1.25);
    }

    #[test]
    fn request_timeout_rejects_non_finite_values() {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "server.validate_bind",
            r#"{"request_timeout_seconds":"NaN"}"#,
        ))
        .expect("valid JSON envelope");
        assert_eq!(response["ok"], false);
        assert!(response["error"]
            .as_str()
            .unwrap()
            .contains("finite number"));
    }
}

#[cfg(test)]
mod model_provider_alias_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    #[test]
    fn max_tokens_is_not_an_alias_of_max_output_tokens() {
        let response: Value = serde_json::from_str(&super::ish_invoke_json_from_host(
            "model.provider.normalize",
            r#"{"provider":"openai_chat","model":"gpt-test","max_tokens":123,"max_output_tokens":200}"#,
        ))
        .unwrap();
        assert_eq!(response["code"], "invalid_argument", "{response}");
        let said = response["error"].as_str().unwrap();
        assert!(said.contains("unknown option 'max_tokens'"), "{response}");
    }

    #[test]
    fn non_boolean_provider_flags_are_invalid_type() {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "model.provider.normalize",
            r#"{"provider":"openai_chat","store":"yes"}"#,
        ))
        .unwrap();
        assert_eq!(response["error"], "TypeError: store must be a boolean");
        assert_eq!(response["code"], "invalid_type");
        assert_eq!(response["details"]["message"], "store must be a boolean");
    }
}

#[cfg(test)]
mod host_error_code_tests {
    use super::ish_invoke_json;
    use serde_json::Value;

    fn call(op: &str, payload: String) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &payload)).unwrap()
    }

    fn create(op: &str, payload: &str) -> String {
        call(op, payload.to_string())["data"]["handle"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn unknown_mcp_handles_and_sandbox_escapes_carry_stable_codes() {
        let mcp = call(
            "mcp.transport.call",
            r#"{"handle":"mcp_missing","action":"list_tools"}"#.to_string(),
        );
        assert_eq!(mcp["code"], "missing_handle", "{mcp}");
        let root = tempfile::tempdir().unwrap();
        let sandbox = create(
            "sandbox.create",
            &serde_json::json!({"root_dir": root.path()}).to_string(),
        );
        let escape = call(
            "sandbox.read_file",
            serde_json::json!({"handle": sandbox, "path": "../outside.txt"}).to_string(),
        );
        assert_eq!(escape["code"], "permission_denied", "{escape}");
    }

    #[test]
    fn absent_values_and_missing_files_carry_stable_codes() {
        let blobs = create("data.blob.create", "{}");
        let missing = call(
            "data.blob.get",
            format!(r#"{{"handle":"{blobs}","reference":"nope"}}"#),
        );
        assert_eq!(missing["error"], "Blob reference not found");
        assert_eq!(missing["code"], "blob_not_found");

        let context = create("context.create", "{}");
        for op in ["context.read_formatted", "context.search_formatted"] {
            let response = call(
                op,
                format!(r#"{{"handle":"{context}","key":"gone","query":"x"}}"#),
            );
            assert_eq!(response["error"], "Key 'gone' not found in context store");
            assert_eq!(response["code"], "context_key_not_found");
            assert_eq!(response["details"]["message"], "Key 'gone' not found.");
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().replace('\\', "/");
        let file = call(
            "context.file.read",
            format!(r#"{{"storage_dir":"{root}","filename":"absent.txt"}}"#),
        );
        assert_eq!(file["error"], "Artifact 'absent.txt' not found.");
        assert_eq!(file["code"], "file_not_found");
        assert_eq!(file["details"]["message"], file["error"]);

        std::fs::create_dir_all(dir.path().join("skill/references")).unwrap();
        let skill = format!("{root}/skill");
        let reference = call(
            "skills.read_reference",
            format!(r#"{{"skill_dir":"{skill}","skill_name":"skill","relative_path":"none.md"}}"#),
        );
        assert_eq!(
            reference["error"],
            "Skill file 'none.md' not found in skill 'skill'."
        );
        assert_eq!(reference["code"], "file_not_found");
        assert_eq!(reference["details"]["message"], reference["error"]);
        let escape = call(
            "skills.read_reference",
            format!(
                r#"{{"skill_dir":"{skill}","skill_name":"skill","relative_path":"../../outside.md"}}"#
            ),
        );
        assert_eq!(escape["code"], "permission_denied");
        assert_eq!(
            escape["error"],
            "Access denied: '../../outside.md' outside skill directory."
        );
        assert_eq!(escape["details"]["message"], escape["error"]);

        let mailbox = call(
            "events.mailbox.create",
            format!(r#"{{"path":"{root}/m.db","max_queue_messages":-1}}"#),
        );
        assert_eq!(
            mailbox["error"],
            "max_queue_messages must be a non-negative integer in range"
        );
        assert_eq!(mailbox["code"], "invalid_argument");
    }
}

#[cfg(test)]
mod runner_execution_option_validation_tests {
    use super::validate_runner_execution_options;
    use serde_json::{json, Value};

    #[test]
    fn accepts_missing_controls_and_valid_values() {
        assert!(validate_runner_execution_options(&Value::Null, None).is_ok());
        assert!(validate_runner_execution_options(&json!(0), Some(0.01)).is_ok());
        assert!(validate_runner_execution_options(&json!(-2), Some(120.0)).is_ok());
    }

    #[test]
    fn rejects_invalid_worker_id_and_timeout_values() {
        assert_eq!(
            validate_runner_execution_options(&json!(true), None).unwrap_err(),
            super::invalid_type("worker_id must be an integer")
        );
        assert_eq!(
            validate_runner_execution_options(&json!(1.5), None).unwrap_err(),
            super::invalid_type("worker_id must be an integer")
        );
        for timeout in [Some(0.0), Some(-1.0), Some(f64::NAN), Some(f64::INFINITY)] {
            assert_eq!(
                validate_runner_execution_options(&Value::Null, timeout).unwrap_err(),
                crate::ffi::invalid_argument("timeout must be a positive finite number")
            );
        }
    }
}

#[cfg(test)]
mod otel_exporter_timeout_tests {
    use super::otel_exporter_timeout_seconds;
    use serde_json::json;

    #[test]
    fn normalizes_milliseconds_in_rust() {
        assert_eq!(
            otel_exporter_timeout_seconds(&json!({"export_timeout_ms": 2500})),
            2.5
        );
        assert_eq!(otel_exporter_timeout_seconds(&json!({})), 5.0);
        assert_eq!(
            otel_exporter_timeout_seconds(&json!({"export_timeout_ms": 0})),
            5.0
        );
        assert_eq!(
            otel_exporter_timeout_seconds(&json!({"export_timeout_ms": 900_000})),
            300.0
        );
    }
}

#[cfg(test)]
mod host_subagent_run_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::time::Duration;

    type ToolHandler = Box<dyn Fn(&str, &Value) -> (i32, String) + Send + Sync>;

    /// Scripted model and recording tool callback shared through `user_data`.
    struct Harness {
        script: ParkingMutex<VecDeque<Value>>,
        model_requests: ParkingMutex<Vec<Value>>,
        tool_calls: ParkingMutex<Vec<(String, Value)>>,
        tool_handler: ToolHandler,
    }

    impl Harness {
        fn new(script: Vec<Value>, tool_handler: ToolHandler) -> Self {
            Self {
                script: ParkingMutex::new(script.into()),
                model_requests: ParkingMutex::new(Vec::new()),
                tool_calls: ParkingMutex::new(Vec::new()),
                tool_handler,
            }
        }

        fn run(&self, request: &Value) -> Result<Value, String> {
            let user_data = self as *const Harness as usize;
            run_agent(
                request,
                global_registry(),
                None,
                None,
                None,
                Some((tool_callback, release_text, user_data)),
                None,
                Some((model_callback, release_text, user_data)),
                HostRunExtras::default(),
            )
        }

        /// Content of the tool messages the model saw in its last request.
        fn last_tool_messages(&self) -> Vec<String> {
            self.model_requests
                .lock()
                .last()
                .and_then(|request| request["messages"].as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter(|message| message["role"] == "tool")
                .map(|message| content_text(&message["content"]))
                .collect()
        }
    }

    /// The text of a message's content parts, joined.
    fn content_text(content: &Value) -> String {
        content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect()
    }

    unsafe extern "C" fn model_callback(
        request: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let harness = &*(user_data as *const Harness);
        let request: Value =
            serde_json::from_str(&CStr::from_ptr(request).to_string_lossy()).unwrap();
        harness.model_requests.lock().push(request);
        let response = harness
            .script
            .lock()
            .pop_front()
            .unwrap_or_else(|| json!({"content": "script exhausted"}));
        *result = CString::new(response.to_string()).unwrap().into_raw();
        0
    }

    unsafe extern "C" fn tool_callback(
        name: *const c_char,
        arguments: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let harness = &*(user_data as *const Harness);
        let name = CStr::from_ptr(name).to_string_lossy().into_owned();
        let arguments: Value =
            serde_json::from_str(&CStr::from_ptr(arguments).to_string_lossy()).unwrap();
        harness
            .tool_calls
            .lock()
            .push((name.clone(), arguments.clone()));
        let (status, text) = (harness.tool_handler)(&name, &arguments);
        // A completed tool result is the JSON of its value; a failure report is sent as is.
        let text = if status == 0 {
            json!(text).to_string()
        } else {
            text
        };
        *result = CString::new(text).unwrap().into_raw();
        status
    }

    unsafe extern "C" fn release_text(result: *const c_char, _user_data: *mut c_void) {
        drop(CString::from_raw(result as *mut c_char));
    }

    #[test]
    fn a_host_models_timeout_option_is_not_read_for_a_rust_served_subagent() {
        let harness = Harness::new(
            vec![json!({"content": "done"})],
            Box::new(|_, _| (0, String::new())),
        );
        // (read as seconds, it would be refused when the sub-agent's model is made)
        let out = harness.run(&json!({
            "user_prompt": "p",
            "model_config": {"timeout": -1},
            "subagents": [{"name": "c", "model": {"name": "m"}}],
        }));
        assert_eq!(out.unwrap()["content"], "done");
    }

    fn task_call(arguments: Value) -> Value {
        json!({"tool_calls": [{"id": "call_1", "name": "task", "arguments": arguments}]})
    }

    /// Host subagent arguments without `delegation.usage_scope`, which must be present.
    fn without_usage_scope(arguments: &Value) -> Value {
        let mut arguments = arguments.clone();
        let scope = arguments["delegation"]
            .as_object_mut()
            .and_then(|delegation| delegation.remove("usage_scope"));
        assert!(
            scope.is_some_and(|id| id.as_str().is_some_and(|id| id.starts_with("us_"))),
            "{arguments}"
        );
        arguments
    }

    fn reviewer(return_direct: bool) -> Value {
        json!({
            "name": "reviewer",
            "description": "Reviews an API",
            "return_direct": return_direct,
            "requires_approval": false
        })
    }

    #[test]
    fn host_subagent_receives_normalised_arguments_under_the_reserved_name() {
        let harness = Harness::new(
            vec![task_call(json!({
                "subagent_type": "reviewer",
                "description": "Inspect the shared API.",
                "context": "ticket T-42",
                "extra": "legacy variadic field"
            }))],
            Box::new(|_, _| (0, "host-child-result".into())),
        );
        let result = harness
            .run(&json!({
                "user_prompt": "Inspect the shared API.",
                "host_subagents": [reviewer(true)],
                "registered_tools": []
            }))
            .unwrap();
        assert_eq!(result["content"], "host-child-result");
        assert_eq!(harness.model_requests.lock().len(), 1);
        let model_request = harness.model_requests.lock()[0].clone();
        let tools = model_request["tools"].to_string();
        assert!(tools.contains("\"task\""), "tools={tools}");
        assert!(
            !tools.contains(HOST_SUBAGENT_CALLBACK_NAME),
            "tools={tools}"
        );
        assert!(content_text(&model_request["messages"][0]["content"])
            .contains("- `reviewer`: Reviews an API"));
        // The delegating run's usage scope is an opaque id (usage_scope_tests covers it).
        let calls: Vec<(String, Value)> = harness
            .tool_calls
            .lock()
            .iter()
            .map(|(name, arguments)| (name.clone(), without_usage_scope(arguments)))
            .collect();
        assert_eq!(
            calls,
            vec![(
                "__ish_host_subagent".to_string(),
                json!({
                    "subagent_name": "reviewer",
                    "prompt": "Inspect the shared API.",
                    "context": "ticket T-42",
                    "prepared_prompt": "Inspect the shared API.",
                    "source_data": {},
                    "delegation": {"depth": 1, "max_depth": 3, "chain": ["agent"]}
                })
            )]
        );
    }

    #[test]
    fn unknown_host_subagent_is_answered_by_rust_without_calling_the_host() {
        let harness = Harness::new(
            vec![
                task_call(json!({"subagent_name": "missing", "prompt": "x"})),
                json!({"content": "recovered"}),
            ],
            Box::new(|_, _| (0, "must not run".into())),
        );
        let result = harness
            .run(&json!({
                "user_prompt": "Inspect the shared API.",
                "host_subagents": [reviewer(false), {"name": "auditor"}]
            }))
            .unwrap();
        assert_eq!(result["content"], "recovered");
        assert!(harness.tool_calls.lock().is_empty());
        assert_eq!(
            harness.last_tool_messages(),
            vec!["Error: Unknown subagent 'missing'. Available: reviewer, auditor"]
        );
    }

    #[test]
    fn nested_host_run_is_refused_by_the_forwarded_delegation() {
        // The host child `reviewer` starts a nested run with its own
        // max_depth=1 and forwards the delegation it received.
        let nested_error = Arc::new(ParkingMutex::new(None::<Value>));
        let seen = Arc::clone(&nested_error);
        let harness = Harness::new(
            vec![
                task_call(json!({"subagent_name": "reviewer", "prompt": "Inspect"})),
                json!({"content": "outer done"}),
            ],
            Box::new(move |name, arguments| {
                assert_eq!(name, HOST_SUBAGENT_CALLBACK_NAME);
                let envelope: Value = serde_json::from_str(&ish_invoke_json(
                    "agent.run",
                    &json!({
                        "name": "reviewer",
                        "user_prompt": arguments["prepared_prompt"],
                        "max_depth": 1,
                        "delegation": arguments["delegation"],
                        "host_subagents": [{"name": "auditor"}]
                    })
                    .to_string(),
                ))
                .unwrap();
                *seen.lock() = Some(envelope.clone());
                (1, envelope["error"].as_str().unwrap_or("").to_string())
            }),
        );
        let result = harness
            .run(&json!({"user_prompt": "Inspect", "host_subagents": [reviewer(false)]}))
            .unwrap();
        assert_eq!(result["content"], "outer done");
        // Only the outer run reached the model: the nested run failed first.
        assert_eq!(harness.model_requests.lock().len(), 2);
        assert_eq!(
            nested_error.lock().clone().unwrap(),
            json!({
                "ok": false,
                "error": "Subagent recursion depth 2 exceeded max_depth=1. Delegation chain: agent -> reviewer",
                "code": "subagent_depth_exceeded",
                "details": {"depth": 2, "max_depth": 1, "chain": ["agent", "reviewer"]}
            })
        );
        let tool_messages = harness.last_tool_messages();
        assert_eq!(tool_messages.len(), 1);
        assert!(
            tool_messages[0].contains("Subagent recursion depth 2 exceeded max_depth=1"),
            "{tool_messages:?}"
        );
    }

    #[test]
    fn nested_run_uses_its_own_max_depth_and_detects_cycles() {
        let run = |payload: Value| -> Value {
            serde_json::from_str(&ish_invoke_json("agent.run", &payload.to_string())).unwrap()
        };
        // The forwarded limit applies when the nested run states none.
        let inherited = run(json!({
            "name": "reviewer",
            "delegation": {"depth": 1, "max_depth": 1, "chain": ["agent"]}
        }));
        assert_eq!(inherited["code"], "subagent_depth_exceeded");
        let cycle = run(json!({
            "name": "agent",
            "delegation": {"depth": 2, "max_depth": 5, "chain": ["agent", "reviewer"]}
        }));
        assert_eq!(cycle["code"], "subagent_cycle");
        assert_eq!(
            cycle["error"],
            "Circular subagent delegation detected: agent -> reviewer"
        );
        assert_eq!(
            cycle["details"],
            json!({"depth": 3, "max_depth": 5, "chain": ["agent", "reviewer"], "target_agent": "agent"})
        );

        // An admitted nested run hands its own extended state to its children.
        let harness = Harness::new(
            vec![task_call(
                json!({"subagent_name": "auditor", "prompt": "Audit"}),
            )],
            Box::new(|_, _| (0, "audited".into())),
        );
        harness
            .run(&json!({
                "name": "reviewer",
                "user_prompt": "Audit",
                "max_depth": 4,
                "delegation": {"depth": 1, "max_depth": 1, "chain": ["agent"]},
                "host_subagents": [{"name": "auditor", "return_direct": true}]
            }))
            .unwrap();
        assert_eq!(
            without_usage_scope(&harness.tool_calls.lock()[0].1)["delegation"],
            json!({"depth": 2, "max_depth": 4, "chain": ["agent", "reviewer"]})
        );
    }

    #[test]
    fn host_subagent_named_like_a_running_agent_is_a_cycle() {
        let harness = Harness::new(
            vec![
                task_call(json!({"subagent_name": "agent", "prompt": "loop"})),
                json!({"content": "stopped"}),
            ],
            Box::new(|_, _| (0, "must not run".into())),
        );
        let error = harness
            .run(&json!({"user_prompt": "go", "host_subagents": [{"name": "agent"}]}))
            .unwrap_err();
        assert!(harness.tool_calls.lock().is_empty());
        let envelope = super::agent_run_error_envelope(error);
        assert_eq!(envelope["code"], "subagent_cycle", "{envelope}");
        assert_eq!(
            envelope["error"], "Circular subagent delegation detected: agent",
            "{envelope}"
        );
    }

    #[test]
    fn unregistered_tool_fails_before_the_first_model_call() {
        let harness = Harness::new(Vec::new(), Box::new(|_, _| (0, "unused".into())));
        let error = harness
            .run(&json!({
                "user_prompt": "go",
                "tools": [{"name": "known"}, {"name": "lookup"}],
                "registered_tools": ["known"]
            }))
            .unwrap_err();
        assert_eq!(error, "no callback registered for tool 'lookup'");
        assert!(harness.model_requests.lock().is_empty());
        assert_eq!(
            harness
                .run(&json!({"tools": [{"name": "lookup"}], "registered_tools": "lookup"}))
                .unwrap_err(),
            crate::ffi::invalid_type("registered_tools must be an array of strings")
        );
    }

    #[test]
    fn empty_host_failure_reports_the_missing_callback_text_only_with_registered_tools() {
        let run = |registered: Value| {
            let harness = Harness::new(
                vec![
                    json!({"tool_calls": [{"id": "call_1", "name": "lookup", "arguments": {}}]}),
                    json!({"content": "done"}),
                ],
                Box::new(|_, _| (1, String::new())),
            );
            let mut request = json!({"user_prompt": "go", "tools": [{"name": "lookup"}]});
            if !registered.is_null() {
                request["registered_tools"] = registered;
            }
            harness.run(&request).unwrap();
            harness.last_tool_messages().join("\n")
        };
        assert!(run(json!(["lookup"])).contains("no callback registered for tool 'lookup'"));
        assert!(!run(Value::Null).contains("no callback registered"));
    }

    #[test]
    fn tool_errors_report_by_default_and_raise_names_the_failed_callback() {
        // `lookup` fails for "bad"; the call is unfolded over ["bad", "good"] and run alone.
        let run = |tool_errors: Value, arguments: Value| {
            let ids = Arc::new(ParkingMutex::new(Vec::new()));
            let seen = ids.clone();
            let harness = Harness::new(
                vec![
                    json!({"tool_calls": [{"id": "call_1", "name": "lookup", "arguments": arguments}]}),
                    json!({"content": "done"}),
                ],
                Box::new(move |_, args| {
                    if args["value"] == "bad" {
                        seen.lock().push(c_api::ish_ffi_callback_failure_id());
                        (1, "ValueError: cannot process bad value".into())
                    } else {
                        (0, format!("processed {}", args["value"]))
                    }
                }),
            );
            let mut request = json!({"user_prompt": "go", "tools": [{
                "name": "lookup", "unfoldable": true,
                "parameters": {"type": "object", "properties": {"value": {"type": "string"}}}
            }]});
            if !tool_errors.is_null() {
                request["tool_errors"] = tool_errors;
            }
            let outcome = harness.run(&request);
            let ids = ids.lock().clone();
            (outcome, harness.last_tool_messages().join("\n"), ids)
        };
        for arguments in [json!({"value": "bad"}), json!({"value": ["bad", "good"]})] {
            for mode in [Value::Null, json!("report")] {
                let (outcome, messages, _) = run(mode, arguments.clone());
                assert_eq!(outcome.unwrap()["content"], "done");
                assert!(messages.contains("cannot process bad value"), "{messages}");
            }
            let (outcome, _, ids) = run(json!("raise"), arguments.clone());
            let envelope = error_envelope(outcome.unwrap_err());
            assert_eq!(envelope["code"], "host_callback_failed", "{envelope}");
            assert_eq!(envelope["details"]["callback_id"], ids[0], "{envelope}");
            assert_eq!(envelope["details"]["callback_kind"], "tool", "{envelope}");
            assert_eq!(
                envelope["error"],
                "Error executing tool 'lookup': ValueError: cannot process bad value",
                "{envelope}"
            );
        }
        assert_eq!(
            run(json!("ignore"), json!({"value": "bad"})).0.unwrap_err(),
            crate::ffi::invalid_argument("tool_errors must be \"report\" or \"raise\"")
        );
    }

    fn one_tool_call_script() -> Vec<Value> {
        vec![
            json!({"tool_calls": [{"id": "call_1", "name": "failing_lookup", "arguments": {}}]}),
            json!({"content": "done"}),
        ]
    }

    #[test]
    fn a_reported_host_tool_failure_is_the_exact_model_text_and_approval_ends_the_run() {
        let request = json!({"user_prompt": "go", "tools": [{"name": "failing_lookup"}]});
        let harness = Harness::new(
            one_tool_call_script(),
            Box::new(|_, _| {
                (
                    1,
                    r#"{"type":"ValueError","message":"conformance tool failure"}"#.into(),
                )
            }),
        );
        assert_eq!(harness.run(&request).unwrap()["content"], "done");
        assert_eq!(
            harness.last_tool_messages(),
            ["Error executing tool 'failing_lookup': conformance tool failure"]
        );
        let ids = Arc::new(ParkingMutex::new(Vec::new()));
        let seen = ids.clone();
        let harness = Harness::new(
            one_tool_call_script(),
            Box::new(move |_, _| {
                seen.lock().push(c_api::ish_ffi_callback_failure_id());
                (
                    1,
                    json!({"type": "ApprovalRequiredError", "message": "Approval required: needs sign-off",
                           "code": "approval_required", "details": {"reason": "needs sign-off"}})
                    .to_string(),
                )
            }),
        );
        let envelope = error_envelope(harness.run(&request).unwrap_err());
        assert_eq!(envelope["code"], "approval_required", "{envelope}");
        assert_eq!(envelope["error"], "Approval required: needs sign-off");
        assert_eq!(envelope["details"]["reason"], "needs sign-off");
        assert_eq!(envelope["details"]["callback_id"], ids.lock()[0]);
        assert_eq!(envelope["details"]["callback_name"], "failing_lookup");
        // The model never saw the approval as a tool result.
        assert_eq!(harness.model_requests.lock().len(), 1);
    }

    fn run_v3(
        request: &Value,
        harness: &Harness,
        token: Option<*const IshCancellationToken>,
    ) -> Value {
        let payload = CString::new(request.to_string()).unwrap();
        let user_data = harness as *const Harness as *mut c_void;
        let response = unsafe {
            match token {
                Some(token) => c_api::ish_ffi_agent_run_callbacks_v3_cancelable(
                    payload.as_ptr(),
                    None,
                    None,
                    None,
                    Some(tool_callback),
                    Some(release_text),
                    None,
                    None,
                    Some(model_callback),
                    Some(release_text),
                    user_data,
                    token,
                ),
                None => c_api::ish_ffi_agent_run_callbacks_v3(
                    payload.as_ptr(),
                    None,
                    None,
                    None,
                    Some(tool_callback),
                    Some(release_text),
                    None,
                    None,
                    Some(model_callback),
                    Some(release_text),
                    user_data,
                ),
            }
        };
        let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
        unsafe { c_api::ish_ffi_free(response) };
        serde_json::from_str(&text).unwrap()
    }

    fn invoke(op: &str, payload: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
    }

    /// `agent.run` with a `stream_handle` through the plain operation: a run that panics still ends
    /// its stream (the consumer's pull returns) with the panic's error as its result.
    #[test]
    fn a_streamed_plain_run_that_panics_still_ends_its_stream() {
        let stream = invoke("agent.stream.open", json!({}))["data"]["stream"]
            .as_str()
            .unwrap()
            .to_string();
        let runner = {
            let stream = stream.clone();
            std::thread::spawn(move || {
                std::panic::catch_unwind(AssertUnwindSafe(|| {
                    run_streamed_operation(&stream, |_, _| panic!("the run panicked"))
                }))
            })
        };
        let (pulled_tx, pulled_rx) = std::sync::mpsc::channel();
        {
            let stream = stream.clone();
            std::thread::spawn(move || {
                let _ = pulled_tx.send(invoke(
                    "agent.stream.advance",
                    crate::ffi::stream::behind(stream.clone()),
                ));
            });
        }
        let pulled = pulled_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the stream of a run that panicked never ended");
        assert_eq!(pulled["ok"], true, "{pulled}");
        assert_eq!(pulled["data"]["event"], Value::Null, "{pulled}");
        assert!(runner.join().unwrap().is_err(), "the run did not panic");
        let result = invoke("agent.stream.result", json!({"stream": stream}));
        assert_eq!(result["ok"], false, "{result}");
        assert!(
            result["error"].as_str().unwrap_or("").contains("panicked"),
            "{result}"
        );
        invoke("handle.close", json!({"handle": stream}));
    }

    #[test]
    fn releasing_a_stream_handle_cancels_the_run_it_streams() {
        // Never read: the run waits for the first pull; releasing the handle (what every SDK's
        // close, finalizer or Dispose does) cancels it before it calls the model.
        let harness = Arc::new(Harness::new(
            one_tool_call_script(),
            Box::new(|_, _| (0, "found".into())),
        ));
        let stream = invoke("agent.stream.open", json!({}))["data"]["stream"]
            .as_str()
            .unwrap()
            .to_string();
        let request = json!({"user_prompt": "go", "tools": [{"name": "failing_lookup"}],
                             "stream_handle": stream});
        let runner = {
            let harness = harness.clone();
            let request = request.clone();
            std::thread::spawn(move || run_v3(&request, &harness, None))
        };
        crate::ffi::stream::wait_until_attached(&stream);
        assert_eq!(
            invoke("handle.close", json!({"handle": stream}))["data"]["closed"],
            true
        );
        let outcome = runner.join().unwrap();
        assert_eq!(outcome["data"]["stop_reason"], "cancelled", "{outcome}");
        assert!(
            harness.model_requests.lock().is_empty(),
            "a released stream's run never reached the model"
        );

        // Read once, then abandoned: the run (blocked on the unread rest of its events) is
        // cancelled by the release too.
        let harness = Arc::new(Harness::new(
            one_tool_call_script(),
            Box::new(|_, _| {
                std::thread::sleep(Duration::from_millis(100));
                (0, "slow".into())
            }),
        ));
        let stream = invoke("agent.stream.open", json!({}))["data"]["stream"]
            .as_str()
            .unwrap()
            .to_string();
        let mut request = request;
        request["stream_handle"] = json!(stream);
        let runner = {
            let harness = harness.clone();
            std::thread::spawn(move || run_v3(&request, &harness, None))
        };
        let first = invoke(
            "agent.stream.advance",
            crate::ffi::stream::behind(stream.clone()),
        );
        assert!(first["data"]["event"].is_object(), "{first}");
        invoke("handle.close", json!({"handle": stream}));
        let outcome = runner.join().unwrap();
        // The stream's run ends with a result of stop reason `cancelled`; it does not raise.
        assert_eq!(outcome["data"]["stop_reason"], "cancelled", "{outcome}");
        assert_eq!(
            invoke(
                "agent.stream.advance",
                crate::ffi::stream::behind(stream.clone())
            )["ok"],
            false,
            "the released handle is gone"
        );
    }

    /// A classic run of one mutating host tool, under a token cancelled as soon as the tool has
    /// started (the tool signals it). The tool keeps running for `hold` after it started, then
    /// returns. Answers the outcome, when the run's call returned and when the tool returned (each
    /// as the time since the cancel). Every wait is bounded.
    fn cancel_during_a_mutating_tool(hold: Duration) -> (Value, Duration, Duration) {
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let returned = Arc::new(ParkingMutex::new(None::<std::time::Instant>));
        let tool_returned = returned.clone();
        let started_tx = ParkingMutex::new(started_tx);
        let harness = Arc::new(Harness::new(
            one_tool_call_script(),
            Box::new(move |_, _| {
                let _ = started_tx.lock().send(());
                std::thread::sleep(hold);
                *tool_returned.lock() = Some(std::time::Instant::now());
                (0, "written".into())
            }),
        ));
        let token = c_api::ish_ffi_cancellation_token_new();
        let shared = token as usize;
        let (outcome_tx, outcome_rx) = std::sync::mpsc::channel();
        {
            let harness = harness.clone();
            std::thread::spawn(move || {
                let outcome = run_v3(
                    &json!({"user_prompt": "go", "tools": [{"name": "failing_lookup", "read_only": false}]}),
                    &harness,
                    Some(shared as *const IshCancellationToken),
                );
                let _ = outcome_tx.send((outcome, std::time::Instant::now()));
            });
        }
        started_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the host tool never started");
        unsafe { c_api::ish_ffi_cancellation_token_cancel(token) };
        let cancelled_at = std::time::Instant::now();
        let (outcome, call_returned) = outcome_rx
            .recv_timeout(hold + Duration::from_secs(60))
            .expect("the run never returned");
        unsafe { c_api::ish_ffi_cancellation_token_free(token) };
        let tool_returned = returned
            .lock()
            .expect("the run returned before its tool callback did");
        (
            outcome,
            call_returned.duration_since(cancelled_at),
            tool_returned.saturating_duration_since(cancelled_at),
        )
    }

    /// A tool that has not returned when the grace ends is given up: the run ends cancelled with the
    /// call recorded as abandoned. A classic host's callback and `user_data` are still in use until
    /// the tool returns, so the entry point returns only then (the C ABI's lifetime rule).
    #[test]
    fn a_host_tool_that_never_returns_after_a_cancel_no_longer_holds_the_run() {
        let grace = crate::engine::batch::CANCELLED_CALL_GRACE;
        let (outcome, call_returned, tool_returned) =
            cancel_during_a_mutating_tool(grace + Duration::from_secs(2));
        assert!(
            tool_returned > grace,
            "the tool returned {tool_returned:?} after the cancel"
        );
        assert!(
            call_returned >= tool_returned,
            "the call returned {call_returned:?} after the cancel, before its tool callback returned ({tool_returned:?})"
        );
        assert_eq!(outcome["ok"], true, "{outcome}");
        assert_eq!(outcome["data"]["stop_reason"], "cancelled", "{outcome}");
        // The abandoned call is recorded on the tool call.
        assert!(
            outcome["data"]["history"]
                .to_string()
                .contains("did not return after cancellation"),
            "{outcome}"
        );
    }

    #[test]
    fn a_host_tool_that_returns_within_the_grace_period_is_still_awaited() {
        let (outcome, call_returned, tool_returned) =
            cancel_during_a_mutating_tool(Duration::from_millis(700));
        // The run waited for the tool: it returned after the tool did, well within the grace.
        assert!(
            call_returned >= tool_returned,
            "the run did not wait for the tool: {call_returned:?} < {tool_returned:?}"
        );
        assert!(
            call_returned < crate::engine::batch::CANCELLED_CALL_GRACE,
            "{call_returned:?}"
        );
        assert_eq!(outcome["data"]["stop_reason"], "cancelled", "{outcome}");
        assert!(
            !outcome["data"]["history"]
                .to_string()
                .contains("did not return after cancellation"),
            "{outcome}"
        );
    }

    /// Whether the process `pid` still runs (a zombie, ended but not yet reaped, does not).
    #[cfg(unix)]
    fn process_runs(pid: u32) -> bool {
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .is_ok_and(|out| {
                let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
                !state.is_empty() && !state.starts_with('Z')
            })
    }

    /// Cancelling a run stops its sandbox `bash` call at once: the operation tool runs under the run's
    /// token, so the command is aborted (not waited for, and with no grace: the run did not wait for
    /// a host) and its process ends.
    #[cfg(unix)]
    #[test]
    fn cancelling_a_run_stops_its_sandbox_bash_call_and_the_command() {
        let root =
            std::env::temp_dir().join(format!("ish-core-bashcancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let (_, tools) = sandbox_tool_descriptors(&root, &["bash"]);
        assert_eq!(tools.len(), 1, "{tools:?}");
        let pid_file = root.join("sleep.pid");
        let harness = Arc::new(Harness::new(
            vec![
                json!({"tool_calls": [{"id": "call_1", "name": "bash", "arguments": {
                    "command": "sleep 60 & echo $! > sleep.pid; wait"}}]}),
                json!({"content": "done"}),
            ],
            Box::new(|_, _| (1, "no host tools here".into())),
        ));
        let token = c_api::ish_ffi_cancellation_token_new();
        let shared = token as usize;
        let (outcome_tx, outcome_rx) = std::sync::mpsc::channel();
        {
            let harness = harness.clone();
            std::thread::spawn(move || {
                let outcome = run_v3(
                    &json!({"user_prompt": "go", "tools": tools}),
                    &harness,
                    Some(shared as *const IshCancellationToken),
                );
                let _ = outcome_tx.send(outcome);
            });
        }
        // The command signals that it runs: its sleep's pid is in the file.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the bash command never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(process_runs(pid));
        unsafe { c_api::ish_ffi_cancellation_token_cancel(token) };
        let cancelled_at = std::time::Instant::now();
        let outcome = outcome_rx
            .recv_timeout(Duration::from_secs(90))
            .expect("the cancelled run never returned");
        let took = cancelled_at.elapsed();
        unsafe { c_api::ish_ffi_cancellation_token_free(token) };
        assert!(
            took < Duration::from_secs(5),
            "the run returned {took:?} after the cancel"
        );
        assert_eq!(outcome["ok"], true, "{outcome}");
        assert_eq!(outcome["data"]["stop_reason"], "cancelled", "{outcome}");
        // The command's process is gone (it is ended with the call, not left to run its minute).
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while process_runs(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "the cancelled command's process {pid} still runs"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What a sandbox tool stores of its output is masked in its file with the run's own masker, although
    /// the call runs on another runtime's task.
    #[test]
    fn the_stored_output_of_a_sandbox_tool_is_masked_with_the_runs_secrets() {
        const SECRET: &str = "correct-horse-battery";
        let root = tempfile::tempdir().unwrap();
        let line = format!("found {SECRET} {}\n", "word ".repeat(30));
        // as many matches as a search gives, and more text than a result shows
        std::fs::write(root.path().join("log.txt"), line.repeat(100)).unwrap();
        let (_, tools) = sandbox_tool_descriptors(root.path(), &["grep"]);
        assert_eq!(tools.len(), 1, "{tools:?}");
        let created = json!({"known_secrets": [SECRET]}).to_string();
        let masker: Value =
            serde_json::from_str(&ish_invoke_json("security.masker.create", &created)).unwrap();
        let harness = Harness::new(
            vec![
                json!({"tool_calls": [
                    {"id": "call_1", "name": "grep", "arguments": {"pattern": "found"}}]}),
                json!({"content": "done"}),
            ],
            Box::new(|_, _| (1, "no host tools here".into())),
        );
        let request = json!({"user_prompt": "go", "tools": tools,
            "secret_masker_handle": masker["data"]["handle"]});
        assert_eq!(harness.run(&request).unwrap()["content"], "done");
        let shown = harness.last_tool_messages().remove(0);
        // The marker of what was left out names the file.
        let path = shown
            .split(|c: char| c.is_whitespace() || "\"'`[](),;".contains(c))
            .find(|word| word.trim_end_matches('.').ends_with(".out"))
            .unwrap_or_else(|| panic!("no file is named: {shown}"));
        let stored = std::fs::read_to_string(path.trim_end_matches('.')).unwrap();
        assert!(!stored.contains(SECRET));
        let masked = format!("found {} word", "*".repeat(SECRET.len()));
        assert_eq!(stored.matches(&masked).count(), 100);
    }

    #[test]
    fn more_streams_than_runtime_workers_whose_host_tools_block_at_once_all_finish() {
        let streams = shared_runtime_workers() + 4;
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        for _ in 0..streams {
            let done_tx = done_tx.clone();
            std::thread::spawn(move || {
                let harness = Arc::new(Harness::new(
                    one_tool_call_script(),
                    Box::new(|_, _| {
                        std::thread::sleep(Duration::from_secs(2));
                        (0, "found".into())
                    }),
                ));
                let stream = invoke("agent.stream.open", json!({}))["data"]["stream"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let request = json!({"user_prompt": "go", "tools": [{"name": "failing_lookup"}],
                                     "stream_handle": stream});
                let runner = {
                    let harness = harness.clone();
                    std::thread::spawn(move || run_v3(&request, &harness, None))
                };
                loop {
                    let page = invoke(
                        "agent.stream.advance",
                        crate::ffi::stream::behind(stream.clone()),
                    );
                    if page["ok"] != true || page["data"]["event"].is_null() {
                        break;
                    }
                }
                let outcome = runner.join().unwrap();
                invoke("handle.close", json!({"handle": stream}));
                let _ = done_tx.send(outcome);
            });
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        for _ in 0..streams {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let outcome = done_rx
                .recv_timeout(left)
                .expect("streams whose host tools block starved the shared runtime");
            assert_eq!(outcome["data"]["content"], "done", "{outcome}");
        }
    }

    #[test]
    fn cancelling_a_streamed_run_nobody_reads_ends_it() {
        let harness = Arc::new(Harness::new(
            one_tool_call_script(),
            Box::new(|_, _| (0, "found".into())),
        ));
        let stream = invoke("agent.stream.open", json!({}))["data"]["stream"]
            .as_str()
            .unwrap()
            .to_string();
        let request = json!({"user_prompt": "go", "tools": [{"name": "failing_lookup"}],
                             "stream_handle": stream});
        let token = c_api::ish_ffi_cancellation_token_new();
        let shared = token as usize;
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let runner = {
            let harness = harness.clone();
            std::thread::spawn(move || {
                let outcome = run_v3(
                    &request,
                    &harness,
                    Some(shared as *const IshCancellationToken),
                );
                let _ = done_tx.send(outcome);
            })
        };
        crate::ffi::stream::wait_until_attached(&stream);
        // Never pulled: the run waits for its first pull until the call is cancelled.
        unsafe { c_api::ish_ffi_cancellation_token_cancel(token) };
        let outcome = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("a cancelled stream run nobody reads stayed parked");
        runner.join().unwrap();
        unsafe { c_api::ish_ffi_cancellation_token_free(token) };
        assert_eq!(outcome["data"]["stop_reason"], "cancelled", "{outcome}");
        assert!(harness.model_requests.lock().is_empty());
        // The consumer that comes back later reads what was buffered, then the end and the result.
        let mut last = Value::Null;
        loop {
            let event = invoke(
                "agent.stream.advance",
                crate::ffi::stream::behind(stream.clone()),
            )["data"]["event"]
                .clone();
            if event.is_null() {
                break;
            }
            last = event;
        }
        assert_eq!(last["data"]["stop_reason"], "cancelled", "{last}");
        let result = invoke("agent.stream.result", json!({"stream": stream}));
        assert_eq!(result["data"]["stop_reason"], "cancelled", "{result}");
        invoke("handle.close", json!({"handle": stream}));
    }

    /// An MCP server over HTTP that answers the handshake when `initializes` is set and nothing else: it says which request
    /// it is holding, and holds it until the test ends.
    fn silent_mcp_server(initializes: bool) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for connection in listener.incoming() {
                let Ok(mut connection) = connection else {
                    return;
                };
                let mut request = Vec::new();
                let body = loop {
                    let mut chunk = [0_u8; 4096];
                    let read = connection.read(&mut chunk).unwrap_or(0);
                    if read == 0 {
                        break None;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&request);
                    let body = text.split_once("\r\n\r\n").map(|(_, body)| body);
                    if let Some(value) =
                        body.and_then(|body| serde_json::from_str::<Value>(body).ok())
                    {
                        break Some(value);
                    }
                };
                let Some(body) = body else { continue };
                let method = body["method"].as_str().unwrap_or("").to_owned();
                let answer = match method.as_str() {
                    "server/discover" if initializes => Some((
                        "200 OK",
                        json!({"jsonrpc": "2.0", "id": body["id"],
                               "error": {"code": -32601, "message": "method not found"}})
                        .to_string(),
                    )),
                    "initialize" if initializes => Some((
                        "200 OK",
                        json!({"jsonrpc": "2.0", "id": body["id"], "result": {
                            "protocolVersion": "2025-03-26", "capabilities": {"tools": {}},
                            "serverInfo": {"name": "silent", "version": "1"}}})
                        .to_string(),
                    )),
                    "notifications/initialized" => Some(("202 Accepted", String::new())),
                    _ => None,
                };
                let Some((status, text)) = answer else {
                    let _ = held_tx.send(method);
                    held.push(connection);
                    continue;
                };
                let _ = write!(
                    connection,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        (url, held_rx)
    }

    #[test]
    fn a_cancelled_run_does_not_wait_for_an_mcp_server_that_does_not_answer() {
        for (initializes, held) in [(false, "server/discover"), (true, "tools/list")] {
            let (url, holding) = silent_mcp_server(initializes);
            let request = json!({"user_prompt": "go", "mcp_servers": [url],
                                 "model_config": {"model": "openai:gpt-4o-mini", "api_key": "test", "base_url": "http://127.0.0.1:1"}});
            let request = CString::new(request.to_string()).unwrap();
            let token = c_api::ish_ffi_cancellation_token_new();
            let shared = token as usize;
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let runner = std::thread::spawn(move || {
                // SAFETY: the request and the token outlive the call, which the test joins before it frees the token.
                let answer = unsafe {
                    let response = c_api::ish_ffi_agent_run_cancelable(
                        request.as_ptr(),
                        shared as *const IshCancellationToken,
                    );
                    let text = CStr::from_ptr(response).to_string_lossy().into_owned();
                    c_api::ish_ffi_free(response);
                    text
                };
                let _ = done_tx.send(answer);
            });
            let asked = holding.recv_timeout(Duration::from_secs(10));
            assert_eq!(asked.as_deref(), Ok(held), "{:?}", done_rx.try_recv());
            unsafe { c_api::ish_ffi_cancellation_token_cancel(token) };
            let answer = done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("the cancelled run still waits for `{held}`"));
            runner.join().unwrap();
            unsafe { c_api::ish_ffi_cancellation_token_free(token) };
            assert!(answer.contains("stream_cancelled"), "{held}: {answer}");
        }
    }

    #[test]
    fn a_streamed_run_keeps_the_handles_it_names_after_their_release() {
        let harness = Arc::new(Harness::new(
            one_tool_call_script(),
            Box::new(|_, _| (0, "found".into())),
        ));
        let context = invoke("context.create", json!({}))["data"]["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let stream = invoke("agent.stream.open", json!({}))["data"]["stream"]
            .as_str()
            .unwrap()
            .to_string();
        let request = json!({"user_prompt": "go", "tools": [{"name": "failing_lookup"}],
                             "context_handle": context, "stream_handle": stream});
        let runner = {
            let harness = harness.clone();
            std::thread::spawn(move || run_v3(&request, &harness, None))
        };
        let first = invoke(
            "agent.stream.advance",
            crate::ffi::stream::behind(stream.clone()),
        );
        assert!(first["data"]["event"].is_object(), "{first}");
        // The Context object is collected mid-run: its release waits for the run.
        assert_eq!(
            invoke("handle.release", json!({"handle": context}))["data"]["closed"],
            false
        );
        assert!(global_registry().contexts.contains_key(&context));
        loop {
            let page = invoke(
                "agent.stream.advance",
                crate::ffi::stream::behind(stream.clone()),
            );
            if page["data"]["event"].is_null() {
                break;
            }
        }
        let outcome = runner.join().unwrap();
        assert_eq!(outcome["ok"], true, "{outcome}");
        assert!(!global_registry().contexts.contains_key(&context));
        invoke("handle.close", json!({"handle": stream}));
    }

    #[test]
    fn a_stream_handle_streams_a_run_from_its_first_pull() {
        let harness = Arc::new(Harness::new(
            one_tool_call_script(),
            Box::new(|_, _| (0, "found".into())),
        ));
        let stream = invoke("agent.stream.open", json!({}))["data"]["stream"]
            .as_str()
            .unwrap()
            .to_string();
        let request = json!({"user_prompt": "go", "tools": [{"name": "failing_lookup"}],
                             "stream_handle": stream});
        let runner = {
            let harness = harness.clone();
            let request = request.clone();
            std::thread::spawn(move || run_v3(&request, &harness, None))
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            harness.model_requests.lock().is_empty(),
            "the run starts at the first pull"
        );
        let mut types = Vec::new();
        loop {
            let page = invoke(
                "agent.stream.advance",
                crate::ffi::stream::behind(stream.clone()),
            );
            assert_eq!(page["ok"], true, "{page}");
            let event = &page["data"]["event"];
            if event.is_null() {
                break;
            }
            types.push(event["type"].as_str().unwrap_or_default().to_string());
        }
        let outcome = runner.join().unwrap();
        assert_eq!(outcome["ok"], true, "{outcome}");
        assert!(!types.is_empty());
        assert_eq!(
            invoke("handle.close", json!({"handle": stream}))["data"]["closed"],
            true
        );

        // Early stop: one pull, then close; the run ends cancelled and advance reports the end.
        let harness = Arc::new(Harness::new(
            one_tool_call_script(),
            Box::new(|_, _| {
                std::thread::sleep(Duration::from_millis(100));
                (0, "slow".into())
            }),
        ));
        let stream = invoke("agent.stream.open", json!({}))["data"]["stream"]
            .as_str()
            .unwrap()
            .to_string();
        let mut request = request;
        request["stream_handle"] = json!(stream);
        let runner = {
            let harness = harness.clone();
            std::thread::spawn(move || run_v3(&request, &harness, None))
        };
        let first = invoke(
            "agent.stream.advance",
            crate::ffi::stream::behind(stream.clone()),
        );
        assert!(first["data"]["event"].is_object(), "{first}");
        invoke("agent.stream.close", json!({"stream": stream}));
        let last = invoke(
            "agent.stream.advance",
            crate::ffi::stream::behind(stream.clone()),
        );
        assert_eq!(last["data"], json!({"sequence": first["data"]["sequence"]}));
        let outcome = runner.join().unwrap();
        assert_eq!(outcome["data"]["stop_reason"], "cancelled", "{outcome}");
        invoke("handle.close", json!({"handle": stream}));
    }

    #[test]
    fn a_token_cancelled_before_the_run_starts_returns_a_cancelled_result() {
        let harness = Harness::new(one_tool_call_script(), Box::new(|_, _| (0, "x".into())));
        let token = c_api::ish_ffi_cancellation_token_new();
        unsafe { c_api::ish_ffi_cancellation_token_cancel(token) };
        let outcome = run_v3(&json!({"user_prompt": "go"}), &harness, Some(token));
        unsafe { c_api::ish_ffi_cancellation_token_free(token) };
        assert_eq!(outcome["data"]["stop_reason"], "cancelled", "{outcome}");
        assert!(harness.model_requests.lock().is_empty());
    }

    #[test]
    fn pre_planned_request_without_host_subagents_keeps_the_plain_task_callback() {
        // What an SDK built before ABI 1.101 does: plan first, then run the
        // planned descriptors without `host_subagents`.
        let planned = agent_request::plan_agent_request(
            &json!({"host_subagents": [reviewer(true)], "instructions": "Base"}),
            global_registry(),
        )
        .unwrap();
        assert_eq!(
            planned,
            json!({
                "instructions": planned["instructions"],
                "tools": [{
                    "name": "task",
                    "description": "Delegate a task to a specialized autonomous subagent ('reviewer'). Provide subagent_name and prompt.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "subagent_name": {"type": "string", "enum": ["reviewer"]},
                            "prompt": {"type": "string"},
                            "context": {"type": "string"}
                        },
                        "required": ["subagent_name", "prompt"],
                        "additionalProperties": false
                    },
                    "return_direct": true,
                    "requires_approval": false
                }],
                "subagents": [],
                "host_subagent_names": ["reviewer"],
                "context_tool_names": []
            })
        );
        let raw_arguments = json!({"subagent_name": "missing", "prompt": "raw text"});
        let harness = Harness::new(
            vec![task_call(raw_arguments.clone())],
            Box::new(|_, _| (0, "sdk-handled".into())),
        );
        let result = harness
            .run(&json!({
                "user_prompt": "go",
                "instructions": planned["instructions"],
                "tools": planned["tools"],
                "subagents": planned["subagents"]
            }))
            .unwrap();
        assert_eq!(result["content"], "sdk-handled");
        // The host still gets the model's raw arguments under the name `task`.
        assert_eq!(
            *harness.tool_calls.lock(),
            vec![("task".to_string(), raw_arguments)]
        );
        assert_eq!(
            content_text(&harness.model_requests.lock()[0]["messages"][0]["content"]),
            planned["instructions"].as_str().unwrap()
        );
    }

    #[test]
    fn native_and_host_subagents_together_fail_with_the_shared_text() {
        let harness = Harness::new(Vec::new(), Box::new(|_, _| (0, "unused".into())));
        let error = harness
            .run(&json!({
                "user_prompt": "go",
                "subagents": [{"name": "native", "instructions": "Work"}],
                "host_subagents": [reviewer(false)]
            }))
            .unwrap_err();
        assert_eq!(
            error,
            "agent.run cannot mix native subagents with a host tool named 'task'"
        );
        assert_eq!(error, MIXED_SUBAGENTS_ERROR);
    }

    /// Records the calls a fleet's job threads make to the host.
    struct FleetHost {
        calls: ParkingMutex<Vec<String>>,
    }

    impl host_ops::HostCall for FleetHost {
        fn call(&self, name: &str, _args: &Value) -> Result<Value, String> {
            self.calls.lock().push(name.to_string());
            Ok(json!("worker finished"))
        }
    }

    #[test]
    fn fleet_descriptors_run_inside_agent_run_without_a_host_round_trip() {
        let registry = global_registry();
        let host = Arc::new(FleetHost {
            calls: ParkingMutex::new(Vec::new()),
        });
        let opened = async_fleet::open_fleet(
            registry,
            &json!({"subagents": ["worker"]}),
            host.clone(),
            Box::new(|| {}),
        )
        .unwrap();
        let fleet = opened["handle"].as_str().unwrap().to_string();
        let definitions: Value = serde_json::from_str(&ish_invoke_json(
            "async_fleet.tool_definitions",
            &json!({"handle": fleet}).to_string(),
        ))
        .unwrap();
        // The descriptors go to agent.run exactly as Rust returned them.
        let tools = definitions["data"]["tools"].clone();
        let harness = Harness::new(
            vec![
                json!({"tool_calls": [{"id": "call_1", "name": "launch_subagent",
                    "arguments": {"subagent_name": "worker", "prompt": "build"}}]}),
                json!({"content": "launched"}),
            ],
            Box::new(|_, _| (1, "the host must not be called".into())),
        );
        let result = harness
            .run(&json!({"user_prompt": "go", "tools": tools}))
            .unwrap();
        assert_eq!(result["content"], "launched");
        assert!(harness.tool_calls.lock().is_empty());
        let tool_messages = harness.last_tool_messages();
        assert_eq!(tool_messages.len(), 1, "{tool_messages:?}");
        assert!(!tool_messages[0].contains("the host must not be called"));
        let drained: Value = serde_json::from_str(&ish_invoke_json(
            "async_fleet.drain",
            &json!({"handle": fleet, "timeout_seconds": 10}).to_string(),
        ))
        .unwrap();
        assert_eq!(drained["data"]["idle"], true, "{drained}");
        assert_eq!(*host.calls.lock(), vec!["worker".to_string()]);
        ish_invoke_json("async_fleet.close", &json!({"handle": fleet}).to_string());
    }

    #[test]
    fn a_registered_tool_is_served_by_the_host_even_when_it_names_an_operation() {
        let tools = json!([{
            "name": "lookup",
            "operation": "no.such_operation",
            "base_payload": {"handle": "nope"},
            "result_text_field": "text"
        }]);
        let script = || {
            vec![
                json!({"tool_calls": [{"id": "call_1", "name": "lookup", "arguments": {"q": 1}}]}),
                json!({"content": "done"}),
            ]
        };
        let host_served = Harness::new(script(), Box::new(|_, _| (0, "from the host".into())));
        host_served
            .run(&json!({"user_prompt": "go", "tools": tools, "registered_tools": ["lookup"]}))
            .unwrap();
        assert_eq!(
            *host_served.tool_calls.lock(),
            vec![("lookup".to_string(), json!({"q": 1}))]
        );
        assert_eq!(host_served.last_tool_messages(), vec!["from the host"]);
        // Not listed: the operation is Rust's and the host is never called.
        let rust_served = Harness::new(script(), Box::new(|_, _| (0, "from the host".into())));
        rust_served
            .run(&json!({"user_prompt": "go", "tools": tools}))
            .unwrap();
        assert!(rust_served.tool_calls.lock().is_empty());
        assert!(!rust_served.last_tool_messages()[0].contains("from the host"));
    }

    #[test]
    fn duplicate_tool_names_are_rejected_with_rusts_wording() {
        let harness = Harness::new(Vec::new(), Box::new(|_, _| (0, "unused".into())));
        let error = harness
            .run(
                &json!({"user_prompt": "go", "tools": [{"name": "a"}, {"name": "a"}],
                "registered_tools": ["a"]}),
            )
            .unwrap_err();
        assert_eq!(
            error,
            crate::ffi::invalid_argument("Duplicate tool name: a")
        );
        assert!(harness.model_requests.lock().is_empty());
    }

    /// The sandbox handle and the descriptors of the named sandbox tools, as `sandbox.tools` returns
    /// them for a sandbox over `root`.
    fn sandbox_tool_descriptors(root: &std::path::Path, names: &[&str]) -> (String, Vec<Value>) {
        let call = |operation: &str, payload: Value| -> Value {
            let envelope: Value =
                serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap();
            assert_eq!(envelope["ok"], true, "{envelope}");
            envelope["data"].clone()
        };
        let handle = call(
            "sandbox.create",
            json!({"root_dir": root.to_string_lossy()}),
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let catalog = call(
            "sandbox.tools",
            json!({"handle": handle, "tool_toggles": {"ls": true, "grep": true, "glob": true}}),
        );
        let tools = catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| names.contains(&tool["name"].as_str().unwrap()))
            .cloned()
            .collect();
        (handle, tools)
    }

    /// The results of `commands`, run one after another by the `bash` tool of an agent whose sandbox at `root`
    /// was created with `options`.
    fn agent_bash(root: &std::path::Path, options: Value, commands: &[String]) -> Vec<String> {
        let mut create = json!({"root_dir": root.to_string_lossy()});
        create
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let data = |operation: &str, payload: &Value| -> Value {
            let envelope: Value =
                serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap();
            assert_eq!(envelope["ok"], true, "{envelope}");
            envelope["data"].clone()
        };
        let sandbox = data("sandbox.create", &create);
        let tools = data(
            "sandbox.tools",
            &json!({"handle": sandbox["handle"].clone()}),
        );
        let mut script: Vec<Value> = commands
            .iter()
            .enumerate()
            .map(|(i, command)| {
                json!({"tool_calls": [{"id": format!("c{i}"), "name": "bash",
                    "arguments": {"command": command}}]})
            })
            .collect();
        script.push(json!({"content": "done"}));
        let harness = Harness::new(script, Box::new(|_, _| (1, "unused".into())));
        harness
            .run(&json!({"user_prompt": "go", "tools": tools["tools"]}))
            .unwrap();
        let results = harness.last_tool_messages();
        assert_eq!(results.len(), commands.len(), "{results:?}");
        results
    }

    /// A workspace, and a folder beside it.
    fn work_and_outside() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (work, outside) = (dir.path().join("work"), dir.path().join("outside"));
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(&outside).unwrap();
        (dir, work, outside)
    }

    /// Whether commands can be confined here; prints that the test is not run where they cannot
    /// (`ISH_REQUIRE_CONFINEMENT=1` makes that a failure).
    #[cfg(unix)]
    fn can_isolate() -> bool {
        let reason = ish_caps::confine::status().reason;
        if let Some(reason) = &reason {
            assert!(
                std::env::var_os("ISH_REQUIRE_CONFINEMENT").is_none_or(|v| v != "1"),
                "{reason}"
            );
            println!("not run here: {reason}");
        }
        reason.is_none()
    }

    #[cfg(unix)]
    #[test]
    fn the_bash_of_an_agent_runs_under_its_sandboxs_kernel_isolation() {
        if !can_isolate() {
            return;
        }
        let (_dir, work, outside) = work_and_outside();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let out = outside.display();
        let commands = [
            format!("echo x > {out}/direct; echo x > inside; echo wrote"),
            format!("(exec 3<>/dev/tcp/127.0.0.1/{port}) && echo connected"),
            // The job outlives its call.
            format!(
                "(sleep 0.5; echo x > {out}/job; echo x > job) > /dev/null 2>&1 & echo started"
            ),
            "for i in $(seq 100); do [ -e job ] && break; sleep 0.1; done; ls job".into(),
            "ulimit -t".into(),
        ];
        let isolated =
            json!({"kernel_isolation": true, "process_sandbox": true, "max_memory_bytes": 0});
        let results = agent_bash(&work, isolated, &commands);
        assert!(results[0].contains("wrote"), "{results:?}");
        assert!(work.join("inside").exists(), "{results:?}");
        assert!(!outside.join("direct").exists(), "{results:?}");
        assert!(!results[1].contains("connected"), "{results:?}");
        assert!(work.join("job").exists(), "{results:?}");
        assert!(!outside.join("job").exists(), "{results:?}");
        // The process-sandbox limit, as `sandbox.execute` applies it.
        assert_eq!(results[4].trim(), "15", "{results:?}");

        // Its network setting is the sandbox's own.
        let network = json!({"kernel_isolation": true, "network": true});
        let results = agent_bash(&work, network, &commands[..2]);
        assert!(!outside.join("direct").exists(), "{results:?}");
        assert!(results[1].contains("connected"), "{results:?}");

        // Off: as ever.
        let results = agent_bash(&work, json!({}), &commands[..2]);
        assert!(outside.join("direct").exists(), "{results:?}");
        assert!(results[1].contains("connected"), "{results:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_kernel_isolated_sandbox_isolates_every_operation_that_runs_a_command() {
        if !can_isolate() {
            return;
        }
        let (_dir, work, outside) = work_and_outside();
        let call = |operation: &str, payload: Value| -> Value {
            serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap()
        };
        let sandbox = call(
            "sandbox.create",
            json!({"root_dir": work.to_string_lossy(), "kernel_isolation": true}),
        );
        let (handle, backend) = (
            &sandbox["data"]["handle"],
            &sandbox["data"]["kernel_isolation_backend"],
        );
        assert!(backend.is_string(), "{sandbox}");
        let command = format!("echo x > {}/file; echo ran", outside.display());
        for operation in ["sandbox.bash", "sandbox.execute", "sandbox.process.execute"] {
            let result = call(operation, json!({"handle": handle, "command": command}));
            assert!(result.to_string().contains("ran"), "{result}");
            assert!(!outside.join("file").exists(), "{operation}: {result}");
        }
        let request = json!({"handle": handle, "command": "echo ran"});
        let result = call("sandbox.process.execute", request);
        assert_eq!(&result["data"]["isolation_backend"], backend, "{result}");
        // The host may still run one command without it.
        let free = json!({"handle": handle, "command": command, "kernel_isolation": false});
        let result = call("sandbox.execute", free);
        assert!(outside.join("file").exists(), "{result}");
    }

    /// Nothing runs where nothing can be isolated. What a machine can do is found out once per process, so this
    /// runs in one of its own, which finds nothing.
    #[test]
    fn kernel_isolated_commands_do_not_run_where_there_is_no_backend() {
        const CHILD: &str = "ISH_TEST_NO_KERNEL_ISOLATION";
        if std::env::var_os(CHILD).is_none() {
            let name = std::thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name.as_str(), "--exact", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            let errors = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{text}{errors}");
            assert!(text.contains("1 passed"), "{text}");
            return;
        }
        assert!(ish_caps::confine::find_nothing_for_tests());
        const REFUSED: &str = "Kernel isolation is unavailable; refusing to run unrestricted.";
        let (_dir, work, _) = work_and_outside();
        let commands = ["echo x > ran".to_owned(), "echo x > ran &".to_owned()];
        let results = agent_bash(&work, json!({"kernel_isolation": true}), &commands);
        assert!(results.iter().all(|r| r.contains(REFUSED)), "{results:?}");
        let call = |operation: &str, payload: Value| -> Value {
            serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap()
        };
        let create = json!({"root_dir": work.to_string_lossy(), "kernel_isolation": true});
        let sandbox = call("sandbox.create", create);
        assert!(
            sandbox["data"]["kernel_isolation_backend"].is_null(),
            "{sandbox}"
        );
        for operation in ["sandbox.execute", "sandbox.process.execute"] {
            let request = json!({"handle": sandbox["data"]["handle"], "command": "echo x > ran"});
            let result = call(operation, request);
            assert_eq!(result["ok"], false, "{result}");
            assert!(
                result["error"].as_str().unwrap().contains(REFUSED),
                "{result}"
            );
        }
        assert!(!work.join("ran").exists());
    }

    fn model_tool_names(request: &Value) -> Vec<String> {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .or_else(|| tool["name"].as_str())
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    /// The data `operation` answers.
    fn answered(operation: &str, payload: Value) -> Value {
        let answer: Value =
            serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap();
        assert_eq!(answer["ok"], true, "{operation}: {answer}");
        answer["data"].clone()
    }

    /// A container sandbox whose engine is a program that is not there, in the registry.
    fn sandbox_without_engine(root: &std::path::Path) -> String {
        use crate::caps::backend::{
            ContainerOptions, ContainerPlaces, EngineKind, SeparateSandbox, SeparateSettings,
        };
        let places = ContainerPlaces::new(ContainerOptions::new("img"), &[])
            .unwrap()
            .with_engine(EngineKind::Docker, root.join("no-engine"), root.join("r"));
        let settings = SeparateSettings {
            working_dir: "/workspace".into(),
            default_timeout: None,
            folders: Vec::new(),
        };
        let sandbox = SeparateSandbox::new(Arc::new(places), settings).unwrap();
        let handle = next_handle("sb");
        global_registry()
            .sandboxes
            .insert(handle.clone(), sandbox.into());
        handle
    }

    #[test]
    fn the_system_text_says_where_the_tools_work_and_says_it_once() {
        let root = tempfile::tempdir().unwrap();
        let handle = sandbox_without_engine(root.path());
        let tools = answered("sandbox.tools", json!({"handle": handle}))["tools"].clone();
        let script = || vec![json!({"content": "done"})];
        let harness = Harness::new(script(), Box::new(|_, _| (1, "unused".into())));
        harness
            .run(&json!({"user_prompt": "go", "tools": tools, "sandbox_handle": handle}))
            .unwrap();
        let seen = harness.model_requests.lock()[0].to_string();
        assert_eq!(seen.matches("run in a sandbox").count(), 1, "{seen}");
        assert!(
            seen.contains("`/workspace`") && seen.contains("no network"),
            "{seen}"
        );
        // An agent in a folder of this machine is told nothing of the kind.
        let (local, tools) = sandbox_tool_descriptors(root.path(), &["bash"]);
        let harness = Harness::new(script(), Box::new(|_, _| (1, "unused".into())));
        harness
            .run(&json!({"user_prompt": "go", "tools": tools, "sandbox_handle": local}))
            .unwrap();
        let seen = harness.model_requests.lock()[0].to_string();
        assert!(!seen.contains("run in a sandbox"), "{seen}");
    }

    /// The files a run has to write are looked for where its tools write them: one that lies on this machine under the same
    /// name is none of them.
    #[test]
    fn an_artifact_of_an_agent_apart_is_not_looked_for_on_this_machine() {
        let root = tempfile::tempdir().unwrap();
        let there = root.path().join("report.md");
        std::fs::write(&there, "this machine's").unwrap();
        let (local, _) = sandbox_tool_descriptors(root.path(), &["bash"]);
        for (handle, status) in [
            (sandbox_without_engine(root.path()), "incomplete"),
            (local, "passed"),
        ] {
            let harness = Harness::new(
                vec![json!({"content": "done"})],
                Box::new(|_, _| (1, "unused".into())),
            );
            let run = harness
                .run(
                    &json!({"user_prompt": "go", "sandbox_handle": handle, "artifact_barrier": true,
                    "expected_artifacts": [there.to_str().unwrap()], "max_artifact_retries": 0}),
                )
                .unwrap();
            assert_eq!(run["verification"]["status"], status, "{run}");
        }
    }

    /// Neither a sandbox that is closed before the run nor skill folders that are looked for here make an agent work in
    /// the current folder of this machine: the run ends before the model is asked.
    #[test]
    fn an_agent_apart_from_this_machine_never_falls_back_to_the_current_folder() {
        let root = tempfile::tempdir().unwrap();
        let handle = sandbox_without_engine(root.path());
        let tools = answered("sandbox.tools", json!({"handle": handle}))["tools"].clone();
        let refused = |request: Value| {
            let harness = Harness::new(
                vec![json!({"content": "went on"})],
                Box::new(|_, _| (1, "unused".into())),
            );
            let error = harness.run(&request).unwrap_err();
            assert!(harness.model_requests.lock().is_empty());
            error
        };
        let skills = json!({"skills": true});
        let error =
            refused(json!({"user_prompt": "go", "sandbox_handle": handle, "tool_toggles": skills}));
        assert!(error.contains("INVALID_ARGUMENT"), "{error}");
        assert!(error.contains("tool_toggles.skills"), "{error}");
        answered("handle.close", json!({"handle": handle}));
        for request in [
            json!({"user_prompt": "go", "sandbox_handle": handle, "preset": "coding"}),
            json!({"user_prompt": "go", "sandbox_handle": handle, "tool_toggles": skills}),
            json!({"user_prompt": "go", "tools": tools, "preset": "coding"}),
        ] {
            let error = refused(request);
            assert!(error.contains("INVALID_ARGUMENT"), "{error}");
            assert!(error.contains("is not open"), "{error}");
        }
    }

    #[test]
    fn a_run_ends_when_its_sandbox_has_no_engine_and_nothing_ran_here() {
        let root = tempfile::tempdir().unwrap();
        let handle = sandbox_without_engine(root.path());
        let tools = answered("sandbox.tools", json!({"handle": handle}))["tools"].clone();
        let file = root.path().join("ran-here");
        let path = file.to_string_lossy().into_owned();
        for (name, arguments) in [
            ("bash", json!({"command": format!("echo x > '{path}'")})),
            ("write", json!({"path": path, "content": "x"})),
        ] {
            let harness = Harness::new(
                vec![
                    json!({"tool_calls": [{"id": "c", "name": name, "arguments": arguments}]}),
                    json!({"content": "went on"}),
                ],
                Box::new(|_, _| (1, "the host must not be called".into())),
            );
            let ended = harness.run(&json!({"user_prompt": "go", "tools": tools}));
            let told = format!("{ended:?}");
            assert!(told.contains("sandbox_unavailable"), "{told}");
            assert!(told.contains("Nothing was run"), "{told}");
            assert_eq!(harness.model_requests.lock().len(), 1);
            assert!(!file.exists());
        }
        for (op, more) in [
            (
                "sandbox.execute",
                json!({"command": format!("echo x > '{path}'")}),
            ),
            ("sandbox.write_file", json!({"path": path, "content": "x"})),
            (
                "sandbox.bash",
                json!({"command": format!("echo x > '{path}'")}),
            ),
        ] {
            let mut request = more;
            request["handle"] = json!(handle);
            let answer: Value =
                serde_json::from_str(&ish_invoke_json(op, &request.to_string())).unwrap();
            assert_eq!(answer["code"], "sandbox_unavailable", "{op}: {answer}");
            assert!(!file.exists(), "{op}");
        }
        let request = json!({"handle": handle, "command": "true"});
        let answer: Value = serde_json::from_str(&ish_invoke_json(
            "sandbox.process.execute",
            &request.to_string(),
        ))
        .unwrap();
        assert_eq!(answer["code"], "not_implemented", "{answer}");
        answered("handle.close", json!({"handle": handle}));
    }

    #[test]
    fn a_container_takes_no_option_of_a_folder_of_this_machine() {
        let create = |options: Value| -> Value {
            serde_json::from_str(&ish_invoke_json("sandbox.create", &options.to_string())).unwrap()
        };
        let container = json!({"image": "img"});
        for (name, value) in [
            ("root_dir", json!("/x")),
            ("process_sandbox", json!(true)),
            ("kernel_isolation", json!(true)),
            ("network", json!(true)),
            ("isolated", json!(true)),
            ("max_cpu_seconds", json!(1)),
            ("max_memory_bytes", json!(1)),
            ("strict_cpu", json!(true)),
            ("strict_memory", json!(true)),
            ("secret_env_vars", json!(["A"])),
        ] {
            let mut options = json!({"container": container});
            options[name] = value;
            let answer = create(options);
            assert_eq!(answer["code"], "invalid_argument", "{name}: {answer}");
            assert!(answer["error"].as_str().unwrap().contains(name), "{answer}");
        }
        for (container, told) in [
            (json!({}), "container.image is required"),
            (
                json!({"image": "i", "privileged": true}),
                "no option 'privileged'",
            ),
            (json!({"image": "i", "engine": "lxc"}), "engine must be"),
            (json!({"image": "i", "scope": "run"}), "container.scope"),
            (
                json!({"image": "i", "network": "host"}),
                "container.network must be a boolean",
            ),
            (
                json!({"image": "i", "mounts": [{"source": "/"}]}),
                "target is required",
            ),
            (
                json!({"image": "i", "idle_timeout": -1}),
                "container.idle_timeout",
            ),
        ] {
            let answer = create(json!({"container": container}));
            assert_eq!(answer["code"], "invalid_argument", "{answer}");
            assert!(answer["error"].as_str().unwrap().contains(told), "{answer}");
        }
        let made = create(json!({"container": container, "root_dir": ".", "network": false}));
        assert_eq!(made["data"]["root_dir"], Value::Null, "{made}");
        assert_eq!(made["data"]["working_dir"], "/workspace");
        let handle = &made["data"]["handle"];
        let place = answered("sandbox.resolve", json!({"handle": handle, "path": "a"}));
        assert_eq!(place["path"], "/workspace/a");
        answered("handle.close", json!({"handle": handle}));
    }

    /// What a session changed with its file tools is told from what a command did.
    #[test]
    fn a_sandbox_operation_tool_names_its_folder_and_the_file_it_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        let names = ["write", "edit", "read", "bash", "ls"];
        let (_, specs) = sandbox_tool_descriptors(&root, &names);
        assert_eq!(specs.len(), names.len());
        for spec in specs {
            let tool = json_operation_tool(&spec, &[]).unwrap();
            let name = spec["name"].as_str().unwrap();
            assert_eq!(tool.workspace(), (name != "ls").then(|| root.clone()));
            let writes = matches!(name, "write" | "edit");
            let mut arguments = match name {
                "write" => json!({"path": "a.txt", "content": "x"}),
                "bash" => json!({"command": "touch a.txt"}),
                _ => json!({"path": "a.txt"}),
            };
            let file = tool.written_file(&arguments);
            assert_eq!(file, writes.then(|| root.join("a.txt")), "{name}");
            if writes {
                let path = arguments.as_object_mut().unwrap().remove("path");
                arguments["file_path"] = path.unwrap();
                assert_eq!(tool.written_file(&arguments), Some(root.join("a.txt")));
                arguments["file_path"] = json!("../a.txt");
                assert_eq!(tool.written_file(&arguments), None);
            }
        }
    }

    #[test]
    fn a_run_with_only_search_tools_gets_the_output_folder_read_and_pages_to_the_last_byte() {
        let root = std::env::temp_dir().join(format!("ish-core-outread-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let (handle, tools) = sandbox_tool_descriptors(&root, &["grep", "glob", "ls"]);
        assert_eq!(tools.len(), 3);
        // A stored 300 KB output, as a capped call leaves it (100 bytes a line, 512 lines a page).
        let rows: Vec<String> = (1..=3100)
            .map(|i| format!("row {i:05} {}", "x".repeat(89)))
            .collect();
        let stored = global_registry()
            .sandboxes
            .get(&handle)
            .unwrap()
            .local()
            .unwrap()
            .store_and_cap("grep", (rows.join("\n") + "\n").as_bytes())
            .unwrap()
            .1
            .unwrap()
            .raw_output_path;
        let path = stored.to_string_lossy().into_owned();
        let call = |id: usize, path: &str, offset: usize| {
            json!({"tool_calls": [{"id": format!("c{id}"), "name": "read",
                "arguments": {"path": path, "offset": offset}}]})
        };
        // A real file outside the output folder (one that exists on every platform): it is refused.
        let outside = root.join("outside.txt");
        std::fs::write(&outside, "not an output\n").unwrap();
        let mut script = vec![call(0, &outside.to_string_lossy(), 1)];
        for (id, offset) in [1, 513, 1025, 1537, 2049, 2561, 3073]
            .into_iter()
            .enumerate()
        {
            script.push(call(id + 1, &path, offset));
        }
        script.push(json!({"content": "read it all"}));
        let harness = Harness::new(
            script,
            Box::new(|_, _| (1, "the host must not be called".into())),
        );
        let result = harness
            .run(&json!({"user_prompt": "go", "tools": tools}))
            .unwrap();
        assert_eq!(result["content"], "read it all");
        assert!(harness.tool_calls.lock().is_empty());
        let names = model_tool_names(&harness.model_requests.lock()[0]);
        assert_eq!(
            names.iter().filter(|n| *n == "read").count(),
            1,
            "{names:?}"
        );
        let messages = harness.last_tool_messages();
        assert_eq!(messages.len(), 8, "{messages:?}");
        assert!(messages[0].contains("Access denied"), "{}", messages[0]);
        let paged = messages[1..].join("\n");
        for i in 1..=3100 {
            assert!(
                paged.contains(&format!("{i}: row {i:05} ")),
                "row {i} missing"
            );
        }
        assert!(!messages[7].contains("[continue with"), "{}", messages[7]);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The run's own members are checked before the model, the tools and the handles it needs are built.
    #[test]
    fn a_wrong_member_of_the_run_is_reported_before_a_wrong_tool() {
        let request = |member: &str, value: Value| {
            let mut request = json!({"user_prompt": "x", "model_config": {"provider": "openai_chat", "name": "m"},
                "tools": [{"name": "host_only", "description": "d"}]});
            request[member] = value;
            serde_json::from_str::<Value>(&ish_invoke_json("agent.run", &request.to_string()))
                .unwrap()["error"]
                .to_string()
        };
        for (member, value) in [("spent", json!("no object")), ("max_turns", json!(-1))] {
            let error = request(member, value);
            assert!(error.contains(member), "{error}");
        }
        let error = request("max_turns", json!(1));
        assert!(error.contains("host_only"), "{error}");
    }

    #[test]
    fn a_turn_cap_above_256_is_the_runs_cap() {
        let script = (0..300)
            .map(|i| json!({"tool_calls": [{"id": format!("c{i}"), "name": "probe", "arguments": {"i": i}}]}))
            .collect();
        let harness = Harness::new(script, Box::new(|_, _| (0, "\"ok\"".into())));
        let result = harness
            .run(
                &json!({"user_prompt": "go", "max_turns": 300, "compaction": false,
                "tools": [{"name": "probe", "description": "d",
                    "parameters": {"type": "object", "properties": {"i": {"type": "integer"}}}}]}),
            )
            .unwrap();
        assert_eq!(result["stop_reason"], "max_turns", "{result}");
        assert_eq!(harness.model_requests.lock().len(), 300);
    }

    #[test]
    fn a_host_tool_named_read_does_not_suppress_the_output_folder_reader() {
        let root = std::env::temp_dir().join(format!("ish-core-outread-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let (_, mut tools) = sandbox_tool_descriptors(&root, &["grep"]);
        tools.push(json!({"name": "read", "description": "the host's own read",
            "parameters": {"type": "object", "properties": {}}}));
        let harness = Harness::new(
            vec![json!({"content": "ok"})],
            Box::new(|_, _| (1, "unused".into())),
        );
        harness
            .run(&json!({"user_prompt": "go", "tools": tools}))
            .unwrap();
        let names = model_tool_names(&harness.model_requests.lock()[0]);
        assert_eq!(
            names.iter().filter(|n| *n == "read").count(),
            1,
            "{names:?}"
        );
        assert!(names.contains(&"read_output".to_string()), "{names:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_output_reader_takes_a_free_name_and_the_marker_names_it() {
        let root = std::env::temp_dir().join(format!("ish-core-outread-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let lines: String = (0..100)
            .map(|i| format!("needle {i} {}\n", "x".repeat(200)))
            .collect();
        std::fs::write(root.join("big.txt"), lines).unwrap();
        let (_, mut tools) = sandbox_tool_descriptors(&root, &["grep"]);
        for name in ["read", "read_output"] {
            tools.push(json!({"name": name, "description": "a host tool",
                "parameters": {"type": "object", "properties": {}}}));
        }
        let harness = Harness::new(
            vec![
                json!({"tool_calls": [{"id": "c1", "name": "grep",
                    "arguments": {"pattern": "needle"}}]}),
                json!({"content": "ok"}),
            ],
            Box::new(|_, _| (1, "unused".into())),
        );
        harness
            .run(&json!({"user_prompt": "go", "tools": tools}))
            .unwrap();
        let names = model_tool_names(&harness.model_requests.lock()[0]);
        assert!(names.contains(&"read_output_2".to_string()), "{names:?}");
        assert_eq!(
            names.iter().filter(|n| n.starts_with("read")).count(),
            3,
            "{names:?}"
        );
        let messages = harness.last_tool_messages();
        assert!(
            messages[0].contains("or read_output_2 with offset"),
            "{}",
            messages[0]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn closing_a_sandbox_handle_removes_its_output_folder_but_a_deferred_release_does_not() {
        let root = std::env::temp_dir().join(format!("ish-core-outdir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let create = || -> (String, std::path::PathBuf) {
            let envelope: Value = serde_json::from_str(&ish_invoke_json(
                "sandbox.create",
                &json!({"root_dir": root.to_string_lossy()}).to_string(),
            ))
            .unwrap();
            let handle = envelope["data"]["handle"].as_str().unwrap().to_string();
            let folder = super::handles::global_registry()
                .sandboxes
                .get(&handle)
                .unwrap()
                .local()
                .unwrap()
                .output_folder()
                .unwrap();
            std::fs::write(folder.join("bash-1.out"), "stored").unwrap();
            (handle, folder)
        };
        let (handle, folder) = create();
        let _ = ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
        assert!(
            !folder.exists(),
            "closing the handle left {}",
            folder.display()
        );
        // A release deferred by a pin keeps the folder until the handle really closes.
        let (handle, folder) = create();
        let pins = super::handles::Pins::of(&json!({"handle": handle}));
        let _ = ish_invoke_json("handle.release", &json!({"handle": handle}).to_string());
        assert!(folder.is_dir(), "a deferred release removed the folder");
        drop(pins);
        assert!(
            !folder.exists(),
            "the release did not remove the folder at its close"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_run_with_read_or_bash_gets_no_second_read() {
        let root = std::env::temp_dir().join(format!("ish-core-outread-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        for (names, reads) in [
            (vec!["grep", "read"], 1),
            (vec!["bash", "grep"], 0),
            (vec!["glob", "edit"], 1),
            (vec!["edit", "write"], 0),
        ] {
            let (_, tools) = sandbox_tool_descriptors(&root, &names);
            let harness = Harness::new(
                vec![json!({"content": "ok"})],
                Box::new(|_, _| (1, "unused".into())),
            );
            harness
                .run(&json!({"user_prompt": "go", "tools": tools}))
                .unwrap();
            let seen = model_tool_names(&harness.model_requests.lock()[0]);
            let count = seen.iter().filter(|n| *n == "read").count();
            assert_eq!(count, reads, "{names:?}: {seen:?}");
            assert_eq!(
                seen.len(),
                names.len() + usize::from(names.contains(&"glob") && !names.contains(&"read")),
                "{names:?}: {seen:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod host_contract_tests {
    use super::*;

    fn invoke(op: &str, payload: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
    }

    #[test]
    fn validate_bind_returns_the_resolved_settings() {
        let defaults = invoke("server.validate_bind", json!({}));
        assert_eq!(defaults["ok"], true, "{defaults}");
        assert_eq!(
            defaults["data"],
            json!({
                "allowed": true, "request_timeout_seconds": 15.0, "max_body_bytes": 1048576,
                "host": "127.0.0.1", "port": 8000,
                "handler_timeout_ms": 0, "handler_deadline_ms": 15000,
                "keepalive_seconds": 15.0
            })
        );
        let custom = invoke(
            "server.validate_bind",
            json!({"host": "0.0.0.0", "has_auth_token": true, "port": 0, "max_body_bytes": 0,
                "webhook_url": "", "public_base_url": "https://x.test", "handler_timeout_ms": 1500}),
        );
        let data = &custom["data"];
        assert_eq!(data["port"], 0);
        assert_eq!(data["max_body_bytes"], 0);
        assert_eq!(data["webhook_url"], Value::Null);
        assert_eq!(data["public_base_url"], "https://x.test");
        assert_eq!(data["handler_timeout_ms"], 1500);
        // An explicit handler timeout replaces the default deadline (the request timeout).
        assert_eq!(data["handler_deadline_ms"], 0);
        let tuned = invoke(
            "server.validate_bind",
            json!({"request_timeout_seconds": 2.5, "keepalive_seconds": 0.25}),
        );
        assert_eq!(tuned["data"]["handler_deadline_ms"], 2500, "{tuned}");
        assert_eq!(tuned["data"]["keepalive_seconds"], 0.25, "{tuned}");
        let disabled = invoke("server.validate_bind", json!({"handler_timeout_ms": 0}));
        assert_eq!(disabled["data"]["handler_timeout_ms"], 0);
        assert_eq!(disabled["data"]["handler_deadline_ms"], 0);
        for bad in [
            json!({"keepalive_seconds": -1}),
            json!({"keepalive_seconds": "5"}),
            json!({"request_timeout_seconds": "5"}),
            json!({"max_body_bytes": -1}),
            json!({"port": 70000}),
            json!({"port": -1}),
            json!({"handler_timeout_ms": -5}),
            json!({"host": null}),
            json!({"host": "0.0.0.0"}),
        ] {
            let response = invoke("server.validate_bind", bad.clone());
            assert_eq!(response["ok"], false, "{bad}");
        }
    }

    #[test]
    fn cancellation_and_missing_callbacks_carry_stable_codes() {
        for (error, code) in [
            ("StreamCancelled: execution cancelled", "stream_cancelled"),
            ("operation cancelled", "stream_cancelled"),
            (
                "no callback registered for tool 'x'",
                "host_callback_not_registered",
            ),
            (
                "Status lookup required but not provided",
                "status_lookup_not_provided",
            ),
            (
                "StreamHandlerFailed: on_event raised",
                "stream_handler_failed",
            ),
            ("HandlerTimeout: 'run' exceeded 5 ms", "handler_timeout"),
        ] {
            let envelope = error_envelope(error.to_string());
            assert_eq!(envelope["code"], code, "{error}");
            assert_eq!(envelope["error"], error);
        }
        let tool = "ToolExecutionError: StreamCancelled: execution cancelled";
        assert_eq!(error_envelope(tool.into())["code"], "stream_cancelled");
        // A text that quotes the mark is not a cancellation.
        let quoted = error_envelope("Unsupported model provider 'StreamCancelled:'".into());
        assert_eq!(quoted["code"], "unclassified_error", "{quoted}");
        let provider = ish_invoke_json(
            "model.provider.normalize",
            r#"{"provider":"StreamCancelled:"}"#,
        );
        let provider: Value = serde_json::from_str(&provider).unwrap();
        assert_eq!(provider["ok"], false);
        assert_ne!(provider["code"], "stream_cancelled", "{provider}");
        // A hook keeps its own code over a text of its own that begins like a cancellation.
        let message = coded_error("lifecycle_hook_failed", "StreamCancelled: said the hook");
        let typed = format!(
            "{TYPED_RUNNER_ERROR_PREFIX}{}",
            json!({"message": message, "code": "lifecycle_hook_failed", "details": {}})
        );
        assert_eq!(error_envelope(typed)["code"], "lifecycle_hook_failed");
        // Ordinary failures carry the catalogue's unclassified code.
        assert_eq!(
            error_envelope("boom".into()),
            json!({"ok": false, "error": "boom", "code": "unclassified_error", "details": {}})
        );
    }

    /// Layers that put their own words before an error keep a cancellation: Rust's request given up is reported
    /// with its code, which travels in the callback failure marker, not in the text.
    #[test]
    fn a_wrapped_cancellation_of_a_host_request_keeps_its_code() {
        use crate::models::ModelError;
        use crate::runner::CoreRunnerError;
        let cancelled = |kind: &'static str| {
            super::host_failure::record(
                kind,
                None,
                super::completion::failure_report(super::completion::CANCELLED.into()),
            )
        };
        let runs = [
            CoreRunnerError::ModelFailure(ModelError::Other(format!(
                "Model cascade stopped at provider 1: {}",
                cancelled("model")
            ))),
            CoreRunnerError::DataPlane(format!("DataPlanePolicyError: {}", cancelled("policy"))),
            CoreRunnerError::SessionHistory(format!(
                "SessionPersistenceError: {}",
                cancelled("storage")
            )),
            CoreRunnerError::ToolExecution(format!("ToolExecutionError: {}", cancelled("tool"))),
        ];
        let mut errors: Vec<String> = runs.iter().map(typed_runner_error_text).collect();
        errors.extend([
            format!("Step 'a' failed: {}", cancelled("step")),
            format!("{}; compensation failures: undo: no", cancelled("step")),
            format!("{} (and compensation failed: no)", cancelled("step")),
        ]);
        for error in errors {
            let envelope = error_envelope(error.clone());
            assert_eq!(envelope["code"], "stream_cancelled", "{error}");
            let text = envelope["error"].as_str().unwrap();
            assert!(text.contains("operation cancelled"), "{envelope}");
        }
    }

    /// A run a cancellation mark ends is wrapped only as the failure of a tool, once for the run and once for each
    /// subagent above it. The same words after any other text are a quotation.
    #[test]
    fn the_mark_counts_behind_tool_failures_only() {
        use crate::runner::CoreRunnerError;
        let mark = "StreamCancelled: execution cancelled";
        let child = CoreRunnerError::ToolExecution(mark.into()).to_string();
        for error in [
            CoreRunnerError::HostHandleAccess(crate::runner::HostHandleAccessError::Cancelled),
            CoreRunnerError::ToolExecution(mark.into()),
            CoreRunnerError::ToolExecution(child),
        ] {
            let envelope = error_envelope(typed_runner_error_text(&error));
            assert_eq!(envelope["code"], "stream_cancelled", "{error}");
        }
        for error in [
            CoreRunnerError::Other(format!("preparing the prompt: {mark}")),
            CoreRunnerError::DataPlane(format!("DataPlanePolicyError: {mark}")),
            CoreRunnerError::LifecycleHook(format!("hook said {mark}")),
        ] {
            let envelope = error_envelope(typed_runner_error_text(&error));
            assert_ne!(envelope["code"], "stream_cancelled", "{error}");
        }
    }

    #[test]
    fn mcp_server_identity_defaults_when_empty() {
        let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05"}});
        let info = |extra: Value| {
            let created = invoke("mcp.server.create", extra);
            assert_eq!(created["ok"], true, "{created}");
            let request = json!({"request": initialize, "handle": created["data"]["handle"]});
            let response = invoke("mcp.server.handle", request);
            assert_eq!(response["ok"], true, "{response}");
            response["data"]["response"]["result"]["serverInfo"].clone()
        };
        let default = info(json!({}));
        assert_eq!(default["name"], "ish-mcp-server");
        assert_eq!(default["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            info(json!({"server_name": "", "server_version": ""})),
            default
        );
        assert_eq!(
            info(json!({"server_name": "mine", "server_version": "9"})),
            json!({"name": "mine", "version": "9"})
        );
    }

    #[test]
    fn a_blank_json_rpc_line_is_a_parse_error_from_rust() {
        let created = invoke("mcp.server.create", json!({}));
        for line in ["", "   ", "\t"] {
            let response = invoke(
                "mcp.server.handle",
                json!({"request": line, "handle": created["data"]["handle"]}),
            );
            assert_eq!(
                response["data"]["response"]["error"]["code"], -32700,
                "{line:?}: {response}"
            );
        }
    }
}

#[cfg(test)]
mod stable_error_code_tests {
    use super::ish_invoke_json;
    use serde_json::{json, Value};

    fn call(op: &str, payload: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
    }

    #[test]
    fn undecodable_requests_and_unknown_operations_are_invalid_arguments() {
        for (op, payload, message) in [
            ("crypto.sha256", "{not json", None),
            (
                "crypto.sha256",
                r#"{"text": NaN}"#,
                Some("payload contains a non-finite number (NaN or Infinity)"),
            ),
            (
                "crypto.sha256",
                r#"{"a": [1, -Infinity]}"#,
                Some("payload contains a non-finite number (NaN or Infinity)"),
            ),
            ("no.such.operation", "{}", None),
        ] {
            let envelope: Value = serde_json::from_str(&ish_invoke_json(op, payload)).unwrap();
            assert_eq!(
                envelope["code"], "invalid_argument",
                "{payload}: {envelope}"
            );
            assert!(!envelope["error"].as_str().unwrap().is_empty());
            if let Some(message) = message {
                assert_eq!(envelope["error"], message);
            }
        }
        // NaN inside a string is text.
        let envelope: Value =
            serde_json::from_str(&ish_invoke_json("crypto.sha256", r#"{"text": "NaN"}"#)).unwrap();
        assert_eq!(envelope["ok"], true, "{envelope}");
        // A decoder's words give no code: what was read may be stored, not the caller's. An empty error gets text.
        let decoded = super::error_envelope("invalid type: string \"x\", expected u64".into());
        assert_eq!(decoded["code"], "unclassified_error");
        let empty = super::error_envelope(String::new());
        assert!(!empty["error"].as_str().unwrap().is_empty(), "{empty}");
    }

    #[test]
    fn the_budget_exceeded_text_is_rusts() {
        use crate::runner::CoreRunnerError;
        let budget =
            CoreRunnerError::BudgetExceeded(crate::engine::errors::BudgetExceededDetails {
                reason: "token budget".into(),
                total_tokens: 12,
                total_cost_usd: 0.5,
            });
        assert_eq!(
            budget.to_string(),
            "Budget exceeded: token budget (tokens: 12, cost: $0.5000)"
        );
    }

    #[test]
    fn context_revision_conflicts_and_integer_arguments_carry_codes() {
        let handle = call("context.create", json!({}))["data"]["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let first = call(
            "context.set",
            json!({"handle": handle, "key": "k", "value": 1}),
        );
        assert_eq!(first["ok"], true, "{first}");
        let conflict = call(
            "context.set",
            json!({"handle": handle, "key": "k", "value": 2, "expected_rev": 7}),
        );
        assert_eq!(conflict["ok"], false);
        assert_eq!(conflict["code"], "revision_conflict", "{conflict}");
        assert!(conflict["error"]
            .as_str()
            .unwrap()
            .starts_with("Conflict on key 'k'"));
        let negative = call(
            "context.set",
            json!({"handle": handle, "key": "k", "value": 2, "expected_rev": -1}),
        );
        assert_eq!(negative["code"], "invalid_argument", "{negative}");
        assert_eq!(
            negative["error"],
            "expected_rev must be a non-negative integer"
        );
        let missing = call("context.get", json!({"handle": "missing", "key": "k"}));
        assert_eq!(missing["ok"], false);
        assert_eq!(missing["code"], "invalid_argument", "{missing}");
        call("handle.close", json!({"handle": handle}));
    }

    #[test]
    fn secret_policy_refusals_carry_a_code() {
        let masker = call("security.masker.create", json!({}));
        let handle = masker["data"]["handle"].as_str().unwrap().to_string();
        let forged = call(
            "security.masker.unmask_nested_host",
            json!({"handle": handle, "fail_closed": true, "value": ["[SECRET:forged-token]"]}),
        );
        assert_eq!(forged["code"], "security_policy_violation", "{forged}");
        assert!(forged["error"]
            .as_str()
            .unwrap()
            .starts_with("SecurityPolicyError: Forged or unissued secret reference"));
        assert_eq!(forged["details"]["message"], forged["error"]);
        call("handle.close", json!({"handle": handle}));
    }

    #[test]
    fn eval_case_id_keeps_an_explicit_id() {
        let derived = call("eval.case_id", json!({"text": "hello"}));
        assert_eq!(
            call("eval.case_id", json!({"text": "hello", "id": ""}))["data"]["id"],
            derived["data"]["id"]
        );
        assert_eq!(
            call("eval.case_id", json!({"text": "hello", "id": "case-1"}))["data"]["id"],
            "case-1"
        );
    }
}

#[cfg(test)]
mod schema_provider_normalize_tests {
    use serde_json::{json, Value};

    #[test]
    fn minify_applies_schema_minify_before_stripping_provider_annotations() {
        let schema = json!({"type": "object", "description": "Arguments", "properties": {
            "q": {"type": "string", "description": "Query"}}});
        let call = |payload: Value| -> Value {
            serde_json::from_str(&super::ish_invoke_json(
                "schema.provider.normalize",
                &payload.to_string(),
            ))
            .unwrap()
        };
        let minified = call(json!({"schema": schema, "minify": true}));
        let expected =
            super::ish_invoke_json("schema.minify", &json!({"schema": schema}).to_string());
        let expected: Value = serde_json::from_str(&expected).unwrap();
        assert_eq!(minified["data"]["schema"], expected["data"]["schema"]);
        assert_eq!(call(json!({"schema": schema}))["data"]["schema"], schema);
    }
}

#[cfg(test)]
mod object_store_capacity_tests {
    use serde_json::{json, Value};

    #[test]
    fn a_payload_over_capacity_fails_and_gets_no_reference() {
        let call = |operation: &str, payload: Value| -> Value {
            serde_json::from_str(&super::ish_invoke_json(operation, &payload.to_string())).unwrap()
        };
        let table = call("data.object.create", json!({"capacity_bytes": 3}));
        let handle = &table["data"]["handle"];
        let refused = call(
            "data.object.store",
            json!({"handle": handle, "text": "four"}),
        );
        let text = refused.to_string();
        assert!(text.contains("4 bytes was not stored"), "{text}");
        assert!(!text.contains("$DATA:"), "{text}");
    }
}

#[cfg(test)]
mod model_cascade_normalize_tests {
    use serde_json::{json, Value};

    #[test]
    fn a_null_provider_is_a_type_error() {
        let envelope: Value = serde_json::from_str(&super::ish_invoke_json(
            "model.cascade.normalize",
            &json!({"providers": [{"model": "gpt-4o"}, null]}).to_string(),
        ))
        .unwrap();
        assert_eq!(envelope["code"], "invalid_type");
        assert_eq!(
            envelope["details"]["message"],
            "ModelCascade members must be Rust-backed provider models"
        );
    }
}

#[cfg(test)]
mod subagent_guard_enforce_tests {
    use super::ish_invoke_json;
    use serde_json::{json, Value};

    fn guard(request: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(
            "subagent.guard.check",
            &request.to_string(),
        ))
        .unwrap()
    }

    #[test]
    fn an_enforced_refusal_is_the_coded_error_agent_run_reports() {
        let cycle = json!({"target_agent": "lead", "depth": 1, "max_depth": 3, "chain": ["lead"]});
        assert_eq!(guard(cycle.clone())["data"]["allowed"], false);
        let mut enforced = cycle;
        enforced["enforce"] = json!(true);
        let refused = guard(enforced);
        assert_eq!(refused["code"], "subagent_cycle");
        assert_eq!(
            refused["error"],
            "Circular subagent delegation detected: lead"
        );
        assert_eq!(refused["details"]["target_agent"], "lead");
        let deep = guard(json!({"target_agent": "b", "depth": 2, "max_depth": 2,
                                "chain": ["a"], "enforce": true}));
        assert_eq!(deep["code"], "subagent_depth_exceeded");
        assert_eq!(deep["details"]["max_depth"], 2);
        let allowed = guard(json!({"target_agent": "b", "depth": 0, "max_depth": 2,
                                   "chain": ["a"], "enforce": true}));
        assert_eq!(allowed["data"]["allowed"], true);
        assert_eq!(
            guard(
                json!({"target_agent": "b", "depth": 0, "max_depth": 2, "chain": [], "enforce": 1})
            )["code"],
            "invalid_type"
        );
    }
}

#[cfg(test)]
mod trace_line_tests {
    /// Operations traced from many threads at once (a stream's pulls beside its run) must stay
    /// whole lines: a line written in pieces left rows with an empty operation name, which the
    /// fault-injection sweep then failed to attribute.
    #[test]
    fn a_request_text_is_written_only_for_a_trace_that_is_on() {
        super::trace_request_to(None, "op", || -> String {
            panic!("no trace asks for the text")
        });
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("trace");
        let caller = std::thread::current().id();
        super::trace_request_to(Some(&path), "op", || {
            // what the trace allocates is not counted as what the call allocates
            assert_ne!(std::thread::current().id(), caller);
            r#"{"a": 1}"#.to_string()
        });
        assert_eq!(std::fs::read_to_string(path).unwrap(), "op\t{\"a\":1}\n");
    }

    #[test]
    fn a_trace_lists_registered_handlers_as_a_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.tsv");
        super::append_trace_line(
            &path,
            "agent.request.layer",
            r#"{"layers":[null,{"registered_handlers":["b","a","b"],"other":["z","y"]},{"handle":"h"}]}"#,
        );
        let text = std::fs::read_to_string(&path).unwrap();
        // The set is sorted and listed once; every other list keeps its order.
        assert!(
            text.contains(r#""registered_handlers":["a","b"]"#),
            "{text}"
        );
        assert!(text.contains(r#""other":["z","y"]"#), "{text}");
    }

    #[test]
    fn concurrent_trace_lines_stay_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.tsv");
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    for row in 0..200 {
                        let payload = format!(
                            r#"{{"thread":{thread},"row":{row},"pad":"{}"}}"#,
                            "x".repeat(512)
                        );
                        super::append_trace_line(path, "agent.stream.advance", &payload);
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 8 * 200);
        for line in lines {
            let (op, payload) = line.split_once('\t').expect("operation<TAB>payload");
            assert_eq!(op, "agent.stream.advance");
            serde_json::from_str::<serde_json::Value>(payload).expect("whole JSON payload");
        }
    }
}

#[cfg(test)]
mod credential_redirect_tests {
    use super::{
        global_registry, handles::MAX_OTEL_EXPORTS_IN_FLIGHT, ish_invoke_json,
        REMOTE_AGENT_MAX_RESPONSE_BYTES,
    };
    use serde_json::{json, Value};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A local server answering every request with `response`: its port, how many requests
    /// it took (counted before it answers), and a signal per request.
    fn serve(response: String) -> (u16, Arc<AtomicUsize>, mpsc::Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let (seen, requests) = mpsc::channel();
        let counted = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                // The head, then the body its Content-Length names.
                let body_start = loop {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break None,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(end + 4);
                    }
                };
                let Some(body_start) = body_start else {
                    continue;
                };
                let head = String::from_utf8_lossy(&request[..body_start]).to_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while request.len() < body_start + length {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = seen.send(());
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (port, hits, requests)
    }

    /// A server that answers 307 to `localhost` on a second local server, and that second one.
    fn redirect_to_second_server() -> (u16, mpsc::Receiver<()>, u16, Arc<AtomicUsize>) {
        let (target, target_hits, _) = serve(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\
             Connection: close\r\n\r\n{}"
                .to_string(),
        );
        let (port, _, requests) = serve(format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://localhost:{target}/elsewhere\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        ));
        (port, requests, target, target_hits)
    }

    #[test]
    fn a_remote_agent_answered_with_a_redirect_fails_and_sends_nothing_to_the_target() {
        let (port, _, target, target_hits) = redirect_to_second_server();
        let result: Value = serde_json::from_str(&ish_invoke_json(
            "remote_agent.run",
            &json!({
                "url": format!("http://127.0.0.1:{port}"),
                "prompt": "hello",
                "api_key": "remote-agent-test-key",
                "timeout": 10,
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(result["ok"], false, "{result}");
        let error = result["error"].as_str().unwrap();
        assert!(error.contains("HTTP 307"), "{error}");
        assert!(
            error.contains(&format!("a redirect to http://localhost:{target};")),
            "{error}"
        );
        assert!(!error.contains("remote-agent-test-key"), "{error}");
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "the redirect target received the request"
        );
    }

    fn run_remote_agent(port: u16) -> Value {
        serde_json::from_str(&ish_invoke_json(
            "remote_agent.run",
            &json!({
                "url": format!("http://127.0.0.1:{port}"),
                "prompt": "hello",
                "timeout": 30,
            })
            .to_string(),
        ))
        .unwrap()
    }

    /// A remote agent and a page that cannot be reached fail with the reason, not only with the
    /// kind of failure the HTTP client's own text names.
    #[test]
    fn a_failed_connection_names_its_cause_for_a_remote_agent_and_a_page_fetch() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let page: Value = serde_json::from_str(&ish_invoke_json(
            "web.fetch_page",
            &json!({"url": format!("http://127.0.0.1:{port}/page"), "allow_private_hosts": true})
                .to_string(),
        ))
        .unwrap();
        for (result, url) in [
            (
                run_remote_agent(port),
                format!("(http://127.0.0.1:{port}/…)"),
            ),
            (page, format!("(http://127.0.0.1:{port}/page)")),
        ] {
            let text = result.to_string();
            let (_, cause) = text
                .split_once(&format!("{url}: client error (Connect): "))
                .unwrap_or_else(|| panic!("no cause: {text}"));
            assert!(cause.contains("os error"), "{text}");
        }
    }

    /// A failed response's error quotes only the start of its body.
    #[test]
    fn a_remote_agent_error_quotes_only_the_start_of_the_body() {
        let body = format!("{}{}", "é".repeat(300), "x".repeat(10_000));
        let (port, _, _) = serve(format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        let result = run_remote_agent(port);
        assert_eq!(result["ok"], false, "{result}");
        let error = result["error"].as_str().unwrap();
        assert!(error.starts_with("RemoteAgent error (500): éé"), "{error}");
        assert!(error.len() < 700, "{} bytes", error.len());
        assert!(error.ends_with("… (truncated)"), "{error}");
    }

    /// A response over the limit is an error, whether its length is declared or not.
    #[test]
    fn a_remote_agent_response_over_the_limit_is_refused() {
        let declared = serve(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{{}}",
            REMOTE_AGENT_MAX_RESPONSE_BYTES + 1
        ));
        let streamed = serve(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n\"{}\"",
            "x".repeat(REMOTE_AGENT_MAX_RESPONSE_BYTES)
        ));
        for port in [declared.0, streamed.0] {
            let result = run_remote_agent(port);
            assert_eq!(result["ok"], false, "{port}");
            let error = result["error"].as_str().unwrap();
            assert!(
                error.contains("larger than 8388608 bytes"),
                "{}",
                &error[..error.len().min(200)]
            );
        }
    }

    #[test]
    fn an_otel_export_answered_with_a_redirect_sends_nothing_to_the_target() {
        let (port, requests, _, target_hits) = redirect_to_second_server();
        let created: Value = serde_json::from_str(&ish_invoke_json(
            "otel.exporter.create",
            &json!({
                "endpoint": format!("http://127.0.0.1:{port}/v1/traces"),
                "headers": {"x-api-key": "otel-test-key"},
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(created["ok"], true, "{created}");
        let handle = created["data"]["handle"].as_str().unwrap().to_string();
        let in_flight = global_registry()
            .otel_exporters
            .get(&handle)
            .unwrap()
            .lock()
            .in_flight
            .clone();
        let recorded: Value = serde_json::from_str(&ish_invoke_json(
            "otel.exporter.on_lifecycle",
            &json!({
                "handle": handle,
                "request": {
                    "event": "after_model",
                    "context": {
                        "trace_id": "trace-redirect", "span_id": "span-redirect",
                        "entity_type": "model", "entity_name": "fixture-model",
                        "duration_ms": 1.0, "input_payload": "request", "output_payload": "response"
                    }
                }
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(recorded["data"]["recorded"], true, "{recorded}");
        requests
            .recv_timeout(Duration::from_secs(10))
            .expect("the exporter's endpoint received the export");
        // The export holds a permit until it has finished, redirect included.
        let deadline = Instant::now() + Duration::from_secs(10);
        while in_flight.available_permits() < MAX_OTEL_EXPORTS_IN_FLIGHT {
            assert!(Instant::now() < deadline, "the export never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "the redirect target received the export"
        );
    }
}

#[cfg(test)]
mod thread_start_error_tests {
    #[test]
    fn a_thread_that_cannot_start_is_a_coded_failure() {
        let name = "ish-test-thread";
        let _refused = super::test_pause::refuse_threads(name);
        let refused = super::spawn_thread(name, || ()).unwrap_err();
        for error in [
            refused.clone(),
            format!("Storage connector error: {refused}"),
        ] {
            let envelope = super::error_envelope(error.clone());
            assert_eq!(envelope["code"], "unclassified_error", "{envelope}");
            assert_eq!(
                envelope["details"]["kind"], "thread_unavailable",
                "{envelope}"
            );
            assert_eq!(envelope["error"], error.as_str());
        }
        let other = super::error_envelope("failed to start the server".into());
        assert_eq!(other["details"], serde_json::json!({}));
    }
}

#[cfg(test)]
mod run_jobs_tests {
    use super::{global_registry, RunJobs, LOOKED};

    /// The end of a run looks at the sandboxes its calls used, however many are open.
    #[test]
    fn the_end_of_a_run_looks_only_at_the_sandboxes_it_used() {
        let shell = crate::caps::shell::resolve_shell();
        if !(shell.is_file() && shell.to_string_lossy().contains("bash")) {
            assert!(std::env::var_os("CI").is_none(), "bash is missing");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut used = None;
        let opened: Vec<String> = (0..50)
            .map(|n| {
                let mut cfg = crate::caps::jobs::JobsConfig::new(dir.path().join("jobs"), false);
                cfg.cache_dir = Some(dir.path().join("cache"));
                let jobs = crate::caps::jobs::JobController::new(cfg);
                let sandbox = crate::sandbox::LocalSandbox::new(&dir.path().to_string_lossy())
                    .with_job_controller(jobs.clone());
                let handle = format!("sb_run_{n}");
                global_registry()
                    .sandboxes
                    .insert(handle.clone(), sandbox.into());
                used.get_or_insert(jobs);
                handle
            })
            .collect();
        let jobs = used.unwrap();
        let run = RunJobs::begin();
        let out = dir.path().join("c1.out");
        super::run_on_shared_ffi_runtime(run.scope(async {
            let request =
                crate::caps::jobs::CallRequest::bash("c1", "true", shell.clone(), dir.path(), out);
            jobs.run_call(request).await
        }))
        .unwrap()
        .unwrap();
        let before = LOOKED.with(|looked| looked.get());
        let (listed, left) = run.finish(false);
        assert_eq!(LOOKED.with(|looked| looked.get()) - before, 1);
        assert!(listed.is_empty() && left.is_none(), "{listed:?} {left:?}");
        for handle in opened {
            global_registry().sandboxes.remove(&handle);
        }
    }
}

#[cfg(test)]
mod lone_surrogate_tests {
    use super::{invalid_json, replace_lone_surrogates};

    #[test]
    fn a_lone_surrogate_is_refused_in_the_same_words_wherever_it_is() {
        for text in [
            r#""\ud800""#,
            r#"{"a":"é","b":"x\ud800y"}"#,
            r#""\udc00""#,
            r#"["\ud800\u0041"]"#,
        ] {
            let error = serde_json::from_str::<serde_json::Value>(text).unwrap_err();
            assert_eq!(
                invalid_json(&error),
                "Invalid JSON payload: a text holds a lone surrogate, which is not Unicode",
                "{text}"
            );
        }
    }

    #[test]
    fn only_surrogates_without_a_partner_are_replaced() {
        assert_eq!(
            replace_lone_surrogates(r#"a\ud800b\udc00\ud83d\ude00\\ud800\n\u00e9\ud800"#),
            r#"a\ufffdb\ufffd\ud83d\ude00\\ud800\n\u00e9\ufffd"#
        );
    }
}

#[cfg(test)]
mod unreadable_member_tests {
    use super::*;

    #[test]
    fn a_run_with_an_unreadable_member_is_refused_before_the_model() {
        let registry = UniversalHandleRegistry::default();
        for (member, value, named, code) in [
            (
                "data_plane_policy",
                json!({"default_mode": "deny"}),
                "data_plane_policy.rules",
                "invalid_argument",
            ),
            (
                "known_secrets",
                json!(["sk-live-example", 12345]),
                "known_secrets[1]",
                "invalid_type",
            ),
            (
                "max_total_tokens",
                json!(100_000.0),
                "max_total_tokens",
                "invalid_type",
            ),
        ] {
            // No model is configured: reaching it would end the run with `auth_required` or a reply.
            let mut args = json!({"user_prompt": "hi"});
            args[member] = value;
            let error = run_agent(
                &args,
                &registry,
                None,
                None,
                None,
                None,
                None,
                None,
                HostRunExtras::default(),
            )
            .expect_err("the run is refused");
            let envelope = error_envelope(error);
            assert_eq!(envelope["code"], code, "{envelope}");
            let message = envelope["error"].as_str().unwrap_or_default();
            assert!(message.contains(named), "{message}");
            assert!(!message.contains("sk-live-example"), "{message}");
        }
    }

    #[test]
    fn a_fleet_or_job_member_that_is_not_text_is_refused() {
        let error = async_jobs::member_text(&json!({"prompt": 3}), "prompt").unwrap_err();
        assert_eq!(error_envelope(error)["code"], "invalid_argument");
        assert_eq!(
            async_jobs::member_text(&json!({"prompt": null}), "prompt"),
            Ok(None)
        );
    }
}
