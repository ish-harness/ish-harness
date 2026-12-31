//! The Rust runner's steps of the handler-concurrency, cancellation-state, async-handler, host-task-cancel and
//! token-release cases (`operation_sequence` steps `handler_overlap`, `handler_cancel_poll`, `async_handler_refusal`,
//! `host_task_cancel`, `token_release`). Every step goes through the typed public SDK; each answers the value its
//! `fields` pick from.

use crate::host::{self, tool_handler, typed, AgentHandlers, InvokeError, ToolHandler};
use crate::wf::{self, Handlers, Step};
use ish_harness::errors::Error;
use ish_harness::Cancellation;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a step waits for something to happen before it reports that it did not.
const PATIENCE: Duration = Duration::from_secs(5);

fn failed(error: Error) -> InvokeError {
    InvokeError::from_error(&error)
}

/// The answer of the step `step` when it is one of this module's steps.
pub fn step(step: &Value) -> Option<Result<Value, InvokeError>> {
    if let Some(spec) = step.get("handler_overlap") {
        return Some(handler_overlap(spec));
    }
    if let Some(spec) = step.get("handler_cancel_poll") {
        return Some(handler_cancel_poll(spec));
    }
    if let Some(spec) = step.get("async_handler_refusal") {
        return Some(async_handler_refusal(spec));
    }
    if step.get("host_task_cancel").is_some() {
        return Some(host_task_cancel());
    }
    if step.get("after_the_end").is_some() {
        return Some(after_the_end());
    }
    if step.get("lazy_close").is_some() {
        return Some(lazy_close());
    }
    if step.get("typed_history").is_some() {
        return Some(typed_history());
    }
    if step.get("failing_model_stream").is_some() {
        return Some(failing_model_stream());
    }
    if step.get("close_warnings").is_some() {
        return Some(close_warnings());
    }
    if step.get("storage_directory").is_some() {
        return Some(storage_directory());
    }
    step.get("token_release")
        .map(|spec| token_release(spec["scenario"].as_str().unwrap_or_default()))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// The handle of a fresh in-memory store.
fn workflow() -> Result<String, InvokeError> {
    let created = host::call("persistence.create", json!({"mode": "memory"})).map_err(failed)?;
    Ok(created["handle"].as_str().unwrap_or_default().to_string())
}

/// A graph of one `map_fan_out` node (or one plain step when `items` is 0) served by the handler `handler`.
fn graph_request(workflow_id: &str, handler: &str, items: usize) -> Value {
    let node = if items == 0 {
        json!({"id": "node", "kind": "step", "handler": handler})
    } else {
        json!({"id": "node", "kind": "map_fan_out", "handler": handler, "items_path": "items",
               "output_key": "mapped", "max_concurrency": items})
    };
    json!({"workflow_id": workflow_id, "initial_state": {"items": (0..items).collect::<Vec<_>>()},
           "graph": {"entry": "node", "max_steps": 5, "nodes": [node], "edges": {"node": ["END"]}}})
}

/// A graph of the step `first` followed by the step `after` (Rust checks the call's token between steps).
fn two_step_request(workflow_id: &str, first: &str, after: &str) -> Value {
    json!({"workflow_id": workflow_id, "initial_state": {},
           "graph": {"entry": "first", "max_steps": 5,
                     "nodes": [{"id": "first", "kind": "step", "handler": first},
                               {"id": "second", "kind": "step", "handler": after}],
                     "edges": {"first": ["second"], "second": ["END"]}}})
}

/// The envelope fields of a failed run: its code.
fn code_of(result: &Result<impl Sized, Error>) -> Value {
    json!(result.as_ref().err().and_then(|error| error.code()))
}

#[derive(Default)]
struct Overlap {
    running: AtomicUsize,
    peak: AtomicUsize,
    served: AtomicUsize,
}

/// A handler that holds for 100 ms and counts how many are inside it together.
fn overlap_handler(overlap: Arc<Overlap>, answer: Value) -> ToolHandler {
    tool_handler(move |_name, _args| Ok(overlap_work(&overlap, &answer)))
}

fn overlap_work(overlap: &Overlap, answer: &Value) -> Value {
    let now = overlap.running.fetch_add(1, Ordering::SeqCst) + 1;
    overlap.peak.fetch_max(now, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(100));
    overlap.running.fetch_sub(1, Ordering::SeqCst);
    overlap.served.fetch_add(1, Ordering::SeqCst);
    answer.clone()
}

/// `handler_overlap`: how many handlers of one call ran together (see the case description).
fn handler_overlap(spec: &Value) -> Result<Value, InvokeError> {
    let items = spec["items"].as_u64().unwrap_or(4) as usize;
    let overlap = Arc::new(Overlap::default());
    let mut reported_bound = Value::Null;
    match spec["call"].as_str().unwrap_or_default() {
        mode @ ("blocking" | "async") => {
            let handle = workflow()?;
            let request = graph_request(&format!("overlap_{mode}"), "probe", items);
            let held = overlap.clone();
            let step: Step =
                wf::step(move |_name, _args| Ok(overlap_work(&held, &json!({"ok": 1}))));
            let outcome = if mode == "blocking" {
                wf::run_graph(&handle, &request, Handlers::Steps(step), None)
            } else {
                runtime().block_on(wf::run_graph_async(
                    &handle,
                    &request,
                    Handlers::Steps(step),
                    None,
                ))
            };
            let _ = host::call("handle.close", json!({"handle": handle}));
            outcome.map_err(failed)?;
        }
        "fleet" => {
            let handlers = BTreeMap::from([(
                "worker".to_string(),
                overlap_handler(overlap.clone(), json!("done")),
            )]);
            let worker = host::subagent("worker", handlers["worker"].clone());
            let mut options = ish_harness::FleetOptions::new();
            if let Some(bound) = spec["max_concurrency"].as_i64() {
                options = options.max_concurrency(bound);
            }
            reported_bound = json!(options.max_concurrency);
            let fleet = ish_harness::Fleet::new([worker], options).map_err(failed)?;
            for index in 0..items {
                fleet
                    .launch("worker", format!("p{index}"))
                    .map_err(failed)?;
            }
            fleet
                .drain_with(typed(json!({"timeout_seconds": 30})).map_err(failed)?)
                .map_err(failed)?;
            let _ = fleet.close();
        }
        other => {
            return Err(InvokeError::new(format!(
                "handler_overlap: unknown call {other}"
            )))
        }
    }
    let peak = overlap.peak.load(Ordering::SeqCst);
    Ok(
        json!({"served": overlap.served.load(Ordering::SeqCst), "peak": peak, "overlapped": peak > 1,
              "reported_bound": reported_bound}),
    )
}

/// Polls `cancel` until it reports cancelled; whether it did within [`PATIENCE`].
fn poll_until_cancelled(cancel: Option<&Cancellation>) -> bool {
    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline {
        if cancel.is_some_and(Cancellation::is_cancelled) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// `handler_cancel_poll`: a synchronous handler cancels the call's Cancellation and polls its own until it flips.
fn handler_cancel_poll(spec: &Value) -> Result<Value, InvokeError> {
    let asynchronous = spec["call"].as_str() == Some("async");
    let handle = workflow()?;
    let request = two_step_request("cancel_poll", "poll", "after");
    let outer = Cancellation::new();
    let observed = Arc::new(AtomicBool::new(false));
    let (call_cancel, seen) = (outer.clone(), observed.clone());
    let (finish, finished) = std::sync::mpsc::channel();
    let step: Step = Arc::new(move |name, _args, cancel| {
        if name == "after" {
            return Ok(json!({"ok": 1}));
        }
        call_cancel.cancel();
        // The call ends at Rust's cancel, which may be before this function returns: poll late, so the read below has to wait for it.
        std::thread::sleep(Duration::from_millis(200));
        seen.store(poll_until_cancelled(Some(cancel)), Ordering::SeqCst);
        let _ = finish.send(());
        Ok(json!({"ok": 1}))
    });
    let outcome = if asynchronous {
        runtime().block_on(wf::run_graph_async(
            &handle,
            &request,
            Handlers::Steps(step),
            Some(&outer),
        ))
    } else {
        wf::run_graph(&handle, &request, Handlers::Steps(step), Some(&outer))
    };
    let _ = finished.recv_timeout(PATIENCE * 2);
    let _ = host::call("handle.close", json!({"handle": handle}));
    Ok(json!({"code": code_of(&outcome), "observed": observed.load(Ordering::SeqCst)}))
}

/// `async_handler_refusal`: an asynchronous handler in a blocking call is refused before it is invoked. Rust's types give a
/// blocking handler no way to return a future, so `returns_awaitable` runs through an asynchronously registered handler too.
fn async_handler_refusal(spec: &Value) -> Result<Value, InvokeError> {
    let kind = spec["handler"].as_str().unwrap_or_default();
    if kind != "registered_async" && kind != "returns_awaitable" {
        return Err(InvokeError::new(format!(
            "async_handler_refusal: unknown handler {kind}"
        )));
    }
    let handle = workflow()?;
    let request = graph_request("async_refusal", "later", 0);
    let invoked = Arc::new(AtomicBool::new(false));
    let seen = invoked.clone();
    let handler = ToolHandler::asynchronous(move |_name, _args, _cancel| {
        seen.store(true, Ordering::SeqCst);
        async { Ok(json!({"ok": 1})) }
    });
    let outcome = wf::run_graph(&handle, &request, Handlers::Fallback(handler), None);
    let _ = host::call("handle.close", json!({"handle": handle}));
    Ok(json!({"code": code_of(&outcome), "invoked": invoked.load(Ordering::SeqCst)}))
}

/// `host_task_cancel`: dropping the in-flight future of an asynchronous call cancels the Rust operation; the running
/// handler sees Rust's cancel.
fn host_task_cancel() -> Result<Value, InvokeError> {
    let handle = workflow()?;
    let request = graph_request("host_task", "wait", 0);
    let started = Arc::new(AtomicBool::new(false));
    let saw = Arc::new(AtomicBool::new(false));
    let (began, seen) = (started.clone(), saw.clone());
    let step: Step = Arc::new(move |_name, _args, cancel| {
        began.store(true, Ordering::SeqCst);
        seen.store(poll_until_cancelled(Some(cancel)), Ordering::SeqCst);
        Ok(json!({"ok": 1}))
    });
    let runtime = runtime();
    runtime.block_on(async {
        let call = wf::run_graph_async(&handle, &request, Handlers::Steps(step), None);
        let running = async {
            while !started.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            _ = call => {}
            _ = running => {}
        }
        // The call's future is dropped here, with its handler running.
    });
    let deadline = Instant::now() + PATIENCE;
    while !saw.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = host::call("handle.close", json!({"handle": handle}));
    Ok(json!({"handler_saw_cancel": saw.load(Ordering::SeqCst)}))
}

fn live_tokens() -> u64 {
    ish_core::ffi::ish_ffi_cancellation_token_live_count()
}

/// Whether the live token count returns to `baseline` within [`PATIENCE`].
fn released(baseline: u64) -> bool {
    let deadline = Instant::now() + PATIENCE;
    while live_tokens() > baseline {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// A stream of one model answer (or of a failing model) on `client`.
fn open_stream(failing: bool) -> Result<ish_harness::AgentStream, Error> {
    let handlers = AgentHandlers {
        model: Some(host::model_handler(move |_request| {
            if failing {
                Err(Error::new(
                    "model failed",
                    None,
                    serde_json::Map::new(),
                    None,
                ))
            } else {
                Ok(json!({"content": "done"}))
            }
        })),
        ..Default::default()
    };
    host::open_stream(json!({"user_prompt": "go"}), handlers, None)
}

/// `after_the_end`: what an object kept past its call, or past its close, answers.
fn after_the_end() -> Result<Value, InvokeError> {
    use ish_harness::types::{
        SideEffectCapabilityTier, TransactionalSideEffectRunRequest, WalMode,
    };
    let persistence =
        ish_harness::Persistence::new(ish_harness::PersistenceOptions::new().mode(WalMode::MEMORY))
            .map_err(failed)?;
    let outer = Cancellation::new();
    let kept = Arc::new(std::sync::Mutex::new(None));
    let keep = kept.clone();
    ish_harness::SideEffect::new(&persistence)
        .execute_with(
            "intent",
            "step",
            "keep",
            SideEffectCapabilityTier::STABLE_IDEMPOTENCY,
            move |_, cancellation| {
                *keep.lock().expect("kept") = Some(cancellation);
                Ok::<bool, Error>(true)
            },
            TransactionalSideEffectRunRequest::new().cancellation(outer.clone()),
        )
        .map_err(failed)?;
    persistence.close().map_err(failed)?;
    let kept = kept
        .lock()
        .expect("kept")
        .clone()
        .expect("the function ran");
    let before = kept.is_cancelled();
    outer.cancel();
    let directory = std::env::var("ISH_CONFORMANCE_STORAGE_DIR").unwrap_or_default();
    let sandbox = ish_harness::Sandbox::new(ish_harness::SandboxOptions::new().root_dir(directory))
        .map_err(failed)?;
    sandbox.close().map_err(failed)?;
    Ok(
        json!({"cancelled_before": before, "cancelled_after": kept.is_cancelled(), "accessor_code": code_of(&sandbox.root_dir())}),
    )
}

/// `lazy_close`: a class closed before its first use is closed (closing twice is fine), and whatever calls it next fails with `handle_closed`.
fn lazy_close() -> Result<Value, InvokeError> {
    let metrics = ish_harness::Metrics::new().map_err(failed)?;
    let first = metrics.close();
    let used = metrics.snapshot();
    let second = metrics.close();
    Ok(
        json!({"first_close_ok": first.is_ok(), "use_code": code_of(&used), "second_close_ok": second.is_ok()}),
    )
}

/// `typed_history`: a run whose history, built from the SDK's own message type, holds a user message with its content never set.
fn typed_history() -> Result<Value, InvokeError> {
    use ish_harness::types::{AgentRunRequest, ChatMessage, ModelResponse};
    let asked = Arc::new(AtomicBool::new(false));
    let seen = asked.clone();
    let agent = ish_harness::Agent::new().model_handler(move |_, _| {
        seen.store(true, Ordering::SeqCst);
        Ok(ModelResponse::new().content("answered"))
    });
    let history = [ChatMessage::new().role("user")];
    let run = agent.run_with("next", AgentRunRequest::new().history(history));
    let code = run
        .err()
        .map_or("none".to_string(), |e| e.code().unwrap_or("unknown").into());
    Ok(json!({"code": code, "model_asked": asked.load(Ordering::SeqCst)}))
}

/// `failing_model_stream`: a streamed run whose model handler fails ends the event loop normally, and result() reports the failure.
fn failing_model_stream() -> Result<Value, InvokeError> {
    let agent = ish_harness::Agent::new().model_handler(|_request, _chunks| {
        Err(ish_harness::errors::Error::new(
            "the model is down",
            None,
            serde_json::Map::new(),
            None,
        ))
    });
    let stream = agent.stream("go").map_err(failed)?;
    let mut loop_code = None;
    loop {
        match stream.next() {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => {
                loop_code = Some(error.code().unwrap_or("unknown").to_string());
                break;
            }
        }
    }
    let result_code = code_of(&stream.result());
    stream.close().map_err(failed)?;
    Ok(
        json!({"loop_ended": loop_code.is_none(), "loop_code": loop_code.as_deref().unwrap_or("none"), "result_code": result_code}),
    )
}

/// `close_warnings`: a sandbox that left nothing running holds no close warnings, before it is closed, after it, and after a second close.
fn close_warnings() -> Result<Value, InvokeError> {
    let directory = std::env::var("ISH_CONFORMANCE_STORAGE_DIR").unwrap_or_default();
    let sandbox = ish_harness::Sandbox::new(ish_harness::SandboxOptions::new().root_dir(directory))
        .map_err(failed)?;
    let before = sandbox.close_warnings().map_err(failed)?;
    sandbox.close().map_err(failed)?;
    let after = sandbox.close_warnings().map_err(failed)?;
    sandbox.close().map_err(failed)?;
    let again = sandbox.close_warnings().map_err(failed)?;
    Ok(
        json!({"before": before.is_none(), "after": after.is_none(), "closed_twice": again.is_none()}),
    )
}

/// `storage_directory`: a Context built over a storage directory answers it from `storage_directory()` right after construction, and one
/// built without a storage directory answers none.
fn storage_directory() -> Result<Value, InvokeError> {
    let directory = std::env::var("ISH_CONFORMANCE_STORAGE_DIR").unwrap_or_default();
    let with_storage = ish_harness::Context::new(
        ish_harness::ContextOptions::new().storage_dir(directory.clone()),
    )
    .map_err(failed)?;
    let without_storage =
        ish_harness::Context::new(ish_harness::ContextOptions::new()).map_err(failed)?;
    let found = with_storage.storage_directory().map_err(failed)?;
    let none = without_storage.storage_directory().map_err(failed)?;
    let _ = with_storage.close();
    let _ = without_storage.close();
    // Rust answers the canonical path: absolute, and the directory it made carries the name asked for.
    let named = found.as_deref().is_some_and(|found| {
        let found = std::path::Path::new(found);
        found.is_absolute() && found.file_name() == std::path::Path::new(&directory).file_name()
    });
    Ok(json!({"directory": named, "no_directory": none.is_none()}))
}

/// `token_release`: the end of a stream, and a close that fails in Rust, leave no native token behind.
fn token_release(scenario: &str) -> Result<Value, InvokeError> {
    let baseline = live_tokens();
    match scenario {
        "last_event" | "error" => {
            let stream = open_stream(scenario == "error").map_err(failed)?;
            while let Ok(Some(_)) = stream.next() {}
            let released = released(baseline); // read at the end of the stream, before any close
            let _ = stream.close();
            Ok(json!({"released": released}))
        }
        "result" => {
            let stream = open_stream(false).map_err(failed)?;
            let _ = stream.result();
            let released = released(baseline);
            let _ = stream.close();
            Ok(json!({"released": released}))
        }
        "close_error" => {
            // There is no client to close first: closing the stream's native handle makes the stream's own close fail.
            let stream = open_stream(false).map_err(failed)?;
            let id = ish_harness::conformance::stream_handle(&stream).map_err(failed)?;
            let _ = host::call("handle.close", json!({"handle": id}));
            let first = stream.close();
            let second = stream.close();
            Ok(
                json!({"released": released(baseline), "close_code": code_of(&first),
                             "second_close_ok": second.is_ok()}),
            )
        }
        other => Err(InvokeError::new(format!(
            "token_release: unknown scenario {other}"
        ))),
    }
}
