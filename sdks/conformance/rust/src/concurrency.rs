//! The Rust runner's steps of the handler-concurrency, cancellation-state, async-handler, host-task-cancel and
//! token-release cases (`operation_sequence` steps `handler_overlap`, `handler_cancel_poll`, `async_handler_refusal`,
//! `host_task_cancel`, `token_release`). Every step goes through the typed public SDK; each answers the value its
//! `fields` pick from.

use crate::host::{self, client, tool_handler, typed, InvokeError};
use ish_harness::{
    AgentHandlers, Cancellation, ClientOptions, DurableWorkflow, DurableWorkflowOptions, Error,
    IshClient, ToolHandler,
};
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
    step.get("token_release")
        .map(|spec| token_release(spec["scenario"].as_str().unwrap_or_default()))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// A durable workflow over a fresh in-memory store, and the store's handle.
fn workflow() -> Result<(DurableWorkflow, String), InvokeError> {
    let created = host::call("persistence.create", json!({"mode": "Memory"})).map_err(failed)?;
    let handle = created["handle"].as_str().unwrap_or_default().to_string();
    Ok((
        DurableWorkflow::borrow(client(), handle.clone(), DurableWorkflowOptions::default()),
        handle,
    ))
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
    tool_handler(move |_name, _args| {
        let now = overlap.running.fetch_add(1, Ordering::SeqCst) + 1;
        overlap.peak.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        overlap.running.fetch_sub(1, Ordering::SeqCst);
        overlap.served.fetch_add(1, Ordering::SeqCst);
        Ok(answer.clone())
    })
}

/// `handler_overlap`: how many handlers of one call ran together (see the case description).
fn handler_overlap(spec: &Value) -> Result<Value, InvokeError> {
    let items = spec["items"].as_u64().unwrap_or(4) as usize;
    let overlap = Arc::new(Overlap::default());
    let mut reported_bound = Value::Null;
    match spec["call"].as_str().unwrap_or_default() {
        mode @ ("blocking" | "async") => {
            let (workflow, handle) = workflow()?;
            let request =
                typed(graph_request(&format!("overlap_{mode}"), "probe", items)).map_err(failed)?;
            let handlers = BTreeMap::from([(
                "probe".to_string(),
                overlap_handler(overlap.clone(), json!({"ok": 1})),
            )]);
            let outcome = if mode == "blocking" {
                workflow.run_graph(request, handlers, None, None)
            } else {
                runtime().block_on(workflow.run_graph_async(request, handlers, None, None))
            };
            let _ = host::call("handle.close", json!({"handle": handle}));
            outcome.map_err(failed)?;
        }
        "fleet" => {
            let handlers = BTreeMap::from([(
                "worker".to_string(),
                overlap_handler(overlap.clone(), json!("done")),
            )]);
            let options = json!({"max_concurrency": spec["max_concurrency"]});
            let fleet = client()
                .open_async_fleet(typed(options).map_err(failed)?, handlers)
                .map_err(failed)?;
            reported_bound = json!(fleet.opened().max_concurrency);
            for index in 0..items {
                let launch =
                    typed(json!({"subagent_name": "worker", "prompt": format!("p{index}")}))
                        .map_err(failed)?;
                fleet.launch(launch).map_err(failed)?;
            }
            fleet
                .drain(typed(json!({"timeout_seconds": 30})).map_err(failed)?)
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
    let (workflow, handle) = workflow()?;
    let request = typed(two_step_request("cancel_poll", "poll", "after")).map_err(failed)?;
    let outer = Cancellation::new();
    let observed = Arc::new(AtomicBool::new(false));
    let (call_cancel, seen) = (outer.clone(), observed.clone());
    let handler = ToolHandler::blocking(move |_name, _args, cancel| {
        call_cancel.cancel();
        seen.store(poll_until_cancelled(cancel), Ordering::SeqCst);
        Ok(json!({"ok": 1}))
    });
    let after = tool_handler(|_name, _args| Ok(json!({"ok": 1})));
    let handlers = BTreeMap::from([("poll".to_string(), handler), ("after".to_string(), after)]);
    let outcome = if asynchronous {
        runtime().block_on(workflow.run_graph_async(request, handlers, None, Some(&outer)))
    } else {
        workflow.run_graph(request, handlers, None, Some(&outer))
    };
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
    let (workflow, handle) = workflow()?;
    let request = typed(graph_request("async_refusal", "later", 0)).map_err(failed)?;
    let invoked = Arc::new(AtomicBool::new(false));
    let seen = invoked.clone();
    let handler = ToolHandler::asynchronous(move |_name, _args, _cancel| {
        seen.store(true, Ordering::SeqCst);
        async { Ok(json!({"ok": 1})) }
    });
    let outcome = workflow.run_graph(
        request,
        BTreeMap::from([("later".to_string(), handler)]),
        None,
        None,
    );
    let _ = host::call("handle.close", json!({"handle": handle}));
    Ok(json!({"code": code_of(&outcome), "invoked": invoked.load(Ordering::SeqCst)}))
}

/// `host_task_cancel`: dropping the in-flight future of an asynchronous call cancels the Rust operation; the running
/// handler sees Rust's cancel.
fn host_task_cancel() -> Result<Value, InvokeError> {
    let (workflow, handle) = workflow()?;
    let request = typed(graph_request("host_task", "wait", 0)).map_err(failed)?;
    let started = Arc::new(AtomicBool::new(false));
    let saw = Arc::new(AtomicBool::new(false));
    let (began, seen) = (started.clone(), saw.clone());
    let handler = ToolHandler::blocking(move |_name, _args, cancel| {
        began.store(true, Ordering::SeqCst);
        seen.store(poll_until_cancelled(cancel), Ordering::SeqCst);
        Ok(json!({"ok": 1}))
    });
    let handlers = BTreeMap::from([("wait".to_string(), handler)]);
    let runtime = runtime();
    runtime.block_on(async {
        let call = workflow.run_graph_async(request, handlers, None, None);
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
fn open_stream(client: &IshClient, failing: bool) -> Result<ish_harness::AgentStream, Error> {
    let mut handlers = AgentHandlers::default();
    handlers.model = Some(host::model_handler(move |_request| {
        if failing {
            Err(Error::new("model failed", None, None, None))
        } else {
            Ok(json!({"content": "done"}))
        }
    }));
    client.agent_stream(
        host::agent_request(json!({"user_prompt": "go"}))?,
        handlers,
        None,
    )
}

/// `token_release`: the end of a stream, and a close that fails in Rust, leave no native token behind.
fn token_release(scenario: &str) -> Result<Value, InvokeError> {
    let baseline = live_tokens();
    match scenario {
        "last_event" | "error" => {
            let stream = open_stream(client(), scenario == "error").map_err(failed)?;
            while let Ok(Some(_)) = stream.next() {}
            let released = released(baseline); // read at the end of the stream, before any close
            let _ = stream.close();
            return Ok(json!({"released": released}));
        }
        "result" => {
            let stream = open_stream(client(), false).map_err(failed)?;
            let _ = stream.result();
            let released = released(baseline);
            let _ = stream.close();
            return Ok(json!({"released": released}));
        }
        "close_error" => {
            let own = IshClient::open(ClientOptions::default()).map_err(failed)?;
            let stream = open_stream(&own, false).map_err(failed)?;
            own.close().map_err(failed)?;
            let first = stream.close();
            let second = stream.close();
            return Ok(
                json!({"released": released(baseline), "close_code": code_of(&first),
                             "second_close_ok": second.is_ok()}),
            );
        }
        other => {
            return Err(InvokeError::new(format!(
                "token_release: unknown scenario {other}"
            )))
        }
    }
    Ok(json!({"released": released(baseline)}))
}
