//! Public SDK probes of 0.2.1: usage across nested runs, attempts on stream chunks and refused chunks. Each reports one
//! `<kind>_results` object observed through the public surface (the case descriptions in cases.json say what each observes).

use crate::host::{self, InvokeError};
use ish_harness::errors::Error;
use ish_harness::types::{
    AsyncFleetDrainRequest, AsyncJob, HostModelRequest, ModelResponse, ToolCall,
};
use ish_harness::{
    Agent, Cancellation, Context, ContextOptions, Fleet, FleetOptions, ModelChunks, Persistence,
    PersistenceOptions, Subagent,
};
use parking_lot::{Condvar, Mutex};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn prompt_of(case: &Value) -> String {
    case["user_prompt"]
        .as_str()
        .unwrap_or("Return the expected response.")
        .to_string()
}

fn mock_url() -> Result<String, InvokeError> {
    std::env::var("ISH_CONFORMANCE_MOCK_URL")
        .map_err(|_| InvokeError::new("ISH_CONFORMANCE_MOCK_URL is not set"))
}

/// A host model answer that reports its own prompt tokens (no completion tokens, so total equals prompt).
fn usage_reply(
    content: Option<&str>,
    prompt_tokens: i64,
    tool_call: Option<ToolCall>,
) -> ModelResponse {
    let reply = ModelResponse::new()
        .prompt_tokens(prompt_tokens)
        .completion_tokens(0);
    match (tool_call, content) {
        (Some(call), _) => reply.tool_calls([call]),
        (None, Some(text)) => reply.content(text),
        (None, None) => reply,
    }
}

fn usage_error(error: &Error) -> Value {
    json!({"ok": false, "code": error.code(),
        "total_tokens": host::raw_details(error).get("total_tokens").cloned().unwrap_or(Value::Null)})
}

/// A one-shot event: `wait` returns once it is set or after the cap.
#[derive(Default)]
struct Event {
    state: Mutex<bool>,
    changed: Condvar,
}

impl Event {
    fn set(&self) {
        *self.state.lock() = true;
        self.changed.notify_all();
    }

    fn clear(&self) {
        *self.state.lock() = false;
    }

    fn is_set(&self) -> bool {
        *self.state.lock()
    }

    fn wait(&self, seconds: u64) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut state = self.state.lock();
        while !*state {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let _ = self.changed.wait_for(&mut state, left);
        }
    }
}

// ---- host_subagent_usage ----------------------------------------------------------------------------------------------------

/// The parent delegates once to the host subagent `reviewer` (10 prompt tokens), then answers (10); the subagent's function runs the
/// child as its own Agent with the forwarded `delegation` (7). What the child and the parent report.
fn usage_parent_run(bounded: bool) -> Result<Value, InvokeError> {
    let child = Arc::new(Mutex::new(json!({})));
    let reported = child.clone();
    let reviewer = move |args: serde_json::Map<String, Value>,
                         _cancel: Cancellation|
          -> Result<String, Error> {
        let delegation = args.get("delegation").cloned().unwrap_or(Value::Null);
        let prompt = args
            .get("prepared_prompt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let agent = Agent::new()
            .name("reviewer")
            .model_handler(|_request: HostModelRequest, _chunks: ModelChunks| {
                Ok(usage_reply(Some("child done"), 7, None))
            })
            .delegation(delegation);
        match agent.run(prompt) {
            Ok(result) => {
                *reported.lock() = json!({"ok": true, "prompt_tokens": result.prompt_tokens});
                Ok(result.content)
            }
            Err(error) => {
                *reported.lock() = usage_error(&error);
                Err(error)
            }
        }
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let mut parent = Agent::new()
        .model_handler(move |_request: HostModelRequest, _chunks: ModelChunks| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                let call = ToolCall::new().id("call_1").name("task").arguments(
                    json!({"subagent_name": "reviewer", "prompt": "Review"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                Ok(usage_reply(None, 10, Some(call)))
            } else {
                Ok(usage_reply(Some("parent done"), 10, None))
            }
        })
        .subagents([Subagent::new("reviewer", "Reviews", reviewer)]);
    if bounded {
        parent = parent.max_total_tokens(15).on_budget_exceeded("raise");
    }
    let outcome = parent.run("Review the API");
    let child = child.lock().clone();
    Ok(match outcome {
        Ok(result) => json!({"content": result.content, "prompt_tokens": result.prompt_tokens,
            "total_tokens": result.total_tokens, "child": child}),
        Err(error) => json!({"error_code": error.code(), "child": child}),
    })
}

/// A host subagent's run counts in the delegating run's totals, and the delegating run's budget bounds it.
pub fn host_subagent_usage(_case: &Value) -> Result<Value, InvokeError> {
    Ok(json!({"unbounded": usage_parent_run(false)?, "bounded": usage_parent_run(true)?}))
}

// ---- fleet_job_usage --------------------------------------------------------------------------------------------------------

fn usage_counts(counts: Option<&Value>) -> Value {
    match counts {
        None | Some(Value::Null) => Value::Null,
        Some(counts) => {
            let mut out = serde_json::Map::new();
            for key in [
                "prompt_tokens",
                "completion_tokens",
                "reasoning_tokens",
                "total_tokens",
            ] {
                out.insert(
                    key.to_string(),
                    counts.get(key).cloned().unwrap_or(Value::Null),
                );
            }
            Value::Object(out)
        }
    }
}

fn usage_job(job: Option<&AsyncJob>) -> Result<Value, InvokeError> {
    let usage = match job.and_then(|job| job.usage.as_ref()) {
        Some(usage) => Some(host::to_json(usage)?),
        None => None,
    };
    Ok(json!({
        "status": job.map(|job| job.status.clone()),
        "result": job.and_then(|job| job.result.clone()),
        "total": usage.as_ref().map_or(Value::Null, |usage| usage_counts(usage.get("total"))),
        "in_launching_run": usage.as_ref().map_or(Value::Null, |usage| usage_counts(usage.get("in_launching_run"))),
    }))
}

/// The fleet of one `worker` subagent whose function runs two nested runs with the job's `delegation` (7, then 5 prompt tokens).
fn worker_fleet(
    first_done: Arc<Event>,
    parent_returned: Arc<Event>,
    wait: Arc<AtomicBool>,
    carried: Arc<parking_lot::Mutex<Value>>,
) -> Result<Fleet, Error> {
    let worker = move |args: serde_json::Map<String, Value>,
                       _cancel: Cancellation|
          -> Result<String, Error> {
        let delegation = args.get("delegation").cloned().unwrap_or(Value::Null);
        *carried.lock() = json!({"depth": delegation["depth"], "max_depth": delegation["max_depth"],
            "chain": delegation["chain"]});
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let nested = |tokens: i64| {
            Agent::new()
                .name("worker")
                .model_handler(move |_request: HostModelRequest, _chunks: ModelChunks| {
                    Ok(usage_reply(
                        Some(&format!("part of {tokens}")),
                        tokens,
                        None,
                    ))
                })
                .delegation(delegation.clone())
        };
        nested(7).run(prompt.clone())?;
        first_done.set();
        if wait.load(Ordering::SeqCst) {
            // The mock holds the launching run's last answer until this signal (case: wait_for_signal).
            let failed = |message: String| Error::new(message, None, serde_json::Map::new(), None);
            let base = mock_url().map_err(|error| failed(error.message))?;
            crate::http_get_body(&format!("{base}/__signal/first_run_done")).map_err(failed)?;
            parent_returned.wait(30);
        }
        nested(5).run(prompt)?;
        Ok("job done".to_string())
    };
    Fleet::new(
        [Subagent::new("worker", "Works", worker)],
        FleetOptions::new(),
    )
}

fn drain_30(fleet: &Fleet) -> Result<(), Error> {
    fleet.drain_with(AsyncFleetDrainRequest::new().timeout_seconds(30.0))?;
    Ok(())
}

/// A fleet job whose function runs two nested runs with the job's `delegation`. Launched by the host outside any run, all of it is the
/// job's own. Launched by a run (its `launch_subagent` tool, from async_fleet.tool_definitions; the run's model is the mock, whose second
/// answer waits `delay_seconds`), the job's first nested run finishes while that run lasts and counts in its totals; the second runs after
/// it returned.
pub fn fleet_job_usage(case: &Value) -> Result<Value, InvokeError> {
    let first_done = Arc::new(Event::default());
    let parent_returned = Arc::new(Event::default());
    let wait = Arc::new(AtomicBool::new(false));
    // The delegation the last job received, without its usage scope.
    let carried = Arc::new(parking_lot::Mutex::new(Value::Null));

    let outside = worker_fleet(
        first_done.clone(),
        parent_returned.clone(),
        wait.clone(),
        carried.clone(),
    )?;
    let outside_form = (|| -> Result<Value, InvokeError> {
        let launched = outside.launch("worker", "work")?;
        let job_id = launched
            .job
            .as_ref()
            .map(|job| job.job_id.clone())
            .unwrap_or_default();
        drain_30(&outside)?;
        let listed = outside.list()?;
        let got = outside.get(job_id)?;
        let mut form = usage_job(got.as_ref())?;
        form["listed_equals_get"] =
            json!(host::to_json(listed.first())? == host::to_json(got.as_ref())?);
        Ok(form)
    })();
    outside.close()?;
    let outside_form = outside_form?;

    first_done.clear();
    wait.store(true, Ordering::SeqCst);
    let inside = worker_fleet(
        first_done.clone(),
        parent_returned.clone(),
        wait.clone(),
        carried.clone(),
    )?;
    let inside_form = (|| -> Result<Value, InvokeError> {
        let handle = ish_harness::conformance::handle_of_fleet(&inside)?;
        let definitions = host::invoke("async_fleet.tool_definitions", json!({"handle": handle}))?;
        let launch = definitions["tools"]
            .as_array()
            .and_then(|tools| {
                tools
                    .iter()
                    .find(|tool| tool["name"].as_str() == Some("launch_subagent"))
            })
            .cloned()
            .ok_or_else(|| InvokeError::new("the fleet has no launch_subagent tool"))?;
        let model_config = json!({"provider": "openai_chat", "name": "gpt-4.1",
            "base_url": mock_url()?, "api_key": "conformance-test-key"});
        let run = host::invoke(
            "agent.run",
            json!({"name": "lead", "max_depth": 2, "user_prompt": prompt_of(case),
                "model_config": model_config, "tools": [launch]}),
        )?;
        let first_finished_in_run = first_done.is_set();
        parent_returned.set();
        drain_30(&inside)?;
        let listed = inside.list()?;
        let mut form = usage_job(listed.first())?;
        form["parent_prompt_tokens"] = run["prompt_tokens"].clone();
        form["parent_content"] = run["content"].clone();
        form["first_run_finished_while_parent_ran"] = json!(first_finished_in_run);
        form["delegation"] = carried.lock().clone();
        Ok(form)
    })();
    parent_returned.set();
    inside.close()?;
    let inside_form = inside_form?;
    Ok(json!({"launched_outside_a_run": outside_form, "launched_by_a_run": inside_form}))
}

// ---- stream_attempts --------------------------------------------------------------------------------------------------------

/// Agent.stream over the mock (the case's provider), whose first streamed answer fails with a retryable error after one chunk and whose
/// retry answers: the token, reasoning and stream_retry events with their attempt.
pub fn stream_attempts(case: &Value) -> Result<Value, InvokeError> {
    let model_config = json!({
        "provider": case["provider"].as_str().unwrap_or("anthropic"),
        "name": case["root_model"].as_str().unwrap_or("claude-3-5-sonnet"),
        "base_url": mock_url()?, "api_key": "conformance-test-key"});
    let stream = Agent::new()
        .model_config(model_config)
        .stream(prompt_of(case))?;
    let mut events: Vec<Value> = Vec::new();
    let mut content = Value::Null;
    while let Some(event) = stream.next()? {
        let kind = event.event_type.as_str();
        let member = |key: &str| event.data.get(key).cloned().unwrap_or(Value::Null);
        match kind {
            "token" | "reasoning" => events.push(json!({"event_type": kind, "data": event.data,
                "attempt": event.attempt})),
            "stream_retry" => events.push(json!({"event_type": kind,
                "data": {"attempt": member("attempt"), "reason": member("reason"), "status": member("status")},
                "attempt": event.attempt})),
            "done" => content = member("content"),
            _ => {}
        }
    }
    stream.close()?;
    Ok(json!({"events": events, "content": content}))
}

// ---- pinned_close -----------------------------------------------------------------------------------------------------------

/// An explicit close() of a handle a live core object names (a Context the session's agent names) closes it at once, while the session is
/// still open: a raw operation on it fails right after. (A release would wait for the session.)
pub fn pinned_close(_case: &Value) -> Result<Value, InvokeError> {
    let directory = std::env::temp_dir().join(format!("ish-pinned-close-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).map_err(|error| InvokeError::new(error.to_string()))?;
    let model_config = json!({"provider": "openai_chat", "name": "gpt-4.1",
        "base_url": mock_url()?, "api_key": "conformance-test-key"});
    let store = Persistence::new(
        PersistenceOptions::new().path(directory.join("sessions.db").to_string_lossy()),
    )?;
    let context = Context::new(ContextOptions::new())?;
    let session = Agent::new()
        .name("conformance-session")
        .model_config(model_config)
        .persistence(&store)
        .context(&context)
        .start_session()?;
    let after = (|| -> Result<Value, InvokeError> {
        let handle = ish_harness::conformance::handle_of_context(&context)?;
        context.close()?;
        Ok(
            match host::invoke("context.list", json!({"handle": handle})) {
                Ok(_) => json!({"code": null, "error": null}),
                Err(error) => json!({"code": error.code, "error": error.message}),
            },
        )
    })();
    let _ = session.close();
    let _ = store.close();
    let _ = std::fs::remove_dir_all(&directory);
    Ok(json!({"context_after_close": after?}))
}

// ---- chunk_refused ----------------------------------------------------------------------------------------------------------

/// A host model function keeps its chunk sender and answers; a chunk sent after the run ended is refused with chunk_refused, details
/// {status, reason}.
pub fn chunk_refused(_case: &Value) -> Result<Value, InvokeError> {
    let kept: Arc<Mutex<Vec<ModelChunks>>> = Arc::new(Mutex::new(Vec::new()));
    let keeper = kept.clone();
    let agent =
        Agent::new().model_handler(move |_request: HostModelRequest, chunks: ModelChunks| {
            chunks.send("on time")?;
            keeper.lock().push(chunks);
            Ok(ModelResponse::new().content("done"))
        });
    let result = agent.run("go")?;
    let chunks = kept
        .lock()
        .pop()
        .ok_or_else(|| InvokeError::new("the model function was not called"))?;
    Ok(match chunks.send("too late") {
        Err(error) => {
            let details = host::raw_details(&error);
            let member = |key: &str| details.get(key).cloned().unwrap_or(Value::Null);
            json!({"content": result.content, "code": error.code(),
                "details": {"status": member("status"), "reason": member("reason")}})
        }
        Ok(()) => json!({"content": result.content, "code": null, "details": null}),
    })
}
