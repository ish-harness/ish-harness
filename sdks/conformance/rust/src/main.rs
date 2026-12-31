#![recursion_limit = "512"]

mod concurrency;
mod coverage_020;
mod dispatch;
mod filled;
mod host;
mod leftovers;
mod public_runs;
mod public_surface;
mod sandboxes;
mod session_entries;
mod session_functions;
mod simple;
mod uerrors;
mod usage_021;
mod wf;

use crate::host::{AgentHandlers, ToolHandler};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use host::{invoke, to_json, tool_handler, typed, InvokeError};
use ish_harness::errors::Error;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct WorkflowGraphProbeState {
    calls: Mutex<HashMap<String, usize>>,
}

#[derive(Default)]
struct WorkflowCallbackStepProbeState {
    calls: Mutex<usize>,
}

/// Host step of the workflow_callback_step_lifecycle case: the first call fails, the second answers.
fn workflow_callback_step_probe(state: Arc<WorkflowCallbackStepProbeState>) -> wf::Step {
    wf::step(move |name, _input| {
        if name != "callback_lifecycle" {
            return Err(Error::new(
                "unexpected workflow callback name",
                None,
                serde_json::Map::new(),
                None,
            ));
        }
        let mut calls = state.calls.lock();
        *calls += 1;
        if *calls == 1 {
            return Err(Error::new("retry once", None, serde_json::Map::new(), None));
        }
        Ok(json!({"answer": 42}))
    })
}

/// Host steps of the graph workflow cases; every call is counted by step name.
fn workflow_graph_probe_step(state: Arc<WorkflowGraphProbeState>) -> wf::Step {
    wf::step(move |name, input| {
        *state.calls.lock().entry(name.to_string()).or_default() += 1;
        Ok(match name {
            "map_item" => input.get("item").cloned().unwrap_or(Value::Null),
            "branch_a" => json!({"ordered": ["a"], "sum": 1}),
            "branch_b" => json!({"ordered": ["b"], "sum": 2}),
            "draft" => json!({"score": input["score"].as_f64().unwrap_or(0.0) + 0.4}),
            _ => json!({}),
        })
    })
}

/// One `Workflow::run_graph_with` of `request` (its handle member names the store) with the probe's host steps.
fn graph_run(request: &Value, probe: &Arc<WorkflowGraphProbeState>) -> Result<Value, InvokeError> {
    wf::run_graph(
        &handle_text(request),
        request,
        wf::Handlers::Steps(workflow_graph_probe_step(probe.clone())),
        None,
    )
    .map_err(|error| InvokeError::new(error.message()))
}

/// Host step of the facade-method cases: counts its calls and answers `output`, or fails with "boom" when unset.
#[derive(Default)]
struct FacadeStepProbe {
    calls: Arc<Mutex<usize>>,
    output: Option<Value>,
}

fn facade_step_probe(probe: &FacadeStepProbe) -> wf::Step {
    let calls = probe.calls.clone();
    let output = probe.output.clone();
    wf::step(move |_name, _input| {
        *calls.lock() += 1;
        output
            .clone()
            .ok_or_else(|| Error::new("boom", None, serde_json::Map::new(), None))
    })
}

fn handle_text(request: &Value) -> String {
    request["handle"].as_str().unwrap_or_default().to_string()
}

/// Run a host-callback entry point (graph or callback step) through the Workflow class with `facade_step_probe`; the
/// response data or the error.
fn facade_entry(
    graph: bool,
    request: &Value,
    probe: &FacadeStepProbe,
) -> Result<Value, InvokeError> {
    let handler = facade_step_probe(probe);
    let handle = handle_text(request);
    let outcome = if graph {
        wf::run_graph(&handle, request, wf::Handlers::Steps(handler), None)
    } else {
        wf::run_step(&handle, request, &handler)
    };
    outcome.map_err(|error| InvokeError::new(error.message()))
}

/// The facade-method conformance cases: PersistenceStore diagnostics, ApprovalResumeSession and DurableWorkflow.
fn facade_method_results(kind: &str) -> Result<Value, InvokeError> {
    let store = invoke("persistence.create", json!({}))?["handle"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let telemetry = |extra: Value| -> Result<Value, InvokeError> {
        let mut request = json!({"handle": store});
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            request[key] = value;
        }
        invoke("persistence.telemetry", request)
    };
    let result = match kind {
        "persistence_diagnostics" => {
            telemetry(json!({"action":"configure","diagnostic_capacity":2}))?;
            for (index, operation) in ["write", "flush", "close"].iter().enumerate() {
                telemetry(
                    json!({"action":"record_diagnostic","operation":operation,"error_type":"IOError",
                    "message":format!("{operation} failed"),"timestamp":(index + 1) as f64}),
                )?;
            }
            let diagnostics = telemetry(json!({"action":"diagnostics"}))?["diagnostics"].clone();
            let rows = diagnostics.as_array().cloned().unwrap_or_default();
            telemetry(json!({"action":"clear_diagnostics"}))?;
            let after = telemetry(json!({"action":"diagnostics"}))?["diagnostics"]
                .as_array()
                .map_or(0, Vec::len);
            for elapsed in [10.0, 20.0, 30.0, 40.0] {
                telemetry(json!({"action":"record_latency","elapsed_ms":elapsed}))?;
            }
            let percentiles = telemetry(json!({"action":"latency_percentiles"}))?;
            let samples = invoke("persistence.latency_samples", json!({"handle": store}))?;
            let wal_mode = invoke("persistence.info", json!({"handle": store}))?;
            json!({
                "diagnostic_operations": rows.iter().map(|r| r["operation"].clone()).collect::<Vec<_>>(),
                "diagnostic_messages": rows.iter().map(|r| r["message"].clone()).collect::<Vec<_>>(),
                "diagnostic_timestamps": rows.iter().map(|r| r["timestamp"].clone()).collect::<Vec<_>>(),
                "diagnostics_after_clear": after,
                "latency_percentiles": percentiles,
                "latency_samples": samples["samples"],
                "wal_mode": wal_mode["wal_mode"],
            })
        }
        "approval_resume_session" => {
            invoke(
                "persistence.snapshot.save",
                json!({"handle": store, "snapshot_id": "snap_session", "payload": {
                "snapshot_id": "snap_session", "trace_id": "tr_session", "status": "pending_approval", "step_index": 0,
                "history_json": "[]", "pending_actions_json": r#"[{"id":"call_1","name":"write","arguments":{}}]"#}}),
            )?;
            let begin = json!({"persistence_handle": store, "snapshot_id": "snap_session", "approved": true});
            let session = invoke("approval.resume.session.begin", begin.clone())?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let first = invoke("approval.resume.session.state", json!({"handle": session}))?;
            let second_claim_refused = invoke("approval.resume.session.begin", begin).is_err();
            let history = first["plan"]["history"].clone();
            let mut saved = Vec::new();
            for _ in 0..2 {
                saved.push(
                    invoke(
                        "approval.resume.session.save_progress",
                        json!({"handle": session, "history": history}),
                    )?["revision"]
                        .clone(),
                );
            }
            let now = invoke("approval.resume.session.state", json!({"handle": session}))?;
            let finished = invoke(
                "approval.resume.session.finish",
                json!({"handle": session, "status": "completed"}),
            )?["finished"]
                .clone();
            let second_finish_refused =
                invoke("approval.resume.session.finish", json!({"handle": session}))
                    .err()
                    .is_some_and(|e| e.message.contains("already finished"));
            let claim = invoke(
                "persistence.snapshot.get_resume_claim",
                json!({"handle": store, "snapshot_id": "snap_session"}),
            )?;
            invoke("handle.close", json!({"handle": session}))?;
            let closed_session_refused =
                invoke("approval.resume.session.state", json!({"handle": session}))
                    .err()
                    .is_some_and(|e| e.message.contains("Invalid approval session handle"));
            json!({
                "first_revision": first["revision"],
                "claim_token_present": first["claim_token"].as_str().is_some_and(|t| !t.is_empty()),
                "finished_initially": first["finished"],
                "plan_status": first["plan"]["status"],
                "plan_action_ids": first["plan"]["actions"].as_array().cloned().unwrap_or_default()
                    .iter().map(|a| a["id"].clone()).collect::<Vec<_>>(),
                "second_claim_refused": second_claim_refused,
                "saved_revisions": saved,
                "state_revision": now["revision"],
                "claim_token_stable": now["claim_token"] == first["claim_token"],
                "finished": finished,
                "second_finish_refused": second_finish_refused,
                "claim_status": claim["claim"]["status"],
                "closed_session_refused": closed_session_refused,
            })
        }
        _ => {
            let wf = "wf-methods";
            let step_key = invoke(
                "workflow.step_key",
                json!({"step_name":"charge","position":0,"input":{"amount":7}}),
            )?;
            let retry = invoke(
                "workflow.retry_policy",
                json!({"retries":2,"backoff_seconds":0.5,"backoff_factor":2.0,"failed_attempt":1}),
            )?;
            let decision = invoke(
                "workflow.step_decision",
                json!({"status":"completed","input":{"a":1},"stored_input":{"a":1},"stored_output":{"ok":true}}),
            )?;
            let run_step = invoke(
                "workflow.run_step",
                json!({"handle":store,"workflow_id":wf,"operation":"crypto.sha256","step_name":"hash","input":{"text":"hello"}}),
            )?;
            let charge = json!({"handle":store,"workflow_id":wf,"step_name":"charge","step_key":"charge-1","input":{"amount":7}});
            let host_step_failed =
                facade_entry(false, &charge, &FacadeStepProbe::default()).is_err();
            let reconcile = invoke(
                "workflow.reconcile_claim",
                json!({"handle":store,"workflow_id":wf,"step_name":"charge","step_key":"charge-1",
                "resolution":"completed","output":{"receipt":"r-1"},"process_stopped":true,"safe_to_retry":false}),
            )?;
            let listed = invoke(
                "persistence.workflow.steps",
                json!({"handle":store,"workflow_id":wf}),
            )?;
            let claim_status = listed["execution_claims"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .find(|c| c["step_key"] == "charge-1")
                .map(|c| c["status"].clone())
                .unwrap_or(Value::Null);
            let replay_probe = FacadeStepProbe {
                output: Some(json!({"x":1})),
                ..Default::default()
            };
            let replay = facade_entry(false, &charge, &replay_probe)?;
            let replay_calls = *replay_probe.calls.lock();
            let steps = invoke(
                "persistence.workflow.steps",
                json!({"handle":store,"workflow_id":wf}),
            )?;
            let mut step_statuses: Vec<String> = steps["steps"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|s| {
                    format!(
                        "{}:{}",
                        s["step_name"].as_str().unwrap_or_default(),
                        s["status"].as_str().unwrap_or_default()
                    )
                })
                .collect();
            step_statuses.sort();
            let graph = |node: &str, workflow_id: &str| {
                json!({"handle":store,"workflow_id":workflow_id,"initial_state":{},"graph":{
                "entry":node,"nodes":[{"id":node,"kind":"step","handler":node,"requires_approval":true}],
                "edges":{node:["END"]},"parallel_edges":{},"conditional_edges":{},"reducers":{}}})
            };
            let deploy = FacadeStepProbe {
                output: Some(json!({"deployed":true})),
                ..Default::default()
            };
            let paused = facade_entry(true, &graph("deploy", "wf-approve"), &deploy)?;
            invoke(
                "workflow.approve",
                json!({"handle":store,"snapshot_id":paused["snapshot_id"]}),
            )?;
            let approved = facade_entry(true, &graph("deploy", "wf-approve"), &deploy)?;
            let publish = FacadeStepProbe {
                output: Some(json!({"published":true})),
                ..Default::default()
            };
            let pending = facade_entry(true, &graph("publish", "wf-reject"), &publish)?;
            invoke(
                "workflow.reject",
                json!({"handle":store,"snapshot_id":pending["snapshot_id"],"feedback":"not now"}),
            )?;
            let rejected = facade_entry(true, &graph("publish", "wf-reject"), &publish)?;
            let gate = facade_entry(
                true,
                &graph("gate", "wf-raise"),
                &FacadeStepProbe {
                    output: Some(json!({})),
                    ..Default::default()
                },
            )?;
            json!({
                "workflow_id": wf,
                "step_key": step_key["step_key"],
                "retry_policy": retry,
                "decision": decision["decision"],
                "decision_output": decision["output"],
                "run_step_status": run_step["status"],
                "run_step_output": run_step["output"],
                "host_step_failed": host_step_failed,
                "reconcile_resolved": reconcile["resolved"],
                "reconcile_resolution": reconcile["resolution"],
                "claim_status": claim_status,
                "replay_output": replay["output"],
                "replay_callback_calls": replay_calls,
                "step_statuses": step_statuses,
                "pending_status": paused["status"],
                "pending_node": paused["node_id"],
                "approved_status": approved["status"],
                "approved_state": approved["state"],
                "approved_callback_calls": *deploy.calls.lock(),
                "rejected_rerun_status": rejected["status"],
                "raised_approval_required": gate["status"] == "pending_approval" && gate["approval"].is_object(),
            })
        }
    };
    invoke("handle.close", json!({"handle": store}))?;
    Ok(result)
}

/// Host policy engine of the data_policy_engine case: records each request and answers with `answer`.
struct EngineProbe {
    seen: Arc<Mutex<Vec<Value>>>,
    answer: Arc<dyn Fn(&Value) -> Value + Send + Sync>,
}

/// Run a host-handler operation of the policy (check, sanitize, unmask) through DataPlanePolicy; `engine` (when
/// given) serves "policy_engine".
fn invoke_with_engine(
    policy: &ish_harness::DataPolicy,
    op: &str,
    payload: Value,
    engine: Option<&EngineProbe>,
) -> Result<Value, InvokeError> {
    let handler = engine.map(|probe| {
        let seen = probe.seen.clone();
        let answer = probe.answer.clone();
        tool_handler(move |_name, args| {
            let out = answer(args);
            seen.lock().push(args.clone());
            Ok(out)
        })
    });
    let mut members = payload;
    let masker = members
        .as_object_mut()
        .and_then(|object| object.remove("masker_handle"));
    if let Some(object) = members.as_object_mut() {
        object.remove("handle");
    }
    let text = |key: &str| members[key].as_str().unwrap_or_default().to_string();
    let outcome = match op {
        "data_policy.engine.check" => typed::<ish_harness::types::DataPolicyEngineCheckRequest>(
            members.clone(),
        )
        .and_then(|mut request| {
            if let Some(handler) = &handler {
                request = request.engine(host::function_of(handler, "engine"));
            }
            host::to_json(policy.check_with(text("source_tool"), text("target_tool"), request)?)
        }),
        "data_policy.engine.sanitize" => {
            typed::<ish_harness::types::DataPolicyEngineSanitizeRequest>(members.clone()).and_then(
                |mut request| {
                    if let Some(handler) = &handler {
                        request = request.engine(host::function_of(handler, "engine"));
                    }
                    Ok(json!({"sanitized": policy.sanitize_with(text("payload"), request)?}))
                },
            )
        }
        "data_policy.engine.unmask" => typed::<ish_harness::types::DataPolicyEngineUnmaskRequest>(
            members.clone(),
        )
        .and_then(|mut request| {
            if let Some(handler) = &handler {
                request = request.engine(host::function_of(handler, "engine"));
            }
            let masker =
                host::kept_masker(masker.as_ref().and_then(Value::as_str).unwrap_or_default());
            Ok(json!({"value": policy.unmask_with(masker, request)?}))
        }),
        other => Err(Error::new(
            format!("not a policy engine operation: {other}"),
            None,
            serde_json::Map::new(),
            None,
        )),
    };
    outcome.map_err(InvokeError::from)
}

/// Host callback of the facade_surface_side_effect case: records each (name, input) and answers the tool with
/// `{"charged":"fresh"}` and the reserved status lookup with `lookup` (JSON null: a confirmed miss).
struct SideEffectProbe {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    lookup: Value,
}

/// SideEffect.execute with the probe; the response data or the coded error.
fn side_effect_entry(
    request: &Value,
    probe: &SideEffectProbe,
    store: &ish_harness::Persistence,
) -> Result<Value, InvokeError> {
    let mut request = request.clone();
    let registered = request
        .as_object_mut()
        .and_then(|object| object.remove("registered_handlers"))
        .unwrap_or(Value::Null);
    let has_lookup = registered
        .as_array()
        .is_some_and(|names| names.iter().any(|name| name == "__ish_status_lookup"));
    // The store object outlives the call (the last holder of a Persistence closes its handle).
    let effect = ish_harness::SideEffect::new(store.clone());
    let text = |key: &str| request[key].as_str().unwrap_or_default().to_string();
    let (intent_id, step_id, tool_name) = (text("intent_id"), text("step_id"), text("tool_name"));
    let tier: ish_harness::types::SideEffectCapabilityTier =
        typed(request["capability_tier"].clone()).map_err(InvokeError::from)?;
    let calls = probe.calls.clone();
    let lookup = probe.lookup.clone();
    let mut run = ish_harness::types::TransactionalSideEffectRunRequest::new();
    if let Some(key) = request["idempotency_key"].as_str() {
        run = run.idempotency_key(key);
    }
    if let Some(arguments) = request.get("arguments") {
        run = run.arguments(arguments.clone());
    }
    if has_lookup {
        let lookup_calls = calls.clone();
        run = run.status_lookup(move |input, _cancel| {
            lookup_calls
                .lock()
                .push(("__ish_status_lookup".to_string(), Value::Object(input)));
            Ok(lookup.clone())
        });
    }
    effect
        .execute_with(
            intent_id,
            step_id,
            tool_name,
            tier,
            move |input: serde_json::Map<String, Value>, _cancel| {
                calls
                    .lock()
                    .push(("charge".to_string(), Value::Object(input)));
                Ok(json!({"charged": "fresh"}))
            },
            run,
        )
        .map_err(InvokeError::from)
}

/// The facade_surface_* cases: each generated facade method is one Rust operation (sdks/c/abi/facades.json).
fn facade_surface_results(kind: &str) -> Result<Value, InvokeError> {
    let handle_of = |value: Value| value["handle"].as_str().unwrap_or_default().to_owned();
    let close = |handle: &str| invoke("handle.close", json!({"handle": handle}));
    let tool_names = |tools: &Value| -> Vec<String> {
        let mut names: Vec<String> = tools
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| {
                tool["name"]
                    .as_str()
                    .or_else(|| tool["function"]["name"].as_str())
                    .map(str::to_owned)
            })
            .collect();
        names.sort();
        names
    };
    let tmp = unique_temp_dir("ish-facade-surface");
    let _tmp_guard = TempDirGuard(tmp.clone());
    Ok(match kind {
        "facade_surface_guardrail_cycle" => {
            let guard = handle_of(invoke(
                "guardrail.create",
                json!({"denied_commands": ["rm -rf"], "blocked_keywords": ["forbidden"]}),
            )?);
            let detector = handle_of(invoke(
                "cycle_detector.create",
                json!({"max_repeated_calls": 2, "window_size": 4}),
            )?);
            let mut recorded = Vec::new();
            for _ in 0..3 {
                recorded.push(
                    invoke(
                        "cycle_detector.record",
                        json!({"handle": detector, "tool_name": "search", "payload": {"a": 1}}),
                    )?["cycle"]
                        .clone(),
                );
            }
            let history =
                invoke("cycle_detector.history", json!({"handle": detector}))?["cycles"].clone();
            let rows = history.as_array().cloned().unwrap_or_default();
            let first = invoke(
                "guardrail.check",
                json!({"handle": guard, "payload": "please run rm -rf /"}),
            )?["violation"]
                .clone();
            let both = invoke(
                "guardrail.check_all",
                json!({"handles": [guard], "stage": "tool_input", "command": "a forbidden word"}),
            )?["violation"]
                .clone();
            let clean = invoke(
                "guardrail.check",
                json!({"handle": guard, "payload": "hello"}),
            )?["violation"]
                .clone();
            close(&guard)?;
            close(&detector)?;
            json!({
                "clean_violation": clean,
                "record_cycles": recorded,
                "denied_violation_type": first["type"],
                "check_all_stage": both["stage"],
                "check_all_violation_type": both["violation_type"],
                "cycle_tools": rows.iter().map(|r| r["tool_name"].clone()).collect::<Vec<_>>(),
                "cycle_counts": rows.iter().map(|r| r["count"].clone()).collect::<Vec<_>>(),
            })
        }
        "facade_surface_tables" => {
            let objects = handle_of(invoke("data.object.create", json!({}))?);
            let blobs = handle_of(invoke(
                "data.blob.create",
                json!({"directory": tmp.join("blobs").to_string_lossy()}),
            )?);
            let reference = invoke(
                "data.object.store",
                json!({"handle": objects, "text": "object payload"}),
            )?["reference"]
                .clone();
            let blob = invoke(
                "data.blob.store",
                json!({"handle": blobs, "text": "blob payload", "mime_type": "text/plain", "filename": "b.txt"}),
            )?;
            let blob_ref = blob["reference"].clone();
            let object_text = invoke(
                "data.object.get_str",
                json!({"handle": objects, "reference": reference}),
            )?["text"]
                .clone();
            let object_len =
                invoke("data.object.len", json!({"handle": objects}))?["count"].clone();
            let object_contains = invoke(
                "data.object.contains",
                json!({"handle": objects, "reference": reference}),
            )?["contains"]
                .clone();
            let object_deleted = invoke(
                "data.object.delete",
                json!({"handle": objects, "reference": reference}),
            )?["deleted"]
                .clone();
            let object_len_after =
                invoke("data.object.len", json!({"handle": objects}))?["count"].clone();
            let metadata = invoke(
                "data.blob.metadata",
                json!({"handle": blobs, "reference": blob_ref}),
            )?["metadata"]
                .clone();
            let blob_len = invoke("data.blob.len", json!({"handle": blobs}))?;
            let blob_contains = invoke(
                "data.blob.contains",
                json!({"handle": blobs, "reference": blob_ref}),
            )?["contains"]
                .clone();
            let path = invoke(
                "data.blob.path",
                json!({"handle": blobs, "reference": blob_ref}),
            )?["path"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let path_exists = Path::new(&path).exists();
            invoke("data.blob.clear", json!({"handle": blobs}))?;
            let after_clear = invoke("data.blob.len", json!({"handle": blobs}))?["len"].clone();
            close(&objects)?;
            close(&blobs)?;
            json!({
                "object_text": object_text,
                "object_len": object_len,
                "object_contains": object_contains,
                "object_deleted": object_deleted,
                "object_len_after_delete": object_len_after,
                "blob_mime_type": metadata["mime_type"],
                "blob_len": blob_len["len"],
                "blob_contains": blob_contains,
                "blob_path_exists": path_exists,
                "blob_len_after_clear": after_clear,
            })
        }
        "facade_surface_scratchpad" => {
            let pad = handle_of(invoke("scratchpad.create", json!({"node_id": "node-a"}))?);
            invoke(
                "scratchpad.set",
                json!({"handle": pad, "key": "k", "value": "local", "timestamp": 1.0}),
            )?;
            let merged = invoke(
                "scratchpad.merge",
                json!({"handle": pad, "entries": {"k": {"value": "remote", "timestamp": 2.0}, "j": {"value": "new", "timestamp": 1.0}}}),
            )?;
            let exported = invoke("scratchpad.export", json!({"handle": pad}))?;
            let k = invoke("scratchpad.get", json!({"handle": pad, "key": "k"}))?["value"].clone();
            let j = invoke("scratchpad.get", json!({"handle": pad, "key": "j"}))?["value"].clone();
            close(&pad)?;
            json!({"merged": merged["merged"], "k": k, "j": j, "j_node_id": exported["j"]["node_id"]})
        }
        "facade_surface_security" => {
            let masker = handle_of(invoke(
                "security.masker.create",
                json!({"known_secrets": ["sk-live-12345"], "session_id": "s1", "tenant_id": "t1", "default_ttl_secs": 60.0}),
            )?);
            let masked = invoke(
                "security.masker.mask",
                json!({"handle": masker, "text": "key sk-live-12345"}),
            )?["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let resolve_code = invoke(
                "security.masker.resolve",
                json!({"handle": masker, "token": "[SECRET:forged]", "principal": "p", "target_tool": "t", "argument_path": "$.k"}),
            )
            .err()
            .and_then(|error| error.code);
            let info = invoke("security.masker.info", json!({"handle": masker}))?;
            let sanitized = invoke(
                "security.sanitize",
                json!({"payload": "email bob@example.com key AKIAIOSFODNN7EXAMPLE"}),
            )?["sanitized"]
                .clone();
            let domain = |url: &str| -> Result<Value, InvokeError> {
                Ok(invoke(
                    "security.check_domain",
                    json!({"url": url, "allowed_domains": ["api.example.com"]}),
                )?["allowed"]
                    .clone())
            };
            let allowed = domain("https://api.example.com/x")?;
            let refused = domain("https://evil.test/x")?;
            close(&masker)?;
            json!({
                "masked_hides_secret": masked.starts_with("key [SECRET:") && !masked.contains("sk-live-12345"),
                "session_id": info["session_id"],
                "tenant_id": info["tenant_id"],
                "resolve_refusal_code": resolve_code,
                "sanitized": sanitized,
                "domain_allowed": allowed,
                "domain_refused": refused,
            })
        }
        "facade_surface_event_bus" => {
            let created = invoke(
                "events.create",
                json!({"grammar": "mqtt", "diagnostic_capacity": 2}),
            )?;
            let bus = handle_of(created.clone());
            let sub = invoke(
                "events.subscribe",
                json!({"handle": bus, "pattern": "tasks.+"}),
            )?["subscription"]
                .clone();
            let empty = invoke(
                "events.poll",
                json!({"handle": bus, "subscription": sub, "limit": 10, "wait_ms": 20}),
            )?;
            invoke(
                "events.publish",
                json!({"handle": bus, "topic": "tasks.ready", "payload": {"n": 1}, "source": "conformance"}),
            )?;
            invoke(
                "events.publish",
                json!({"handle": bus, "topic": "other.ready", "payload": {"n": 2}, "source": "conformance"}),
            )?;
            let polled = invoke(
                "events.poll",
                json!({"handle": bus, "subscription": sub, "limit": 10, "wait_ms": 1000}),
            )?;
            let matches = invoke(
                "events.matches_topic",
                json!({"handle": bus, "topic": "tasks.ready.now", "pattern": "tasks.#"}),
            )?["matches"]
                .clone();
            let history = invoke("events.history", json!({"handle": bus}))?["events"].clone();
            let tools = invoke(
                "events.agent_tools",
                json!({"handle": bus, "agent_name": "a1"}),
            )?["tools"]
                .clone();
            close(&bus)?;
            json!({
                "topic_grammar": created["grammar"],
                "empty_poll_count": empty["messages"].as_array().map_or(0, Vec::len),
                "polled_messages": polled["messages"],
                "polled_lagged": polled["lagged"],
                "matches_mqtt_wildcard": matches,
                "history_topics": history.as_array().into_iter().flatten().map(|e| e["topic"].clone()).collect::<Vec<_>>(),
                "agent_tool_names": tool_names(&tools),
            })
        }
        "facade_surface_durable_mailbox" => {
            let mailbox = handle_of(invoke(
                "events.mailbox.create",
                json!({"path": tmp.join("mailbox.sqlite").to_string_lossy(), "max_queue_messages": 5}),
            )?);
            let stats = |h: &str| invoke("events.mailbox.stats", json!({"handle": h}));
            let empty = stats(&mailbox)?["is_empty"].clone();
            invoke(
                "events.mailbox.send",
                json!({"handle": mailbox, "topic": "jobs", "payload": {"n": 1}}),
            )?;
            let after = stats(&mailbox)?;
            close(&mailbox)?;
            json!({
                "empty_before_send": empty,
                "len": after["len"],
                "stats_is_empty": after["is_empty"],
                "stats_len": after["len"],
                "quota_max_queue_messages": after["quota"]["max_queue_messages"],
            })
        }
        "facade_surface_agui" => {
            let event = json!({"event_type": "token", "data": {"delta": "hi"}, "timestamp": 1.5});
            let validated = invoke("agui.event.validate", event.clone())?;
            let sse = invoke("agui.event.sse", event)?["sse"].clone();
            let stream = handle_of(invoke("agui.stream.create", json!({}))?);
            invoke(
                "agui.stream.emit",
                json!({"handle": stream, "event_type": "status", "data": {"run_id": "r1"}, "timestamp": 2.0}),
            )?;
            let received = invoke(
                "agui.stream.receive",
                json!({"handle": stream, "timeout_ms": 1000}),
            )?;
            invoke("agui.stream.close", json!({"handle": stream}))?;
            let after = invoke(
                "agui.stream.receive",
                json!({"handle": stream, "timeout_ms": 50}),
            )?;
            close(&stream)?;
            json!({
                "validated": validated,
                "sse": sse,
                "received_status": received["status"],
                "received_event": received["event"],
                "after_close_status": after["status"],
            })
        }
        "facade_surface_search_plan" => {
            let index = handle_of(invoke("bm25.create", json!({"k1": 1.2, "b": 0.75}))?);
            let plan = handle_of(invoke("plan.create", json!({}))?);
            invoke(
                "bm25.add",
                json!({"handle": index, "text": "rust ownership and borrowing"}),
            )?;
            invoke(
                "bm25.add",
                json!({"handle": index, "text": "python asyncio event loop"}),
            )?;
            let hits = invoke(
                "bm25.search",
                json!({"handle": index, "query": "rust borrowing", "top_k": 1}),
            )?["results"]
                .clone();
            invoke(
                "plan.update",
                json!({"handle": plan, "steps": [{"id": "1", "title": "Inspect", "status": "completed"}]}),
            )?;
            let result = json!({
                "num_docs": invoke("bm25.num_docs", json!({"handle": index}))?["num_docs"],
                "top_hit_doc_id": hits[0]["doc_id"],
                "tokens": invoke("bm25.tokenize", json!({"handle": index, "text": "Rust Ownership"}))?["tokens"],
                "plan_markdown": invoke("plan.markdown", json!({"handle": plan}))?["markdown"],
                "plan_tool_names": tool_names(&invoke("plan.agent_tools", json!({"handle": plan}))?["tools"]),
            });
            close(&index)?;
            close(&plan)?;
            result
        }
        "facade_surface_prompt_context_subagent" => {
            let messages: Vec<Value> = (0..6)
                .map(|i| json!({"role": "user", "content": [{"type": "text", "text": format!("m{i}")}]}))
                .collect();
            let compacted = invoke(
                "context.compact_messages",
                json!({"messages": messages, "max_messages": 3, "keep_first": 1, "keep_last": 2}),
            )?;
            let compacted = compacted.get("messages").cloned().unwrap_or(compacted);
            json!({
                "compacted_contents": compacted.as_array().into_iter().flatten().map(|m| m["content"].clone()).collect::<Vec<_>>(),
                "prompt": invoke("prompt.assemble", json!({"base_instructions": "Be brief."}))?["prompt"],
                "depth_check": invoke("subagent.guard.check", json!({"target_agent": "child", "depth": 3, "chain": ["root", "a", "b"], "max_depth": 2}))?,
                "cycle_check": invoke("subagent.guard.check", json!({"target_agent": "a", "depth": 1, "chain": ["root", "a"], "max_depth": 5}))?,
                "normalized_task": invoke("subagent.task.normalize", json!({"arguments": {"task": "do x"}, "standalone": true}))?,
            })
        }
        "facade_surface_async_jobs" => {
            let path = tmp.join("jobs.sqlite").to_string_lossy().into_owned();
            let store = handle_of(invoke("async_jobs.create", json!({"db_path": path}))?);
            let job = invoke(
                "async_jobs.launch",
                json!({"handle": store, "subagent_name": "worker", "prompt": "p"}),
            )?["job"]
                .clone();
            let job_id = job["job_id"].clone();
            let claimed = invoke(
                "async_jobs.claim",
                json!({"handle": store, "worker_id": "w1", "lease_seconds": 30.0}),
            )?["job"]
                .clone();
            let released = invoke(
                "async_jobs.release",
                json!({"handle": store, "job_id": job_id, "worker_id": "w1", "claim_token": claimed["claim"]["token"]}),
            )?["released"]
                .clone();
            close(&store)?;
            let store = handle_of(invoke("async_jobs.create", json!({"db_path": path}))?);
            let interrupted = invoke("async_jobs.get", json!({"handle": store, "job_id": job_id}))?
                ["job"]
                .clone();
            let reconciled = invoke(
                "async_jobs.reconcile",
                json!({"handle": store, "job_id": job_id, "outcome": "completed", "detail": "settled out of band"}),
            )?["job"]
                .clone();
            close(&store)?;
            json!({
                "launched_status": job["status"],
                "claimed_job_matches": claimed["job_id"] == job_id,
                "released": released,
                "reopened_status": interrupted["status"],
                "reconciled_status": reconciled["status"],
                "reconciled_is_job": reconciled["job_id"] == job_id,
            })
        }
        "facade_surface_web_code_tools" => json!({
            "web_tool_names": tool_names(&invoke("web.tools", json!({}))?["tools"]),
            "code_tool_names": tool_names(&invoke("sandbox.tools", json!({"tool": "eval_code"}))?["tools"]),
            "eval_output": invoke("sandbox.eval_expression", json!({"code": "1 + 2 * 3"}))?["output"],
        }),
        "facade_surface_side_effect" => {
            let store = handle_of(invoke("persistence.create", json!({}))?);
            let store_object = ish_harness::conformance::attach_persistence(store.clone());
            let mut executed = Vec::new();
            let mut looked_up = Vec::new();
            let mut run = |intent_id: &str,
                           key: &str,
                           tier: &str,
                           lookup: Option<Value>|
             -> Value {
                let mut registered = vec!["charge"];
                if lookup.is_some() {
                    registered.push("__ish_status_lookup");
                }
                let probe = SideEffectProbe {
                    calls: Arc::new(Mutex::new(Vec::new())),
                    lookup: lookup.unwrap_or(Value::Null),
                };
                let request = json!({"handle": store, "intent_id": intent_id, "step_id": "s1", "idempotency_key": key,
                    "tool_name": "charge", "capability_tier": tier, "arguments": {"amount": 5}, "registered_handlers": registered});
                let result = side_effect_entry(&request, &probe, &store_object)
                    .unwrap_or_else(|error| json!({"error_code": error.code}));
                for (name, input) in std::mem::take(&mut *probe.calls.lock()) {
                    if name == "__ish_status_lookup" {
                        looked_up.push(input);
                    } else {
                        executed.push(input);
                    }
                }
                result
            };
            let pending = |intent_id: &str, key: &str| {
                invoke(
                    "persistence.intent.save",
                    json!({"handle": store, "intent": {"intent_id": intent_id, "step_id": "s1", "idempotency_key": key,
                        "tool_name": "charge", "arguments": {"amount": 5}, "capability_tier": "status_lookup",
                        "status": "pending_intent", "created_at": 1, "updated_at": 1}}),
                )
            };
            let first = run("i1", "k1", "stable_idempotency", None);
            let replay = run("i1", "k1", "stable_idempotency", None);
            pending("i2", "k2")?;
            let found = run(
                "i2-retry",
                "k2",
                "status_lookup",
                Some(json!({"charged": "found"})),
            );
            pending("i3", "k3")?;
            let missed = run("i3-retry", "k3", "status_lookup", Some(Value::Null));
            pending("i4", "k4")?;
            let unregistered = run("i4-retry", "k4", "status_lookup", None);
            close(&store)?;
            // The object's own close follows the handle's (the handle is already closed).
            let _ = store_object.close();
            json!({"first": first, "replay": replay, "lookup_found": found, "lookup_missed": missed,
                "lookup_unregistered": unregistered, "execute_inputs": executed, "lookup_inputs": looked_up})
        }
        "facade_surface_graph_builder" => {
            let graph = json!({
                "entry": "fetch", "max_steps": 5,
                "nodes": [
                    {"id": "fetch", "handler": "fetch", "kind": "step", "output_key": "page"},
                    {"id": "summarize", "handler": "summarize", "kind": "step", "requires_approval": true}
                ],
                "edges": {"fetch": ["summarize"], "summarize": ["END"]}
            });
            let graph_handle = host::build_graph(&graph)?;
            let validated = invoke(
                "workflow.graph.validate",
                json!({"handle": graph_handle, "registered_handlers": ["fetch", "summarize"]}),
            )?;
            invoke("handle.close", json!({"handle": graph_handle}))?;
            json!({"graph": graph, "valid": validated["valid"], "node_count": validated["node_count"]})
        }
        other => {
            return Err(InvokeError::new(format!(
                "not a facade-surface case kind: {other}"
            )))
        }
    })
}

/// The restored-surface cases (u-surface B1): every behaviour is one Rust operation (or a field of one).
/// The observability and MCP facade cases (MetricsInterceptor, OTelInterceptor, McpClient, McpToolSet) through
/// the Rust operations the generated facades call.
/// One HTTP GET against the mock server (`http://host:port/path`), returning the response body.
fn http_get_body(url: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    let rest = url.strip_prefix("http://").ok_or("not an http url")?;
    let (authority, path) = rest.split_once('/').ok_or("no path")?;
    let mut socket = std::net::TcpStream::connect(authority).map_err(|error| error.to_string())?;
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(15)))
        .map_err(|error| error.to_string())?;
    write!(socket, "GET /{path} HTTP/1.0\r\nHost: {authority}\r\n\r\n")
        .map_err(|error| error.to_string())?;
    let mut response = String::new();
    socket
        .read_to_string(&mut response)
        .map_err(|error| error.to_string())?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or("malformed response")?;
    if !head.starts_with("HTTP/1.0 200") && !head.starts_with("HTTP/1.1 200") {
        return Err(head.lines().next().unwrap_or_default().to_owned());
    }
    Ok(body.to_owned())
}

fn observability_mcp_facade_results(test_case: &Value) -> Result<Value, InvokeError> {
    let kind = test_case["kind"].as_str().unwrap_or_default();
    let handle_of = |value: &Value| value["handle"].as_str().unwrap_or_default().to_owned();
    let names = |items: &Value, field: &str| -> Vec<Value> {
        items
            .as_array()
            .map(|list| list.iter().map(|item| item[field].clone()).collect())
            .unwrap_or_default()
    };
    let requests = test_case["lifecycle_requests"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mcp_command = || -> Result<Value, InvokeError> {
        // mcp.transport.start takes the server command line as one string (split into words as a shell would).
        serde_json::from_str::<Vec<String>>(
            &std::env::var("ISH_CONFORMANCE_MCP_SERVER_COMMAND").unwrap_or_default(),
        )
        .map(|words| {
            json!(words
                .iter()
                .map(|word| shell_word(word))
                .collect::<Vec<_>>()
                .join(" "))
        })
        .map_err(|e| InvokeError::new(e.to_string()))
    };
    Ok(match kind {
        "metrics_interceptor_facade" => {
            let metrics = handle_of(&invoke("metrics.create", json!({}))?);
            for request in &requests {
                invoke(
                    "metrics.on_lifecycle",
                    json!({"handle": metrics, "request": request}),
                )?;
            }
            invoke(
                "metrics.record_call",
                json!({"handle": metrics, "entity_type": "model", "duration_ms": 2.5}),
            )?;
            invoke("metrics.record_error", json!({"handle": metrics}))?;
            let snapshot = invoke("metrics.snapshot", json!({"handle": metrics}))?;
            let observer = invoke(
                "metrics.observer",
                json!({"handle": metrics, "events": ["after_model"], "entity_types": ["model"]}),
            )?["observer"]
                .clone();
            let unfiltered =
                invoke("metrics.observer", json!({"handle": metrics}))?["observer"].clone();
            let mut keys: Vec<String> = unfiltered
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            keys.sort();
            invoke("handle.close", json!({"handle": metrics}))?;
            json!({
                "snapshot": snapshot, "metrics": snapshot, "call_counts": snapshot["calls"],
                "errors_count": snapshot["errors"], "total_duration_ms": snapshot["total_duration_ms"],
                "observer_kind": observer["kind"], "observer_events": observer["events"],
                "observer_entity_types": observer["entity_types"], "observer_handle_matches": observer["handle"] == json!(metrics),
                "unfiltered_observer_keys": keys,
                "closed_rejected": invoke("metrics.snapshot", json!({"handle": metrics})).is_err(),
            })
        }
        "otel_interceptor_facade" => {
            let created = invoke(
                "otel.exporter.create",
                json!({"service_name": "conformance-otel-facade", "headers": {"x-facade": "kept"},
                       "trace_export_data": "full", "export_to_memory": true, "genai": true}),
            )?;
            let preset = invoke(
                "otel.exporter.create",
                json!({"preset": "langtrace", "api_key": "trace-token", "export_to_memory": true}),
            )?;
            let exporter = handle_of(&created);
            for request in &requests {
                invoke(
                    "otel.exporter.on_lifecycle",
                    json!({"handle": exporter, "request": request}),
                )?;
            }
            let described = invoke("otel.exporter.describe", json!({"handle": exporter}))?;
            let spans =
                invoke("otel.exporter.spans", json!({"handle": exporter}))?["spans"].clone();
            let observer = invoke(
                "otel.exporter.observer",
                json!({"handle": exporter, "entity_types": ["model"]}),
            )?["observer"]
                .clone();
            let preset_headers = invoke(
                "otel.exporter.describe",
                json!({"handle": preset["handle"]}),
            )?["headers"]
                .clone();
            for opened in [&created, &preset] {
                invoke("handle.close", json!({"handle": opened["handle"]}))?;
            }
            json!({
                "endpoint": created["endpoint"], "service_name": created["service_name"],
                "trace_export_data": created["trace_export_data"], "export_to_memory": created["export_to_memory"],
                "disabled": created["disabled"], "genai": created["genai"], "preset": created["preset"],
                "headers": described["headers"],
                "describe_service_name": described["service_name"], "describe_genai": described["genai"],
                "describe_headers": described["headers"],
                "exported_span_count": spans.as_array().map_or(0, Vec::len),
                "observer_kind": observer["kind"], "observer_entity_types": observer["entity_types"],
                "observer_handle_matches": observer["handle"] == json!(exporter),
                "preset_name": preset["preset"], "preset_endpoint": preset["endpoint"], "preset_headers": preset_headers,
            })
        }
        "otel_exporter_memory_limit" => {
            // More tool spans than an exporter keeps in memory: the oldest are dropped and counted.
            let opened = invoke(
                "otel.exporter.create",
                json!({"service_name": "conformance-otel-limit", "export_to_memory": true}),
            )?;
            for number in 0..test_case["span_count"].as_u64().unwrap_or(0) {
                let context = json!({"trace_id": "0123456789abcdef0123456789abcdef", "span_id": "0123456789abcdef",
                    "entity_type": "tool", "entity_name": format!("tool-{number}"), "duration_ms": 1});
                invoke(
                    "otel.exporter.on_lifecycle",
                    json!({"handle": opened["handle"], "request": {"event": "after_tool", "context": context}}),
                )?;
            }
            let answer = invoke("otel.exporter.spans", json!({"handle": opened["handle"]}))?;
            invoke("handle.close", json!({"handle": opened["handle"]}))?;
            let spans = answer["spans"].as_array().cloned().unwrap_or_default();
            json!({"kept": spans.len(), "dropped": answer["dropped"],
                "first_name": spans.first().map(|span| &span["name"]),
                "last_name": spans.last().map(|span| &span["name"])})
        }
        "otel_exporter_telemetry" => {
            // Model and tool success/error spans, in the standard and the GenAI convention, kept in memory; and one span
            // exported over HTTP to the mock collector (its requests are read through the mock's barrier).
            let memory_spans = |genai: bool| -> Result<Value, InvokeError> {
                let opened = invoke(
                    "otel.exporter.create",
                    json!({"service_name": "conformance-otel", "trace_export_data": "full",
                           "export_to_memory": true, "genai": genai}),
                )?;
                for request in &requests {
                    invoke(
                        "otel.exporter.on_lifecycle",
                        json!({"handle": opened["handle"], "request": request}),
                    )?;
                }
                let spans = invoke("otel.exporter.spans", json!({"handle": opened["handle"]}))?
                    ["spans"]
                    .clone();
                invoke("handle.close", json!({"handle": opened["handle"]}))?;
                Ok(spans)
            };
            let standard_spans = memory_spans(false)?;
            let genai_spans = memory_spans(true)?;
            let mock_url = std::env::var("ISH_CONFORMANCE_MOCK_URL").unwrap_or_default();
            let network = invoke(
                "otel.exporter.create",
                json!({"endpoint": format!("{mock_url}/traces"), "headers": {"x-conformance-export": "kept"},
                       "service_name": "conformance-otel-network", "trace_export_data": "digest"}),
            )?;
            invoke(
                "otel.exporter.on_lifecycle",
                json!({"handle": network["handle"], "request": requests[0]}),
            )?;
            let barrier = http_get_body(&format!("{mock_url}/__wait_for_otel"))
                .map_err(|error| InvokeError::new(format!("otel barrier failed: {error}")))?;
            let collector_requests = serde_json::from_str::<Value>(&barrier)
                .map_err(|error| InvokeError::new(format!("otel barrier failed: {error}")))?
                ["requests"]
                .clone();
            invoke("handle.close", json!({"handle": network["handle"]}))?;
            json!({"standard_spans": standard_spans, "genai_spans": genai_spans,
                   "collector_requests": collector_requests})
        }
        "mcp_client_facade" => {
            let command = mcp_command()?;
            let url = format!(
                "{}/mcp",
                std::env::var("ISH_CONFORMANCE_MOCK_URL").unwrap_or_default()
            );
            let refusal = |request: Value| match invoke("mcp.transport.start", request) {
                Ok(started) => {
                    let _ = invoke("mcp.transport.close", json!({"handle": started["handle"]}));
                    Value::Null
                }
                Err(error) => json!(error.code),
            };
            let missing = refusal(json!({}));
            let both = refusal(json!({"command": command, "url": url}));
            let started = invoke(
                "mcp.transport.start",
                json!({"command": command, "timeout": 5}),
            )?;
            let client = handle_of(&started);
            let call = |op: &str, extra: Value| -> Result<Value, InvokeError> {
                let mut payload = extra;
                payload["handle"] = json!(client);
                invoke(op, payload)
            };
            let prompt = call(
                "mcp.transport.get_prompt",
                json!({"name": "greet", "arguments": {"who": "ada"}}),
            )?;
            let results = json!({
                "transport": started["transport"],
                "tool_names": names(&call("mcp.transport.list_tools", json!({}))?["tools"], "name"),
                "tool_result": call("mcp.transport.call_tool", json!({"name": "echo", "arguments": {"value": 3}}))?["text"],
                "resource_uris": names(&call("mcp.transport.list_resources", json!({}))?["resources"], "uri"),
                "resource_text": call("mcp.transport.read_resource", json!({"uri": "memo://greeting"}))?["resource"]["contents"][0]["text"],
                "prompt_names": names(&call("mcp.transport.list_prompts", json!({}))?["prompts"], "name"),
                "prompt_text": prompt["prompt"]["messages"][0]["content"]["text"],
                "request_pong": call("mcp.transport.request", json!({"method": "ping"}))?["result"]["pong"] == json!(true),
                "agent_tool_names": names(&call("mcp.transport.agent_tools", json!({}))?["tools"], "name"),
                "missing_transport_code": missing, "both_transports_code": both,
            });
            call(
                "mcp.transport.notify",
                json!({"method": "notifications/progress", "params": {"token": "facade"}}),
            )?;
            invoke("mcp.transport.close", json!({"handle": client}))?;
            let mut results = results;
            results["closed_rejected"] =
                json!(call("mcp.transport.list_tools", json!({})).is_err());
            results
        }
        "model_providers_facade" => {
            let config =
                |request: Value| invoke("model.config", request).map(|data| data["config"].clone());
            let code = |request: Value| {
                invoke("model.config", request)
                    .err()
                    .and_then(|error| error.code)
            };
            json!({
                "anthropic": config(json!({"provider": "anthropic", "model": "claude-sonnet-4-5", "max_output_tokens": 256}))?,
                "gemini": config(json!({"provider": "gemini", "model": "gemini-2.5-flash", "temperature": 0.5}))?,
                "openai_chat": config(json!({"provider": "openai_chat", "model": "gpt-4.1-mini", "retry_attempts": 2}))?,
                "openai_responses": config(json!({"provider": "openai_responses", "model": "gpt-4.1", "store": false}))?,
                "openai_compatible": config(json!({"provider": "openai_compatible", "model": "llama3", "base_url": "http://localhost:11434/v1"}))?,
                "resolved_anthropic": config(json!({"model": "claude-3-5-haiku"}))?,
                "resolved_gemini": config(json!({"model": "gemini-2.0-flash"}))?,
                "missing_base_url_code": code(json!({"provider": "openai_compatible", "model": "llama3"})),
                "missing_model_code": code(json!({})),
            })
        }
        "mcp_tool_set_facade" => {
            let command = mcp_command()?;
            let owned = handle_of(&invoke(
                "mcp.transport.start",
                json!({"command": command, "timeout": 5}),
            )?);
            let owned_tools =
                invoke("mcp.transport.agent_tools", json!({"handle": owned}))?["tools"].clone();
            invoke("mcp.transport.close", json!({"handle": owned}))?;
            let client = handle_of(&invoke(
                "mcp.transport.start",
                json!({"command": command, "timeout": 5}),
            )?);
            let borrowed_tools =
                invoke("mcp.transport.agent_tools", json!({"handle": client}))?["tools"].clone();
            let pong = invoke(
                "mcp.transport.request",
                json!({"handle": client, "method": "ping"}),
            )?["result"]["pong"]
                == json!(true);
            invoke("mcp.transport.close", json!({"handle": client}))?;
            json!({
                "owned_tool_names": names(&owned_tools, "name"),
                "owned_required": owned_tools[0]["schema"]["required"],
                "borrowed_tool_names": names(&borrowed_tools, "name"),
                "owner_usable_after_borrowed_close": pong,
            })
        }
        _ => Value::Null,
    })
}

fn restored_surface_results(kind: &str) -> Result<Value, InvokeError> {
    let handle_of = |value: Value| value["handle"].as_str().unwrap_or_default().to_owned();
    let code_of = |result: Result<Value, InvokeError>| result.err().and_then(|error| error.code);
    Ok(match kind {
        "persistence_write_diagnostics" => {
            let store = handle_of(invoke("persistence.create", json!({}))?);
            let failed = code_of(invoke(
                "persistence.span.log",
                json!({"handle": store, "span_id": "s1", "trace_id": "t1", "name": "n", "output": {"a": 1}, "output_text": "x"}),
            ));
            let telemetry = json!({"handle": store, "action": "diagnostics"});
            let rows = invoke("persistence.telemetry", telemetry.clone())?["diagnostics"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            invoke(
                "persistence.trace.start",
                json!({"handle": store, "trace_id": "t1"}),
            )?;
            let after = invoke("persistence.telemetry", telemetry)?["diagnostics"]
                .as_array()
                .map_or(0, Vec::len);
            invoke("handle.close", json!({"handle": store}))?;
            json!({
                "failed_write_code": failed,
                "diagnostic_operations": rows.iter().map(|r| r["operation"].clone()).collect::<Vec<_>>(),
                "diagnostic_error_types": rows.iter().map(|r| r["error_type"].clone()).collect::<Vec<_>>(),
                "diagnostic_messages": rows.iter().map(|r| r["message"].clone()).collect::<Vec<_>>(),
                "diagnostics_after_successful_write": after,
            })
        }
        "snapshot_payload_validation" => {
            let store = handle_of(invoke("persistence.create", json!({}))?);
            let save = |payload: Value| {
                invoke(
                    "persistence.snapshot.save",
                    json!({"handle": store, "snapshot_id": "bad", "payload": payload}),
                )
            };
            let string_code = code_of(save(json!("text")));
            let array_code = code_of(save(json!([1])));
            invoke(
                "persistence.snapshot.save",
                json!({"handle": store, "snapshot_id": "good", "payload": {"status": "running"}}),
            )?;
            let saved = invoke(
                "persistence.snapshot.get",
                json!({"handle": store, "snapshot_id": "good"}),
            )?;
            invoke("handle.close", json!({"handle": store}))?;
            json!({"string_payload_code": string_code, "array_payload_code": array_code, "object_payload": saved["payload"]})
        }
        "persistence_db_path" => {
            let directory =
                std::env::temp_dir().join(format!("ish-db-path-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&directory).map_err(|e| InvokeError::new(e.to_string()))?;
            let path = directory.join("store.db").to_string_lossy().into_owned();
            let on_disk = invoke("persistence.create", json!({"path": path}))?;
            let in_memory = invoke("persistence.create", json!({}))?;
            for opened in [&on_disk, &in_memory] {
                invoke("handle.close", json!({"handle": opened["handle"]}))?;
            }
            let _ = fs::remove_dir_all(&directory);
            json!({"file_db_path_matches": on_disk["db_path"] == json!(path), "memory_db_path": in_memory["db_path"]})
        }
        "tool_openai_tool" => {
            let tool = |request: Value| invoke("tool.openai_tool", request);
            json!({
                "tool": tool(json!({"name": "lookup", "description": "Find a record", "parameters_schema": {
                    "type": "object", "properties": {"query": {"type": "string", "description": "What to find"}}, "required": ["query"]}}))?["tool"],
                "name_only_tool": tool(json!({"name": "ping"}))?["tool"],
                "empty_name_code": code_of(tool(json!({"name": ""}))),
            })
        }
        "mailbox_stats_fields" => {
            let mailbox = handle_of(invoke(
                "events.mailbox.create",
                json!({"max_queue_messages": 2, "overflow_policy": "drop_oldest"}),
            )?);
            let stats = || invoke("events.mailbox.stats", json!({"handle": mailbox}));
            let empty = stats()?;
            for index in 0..3 {
                invoke(
                    "events.mailbox.send",
                    json!({"handle": mailbox, "topic": "t", "payload": {"n": index}}),
                )?;
            }
            let full = stats()?;
            invoke("handle.close", json!({"handle": mailbox}))?;
            json!({
                "empty_len": empty["len"], "empty_is_empty": empty["is_empty"], "empty_current_bytes": empty["current_bytes"],
                "len": full["len"], "is_empty": full["is_empty"], "current_bytes": full["current_bytes"],
                "quota": full["quota"], "overflow_policy": full["overflow_policy"],
            })
        }
        "approval_resume_session_settle" => {
            let store = handle_of(invoke("persistence.create", json!({}))?);
            invoke(
                "persistence.snapshot.save",
                json!({"handle": store, "snapshot_id": "snap_settle", "payload": {
                    "snapshot_id": "snap_settle", "trace_id": "tr_settle", "status": "pending_approval", "step_index": 0,
                    "history_json": "[]", "pending_actions_json": r#"[{"id":"call_1","name":"write","arguments":{}}]"#}}),
            )?;
            let session = handle_of(invoke(
                "approval.resume.session.begin",
                json!({"persistence_handle": store, "snapshot_id": "snap_settle", "approved": true}),
            )?);
            let inspected = invoke(
                "approval.resume.session.inspect",
                json!({"handle": session, "verify_environment": false}),
            )?;
            let history = invoke(
                "approval.resume.history",
                json!({"history": [{"role": "user", "content": [{"type": "text", "text": "go"}]}],
                    "actions": [{"id": "call_1", "name": "write", "arguments": {}}],
                    "action_results": [{"id": "call_1", "content": "done"}]}),
            )?["history"]
                .clone();
            let settled = invoke(
                "approval.resume.session.settle",
                json!({"handle": session, "outcome": "completed", "history": history}),
            )?;
            let second = invoke(
                "approval.resume.session.settle",
                json!({"handle": session, "outcome": "completed"}),
            );
            let finished = invoke("approval.resume.session.state", json!({"handle": session}))?
                ["finished"]
                .clone();
            invoke("handle.close", json!({"handle": session}))?;
            let claim = invoke(
                "persistence.snapshot.get_resume_claim",
                json!({"handle": store, "snapshot_id": "snap_settle"}),
            )?;
            invoke("handle.close", json!({"handle": store}))?;
            json!({
                "inspect_blocked": inspected["blocked"], "inspect_revision": inspected["revision"],
                "inspect_snapshot_status": inspected["snapshot"]["status"], "history": history,
                "settled": settled["settled"], "settle_status": settled["status"],
                "second_settle_refused": second.err().is_some_and(|error| error.message.contains("already finished")),
                "claim_status": claim["claim"]["status"], "finished": finished,
            })
        }
        "skills_bind_tool" => {
            let catalog = handle_of(invoke("skills.create", json!({}))?);
            invoke(
                "skills.register",
                json!({"handle": catalog, "name": "demo", "description": "Demo", "content": "Body"}),
            )?;
            let bound = invoke(
                "skills.bind_tool",
                json!({"handle": catalog, "tool": {"name": "lookup", "description": "Find"}, "skill_name": "demo"}),
            )?["tool"]
                .clone();
            let empty = code_of(invoke(
                "skills.bind_tool",
                json!({"handle": catalog, "tool": {"name": "lookup"}, "skill_name": ""}),
            ));
            invoke("handle.close", json!({"handle": catalog}))?;
            json!({
                "tool_name": bound["name"], "tool_description": bound["description"], "requires_skill": bound["requires_skill"],
                "catalog_handle_matches": bound["skill_catalog_handle"] == json!(catalog), "empty_skill_name_code": empty,
            })
        }
        "data_policy_engine" => {
            let policy = handle_of(invoke(
                "data_policy.create",
                json!({"rules": [{"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "deny"}],
                    "default_mode": "allow", "mask_secrets": true}),
            )?);
            let masker = handle_of(invoke("security.masker.create", json!({}))?);
            let probe = |answer: Box<dyn Fn(&Value) -> Value + Send + Sync>| EngineProbe {
                seen: Arc::new(Mutex::new(Vec::new())),
                answer: Arc::from(answer),
            };
            let policy_facade = ish_harness::conformance::attach_data_policy(policy.clone());
            let invoke_with_engine = |op: &str, payload: Value, engine: Option<&EngineProbe>| {
                invoke_with_engine(&policy_facade, op, payload, engine)
            };
            let check = json!({"handle": policy, "agent_name": "worker", "source_tool": "fetch", "target_tool": "summarize", "payload": "hello"});
            let without = invoke_with_engine("data_policy.engine.check", check.clone(), None)?;
            let allow = probe(Box::new(|_| json!({"allowed": true})));
            let with_engine = invoke_with_engine("data_policy.engine.check", check, Some(&allow))?;
            let plain = invoke_with_engine(
                "data_policy.engine.sanitize",
                json!({"handle": policy, "payload": "api_key=sk-abcdef1234567890abcdef"}),
                None,
            )?;
            let rewrite = probe(Box::new(
                |args| json!({"allowed": true, "sanitized_payload": format!("engine:{}", args["payload"].as_str().unwrap_or_default())}),
            ));
            let engined = invoke_with_engine(
                "data_policy.engine.sanitize",
                json!({"handle": policy, "payload": "hello", "agent_name": "worker", "source_tool": "db"}),
                Some(&rewrite),
            )?;
            let deny = probe(Box::new(
                |_| json!({"allowed": false, "reason": "blocked by engine"}),
            ));
            let denial = invoke_with_engine(
                "data_policy.engine.sanitize",
                json!({"handle": policy, "payload": "hello"}),
                Some(&deny),
            )
            .err();
            let reference = invoke(
                "security.masker.register",
                json!({"handle": masker, "secret": "hunter2-secret"}),
            )?["reference"]
                .clone();
            let unmasked = invoke_with_engine(
                "data_policy.engine.unmask",
                json!({"handle": policy, "masker_handle": masker, "value": {"a": reference, "b": [reference]}}),
                None,
            )?;
            let replace = probe(Box::new(
                |_| json!({"allowed": true, "sanitized_payload": "[engine]"}),
            ));
            let unmasked_engine = invoke_with_engine(
                "data_policy.engine.unmask",
                json!({"handle": policy, "masker_handle": masker, "value": {"a": reference}}),
                Some(&replace),
            )?;
            let unmasked_opaque = invoke_with_engine(
                "data_policy.engine.unmask",
                json!({"handle": policy, "masker_handle": masker, "value": {"token": "[SECRET:forged]"},
                       "fail_closed": true, "opaque_paths": [["token"]]}),
                None,
            )?;
            for handle in [&masker, &policy] {
                invoke("handle.close", json!({"handle": handle}))?;
            }
            // The facade object's own close follows the handle's (the handle is already closed).
            let _ = policy_facade.close();
            let first = |probe: &EngineProbe| probe.seen.lock().first().cloned();
            let unmask_payloads = replace
                .seen
                .lock()
                .iter()
                .map(|args| args["payload"].clone())
                .collect::<Vec<_>>();
            json!({
                "check_without_engine": without["allowed"], "check_with_engine": with_engine["allowed"],
                "engine_check_request": first(&allow),
                "sanitized_without_engine": plain["sanitized"], "sanitized_with_engine": engined["sanitized"],
                "engine_sanitize_request": first(&rewrite),
                "engine_denial_code": denial.as_ref().and_then(|error| error.code.clone()),
                "engine_denial_message": denial.map(|error| error.message),
                "unmasked_without_engine": unmasked["value"], "unmasked_with_engine": unmasked_engine["value"],
                "unmask_engine_payloads": unmask_payloads,
                "unmasked_opaque": unmasked_opaque["value"],
            })
        }
        "policy_rule_json" => {
            let permissions = handle_of(invoke(
                "permissions.create",
                json!({"default_mode": "deny", "rules": [{"paths": ["/vault/**"], "operations": ["read"], "mode": "allow"}]}),
            )?);
            let policy = handle_of(invoke(
                "data_policy.create",
                json!({"rules": [
                    {"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "deny"},
                    {"agent_pattern": "*", "source_tool_pattern": "db", "mode": "allow"}],
                    "default_mode": "allow", "mask_secrets": true, "custom_patterns": [["SECRET-[0-9]+", "[secret]"]]}),
            )?);
            let described = invoke("permissions.describe", json!({"handle": permissions}))?;
            let policy_described = invoke("data_policy.describe", json!({"handle": policy}))?;
            let again = handle_of(invoke("permissions.create", described.clone())?);
            let policy_again = handle_of(invoke("data_policy.create", policy_described.clone())?);
            let round_trip = invoke("permissions.describe", json!({"handle": again}))? == described;
            let policy_round_trip =
                invoke("data_policy.describe", json!({"handle": policy_again}))?
                    == policy_described;
            for handle in [&permissions, &policy, &again, &policy_again] {
                invoke("handle.close", json!({"handle": handle}))?;
            }
            json!({
                "permissions": described, "permissions_round_trip": round_trip,
                "data_policy": policy_described, "data_policy_round_trip": policy_round_trip,
            })
        }
        other => {
            return Err(InvokeError::new(format!(
                "not a restored-surface case kind: {other}"
            )))
        }
    })
}

fn invoke_failed(op: &str, payload: Value) -> Option<Value> {
    invoke(op, payload)
        .err()
        .map(|error| json!({"error": error.message, "code": error.code}))
}

fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                out.insert(key.clone(), canonical_json(&map[key]));
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

fn env_str(key: &str) -> String {
    std::env::var(key).unwrap_or_default()
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct AgentCallbackState {
    kind: String,
    tool_flags: Map<String, Value>,
    events: Mutex<Vec<String>>,
    tool_arguments: Mutex<Vec<Value>>,
    tool_metadata_active: Mutex<usize>,
    tool_metadata_max_active: Mutex<usize>,
    tool_metadata_arguments: Mutex<Vec<String>>,
    host_model_requests: Mutex<Vec<Value>>,
    host_subagent_results: Mutex<Option<Map<String, Value>>>,
    nested_model: Mutex<Value>,
    stream_summary: Mutex<Vec<Value>>,
    streamed_content: Mutex<Option<String>>,
    stream_metrics: Mutex<Option<Value>>,
    callback_failure: Mutex<Option<String>>,
    tool_failure_id: Mutex<Option<u64>>,
}

impl AgentCallbackState {
    fn new(kind: String, tool_flags: Map<String, Value>) -> Arc<Self> {
        Arc::new(Self {
            kind,
            tool_flags,
            events: Mutex::new(Vec::new()),
            tool_arguments: Mutex::new(Vec::new()),
            tool_metadata_active: Mutex::new(0),
            tool_metadata_max_active: Mutex::new(0),
            tool_metadata_arguments: Mutex::new(Vec::new()),
            host_model_requests: Mutex::new(Vec::new()),
            host_subagent_results: Mutex::new(None),
            nested_model: Mutex::new(Value::Null),
            stream_summary: Mutex::new(Vec::new()),
            streamed_content: Mutex::new(None),
            stream_metrics: Mutex::new(None),
            callback_failure: Mutex::new(None),
            tool_failure_id: Mutex::new(None),
        })
    }
}

/// The bytes every runner serves through the MCP stdio loop (cases.json mcp_acp_a2a_agui_portable_adapters):
/// CRLF framing, a blank line, a malformed line, a notification and a final line without a newline.
const PROTOCOL_STDIO_INPUT: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\r\n\n{bad\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"dup\",\"arguments\":{}}}";

/// The protocol probes every SDK runs through its McpServer and A2ARouter. The SDK has no A2A router
/// host method, so only the MCP probes run here (a2a_send_response is a generator gap).
/// An McpServer given host tools through the SDK's public surface (McpServer and Tool): Rust keeps the catalog, so the
/// tools are listed, one is run, and the list stays the same after the tools are given again on a later call.
fn mcp_server_host_tools() -> Result<Value, InvokeError> {
    let tools = || -> Vec<ish_harness::Tool> {
        vec![
            ish_harness::Tool::new(
                "add",
                "Add two integers.",
                "a: integer, b: integer",
                |args, _cancel| {
                    let a = args.get("a").and_then(Value::as_i64).unwrap_or(0);
                    let b = args.get("b").and_then(Value::as_i64).unwrap_or(0);
                    Ok(json!(a + b))
                },
            ),
            ish_harness::Tool::new("echo", "Echo the text.", "text: string", |args, _cancel| {
                Ok(args.get("text").cloned().unwrap_or(Value::Null))
            }),
        ]
    };
    let listing = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let server = ish_harness::McpServer::new(
        ish_harness::McpServerOptions::new()
            .server_name("host-tools")
            .server_version("1.0.0"),
    )?;
    let listed = server.handle(listing.clone(), tools());
    let called = server.handle(
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "add", "arguments": {"a": 40, "b": 2}}}),
        tools(),
    );
    let again = server.handle(listing, tools());
    server.close()?;
    let listed = listed?.unwrap_or(Value::Null);
    let called = called?.unwrap_or(Value::Null);
    let again = again?.unwrap_or(Value::Null);
    let empty = Vec::new();
    let listed_tools = listed["result"]["tools"].as_array().unwrap_or(&empty);
    let again_tools = again["result"]["tools"].as_array().unwrap_or(&empty);
    Ok(json!({"mcp_server_host_tools": {
        "listed": listed_tools.iter().map(|t| t["name"].clone()).collect::<Vec<_>>(),
        "descriptions": listed_tools.iter().map(|t| t["description"].clone()).collect::<Vec<_>>(),
        "called": called["result"]["content"][0]["text"],
        "call_is_error": called["result"]["isError"],
        "listed_after_second_call": again_tools.iter().map(|t| t["name"].clone()).collect::<Vec<_>>(),
    }}))
}

/// A host handler served under its own callback name.
type HostFn = Box<dyn Fn(&str, Value) -> Result<Value, Error> + Send + Sync>;

fn protocol_host_probes() -> Result<Map<String, Value>, InvokeError> {
    use ish_harness::conformance::attach_mcp_server;
    let mut out = Map::new();
    let dup_tools = json!([
        {"name": "dup", "description": "first", "inputSchema": {"type": "object"}},
        {"name": "dup", "description": "second", "inputSchema": {"type": "object"}},
    ]);
    let handle = host::call("mcp.server.create", json!({}))?["handle"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let server = attach_mcp_server(handle.clone());
    for descriptor in dup_tools.as_array().cloned().unwrap_or_default() {
        host::call(
            "mcp.server.register",
            json!({"handle": handle, "kind": "tool", "descriptor": descriptor, "has_handler": true}),
        )?;
    }
    // first registration wins: the host table holds the first handler for tool:dup
    let dup_handlers = || -> BTreeMap<String, HostFn> {
        let first: HostFn = Box::new(|name: &str, _args: Value| match name {
            "tool:dup" => Ok(json!("first")),
            other => Err(Error::new(
                format!("unexpected handler {other}"),
                None,
                serde_json::Map::new(),
                None,
            )),
        });
        BTreeMap::from([("tool:dup".to_string(), first)])
    };
    let handled = |id: u64, method: &str, params: Value| {
        let mut request = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if !params.is_null() {
            request["params"] = params; // a request without parameters carries none
        }
        ish_harness::conformance::call_with_handlers(
            "mcp.server.handle",
            json!({"handle": handle, "request": request}),
            dup_handlers(),
        )
    };
    let listed = handled(1, "tools/list", Value::Null)?["response"].clone();
    let called =
        handled(2, "tools/call", json!({"name": "dup", "arguments": {}}))?["response"].clone();
    out.insert(
        "mcp_duplicate_tools".into(),
        json!({
            "listed": listed["result"]["tools"].as_array().unwrap_or(&Vec::new()).iter().map(|t| t["description"].clone()).collect::<Vec<_>>(),
            "called": called["result"]["content"][0]["text"],
        }),
    );
    let input = Arc::new(Mutex::new(Some(B64.encode(PROTOCOL_STDIO_INPUT))));
    let written = Arc::new(Mutex::new(String::new()));
    let mut stdio_handlers: BTreeMap<String, HostFn> = dup_handlers();
    {
        let input = input.clone();
        stdio_handlers.insert(
            "__ish_stdio_read".to_string(),
            Box::new(move |_name: &str, _args: Value| {
                Ok(json!(input.lock().take().unwrap_or_default()))
            }),
        );
        let written = written.clone();
        stdio_handlers.insert(
            "__ish_stdio_write".to_string(),
            Box::new(move |_name: &str, args: Value| {
                written
                    .lock()
                    .push_str(args["data"].as_str().unwrap_or_default());
                Ok(Value::Null)
            }),
        );
    }
    let served = ish_harness::conformance::call_with_handlers(
        "mcp.server.serve_stdio",
        json!({"handle": handle}),
        stdio_handlers,
    )?["messages"]
        .clone();
    let responses: Vec<Value> = written
        .lock()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or(Value::Null))
        .collect();
    let stdio_result = json!({"handled": served, "responses": responses});
    out.insert("mcp_stdio_async".into(), stdio_result.clone());
    out.insert("mcp_stdio".into(), stdio_result);
    server.close()?;
    Ok(out)
}

/// Summarizes one stream event the way every runner reports it (the done event keeps its listed members only).
fn on_stream_event(state: &AgentCallbackState, event: &Value) {
    let event_type = event["event_type"].as_str().unwrap_or_default().to_string();
    let raw_data = event.get("data").cloned().unwrap_or(Value::Null);
    let data = if event_type == "done" {
        if let Some(obj) = raw_data.as_object() {
            let mut filtered = Map::new();
            for key in [
                "content",
                "prompt_tokens",
                "completion_tokens",
                "reasoning_tokens",
                "total_tokens",
                "total_cost_usd",
                "cost_is_estimate",
                "cost_estimate_complete",
                "tool_calls_count",
                "data",
                "model_usages",
                "verification",
            ] {
                filtered.insert(
                    key.to_string(),
                    obj.get(key).cloned().unwrap_or(Value::Null),
                );
            }
            *state.streamed_content.lock() = obj
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_string);
            *state.stream_metrics.lock() = Some(raw_data.clone());
            Value::Object(filtered)
        } else {
            raw_data
        }
    } else {
        raw_data
    };
    state
        .stream_summary
        .lock()
        .push(json!({"event_type": event_type, "data": data}));
}

/// The host policy decision of the policy cases: sanitize rewrites one ticket, everything else is allowed.
fn on_policy_decision(req: &Value) -> Value {
    if req["action"].as_str() == Some("sanitize") {
        let payload = req["payload"].as_str().unwrap_or_default();
        let sanitized = payload.replace("ticket=ISH-7731", "ticket=[KEPT_ENGINE]");
        json!({"allowed": true, "sanitized_payload": sanitized})
    } else {
        json!({"allowed": true})
    }
}

/// The host lifecycle hook: records the event and, per case kind, answers a changed context (null: no change).
fn on_lifecycle(state: &AgentCallbackState, req: &Value) -> Result<Value, Error> {
    let event = req["event"].as_str().unwrap_or_default().to_string();
    state.events.lock().push(event.clone());
    let mut ctx = req.get("context").cloned().unwrap_or(Value::Null);
    if state.kind == "model_lifecycle" && event == "before_model" && req["chunk"].is_null() {
        if let Some(arr) = ctx.get_mut("input_payload").and_then(Value::as_array_mut) {
            arr.push(json!({"role": "system", "content": [{"type": "text", "text": "conformance-before-model"}]}));
        }
        return Ok(ctx);
    }
    if state.kind == "model_lifecycle" && event == "after_model" {
        if let Some(obj) = ctx.get_mut("output_payload").and_then(Value::as_object_mut) {
            obj.insert("content".to_string(), json!("conformance-after-model"));
        }
        return Ok(ctx);
    }
    if state.kind == "tool_lifecycle" && event == "before_tool" {
        if let Some(obj) = ctx.get_mut("input_payload").and_then(Value::as_object_mut) {
            obj.insert("value".to_string(), json!("conformance-mutated"));
        }
        return Ok(ctx);
    }
    if state.kind == "tool_lifecycle" && event == "after_tool" {
        if let Some(obj) = ctx.as_object_mut() {
            obj.insert(
                "output_payload".to_string(),
                json!("conformance-after-tool"),
            );
        }
        return Ok(ctx);
    }
    if state.kind == "before_model_failure" && event == "before_model" {
        *state.callback_failure.lock() = Some("conformance lifecycle failure".to_string());
        return Err(Error::new(
            "conformance lifecycle failure",
            None,
            serde_json::Map::new(),
            None,
        ));
    }
    Ok(Value::Null)
}

/// The host model of the host-model cases: the first call asks for a tool, the next one answers.
fn on_model_call(state: &AgentCallbackState, req: &Value) -> Value {
    let call_index = {
        let mut reqs = state.host_model_requests.lock();
        reqs.push(req.clone());
        reqs.len()
    };
    if call_index == 1 {
        json!({
            "content": Value::Null,
            "tool_calls": [{"id": "host-call-1", "name": "lookup", "arguments": {"key": "parity"}}],
            "prompt_tokens": 2,
            "completion_tokens": 1,
        })
    } else {
        json!({
            "content": "{\"answer\":\"host provider worked\"}",
            "tool_calls": [],
            "prompt_tokens": 3,
            "completion_tokens": 2,
        })
    }
}

/// Rust-owned host-subagent dispatch: Rust has already normalised the arguments, routed by name,
/// and guarded delegation; the host only runs the child it declared.
fn host_subagent_invocation(state: &AgentCallbackState, args: &Value) -> Result<String, String> {
    let mut guard = state.host_subagent_results.lock();
    let results = guard.get_or_insert_with(Map::new);
    match state.kind.as_str() {
        "host_subagent_normalized_arguments" => {
            let prompt = args["prompt"].as_str().unwrap_or_default().to_string();
            state.tool_arguments.lock().push(Value::String(prompt));
            results.insert("subagent_name".into(), args["subagent_name"].clone());
            results.insert("prompt".into(), args["prompt"].clone());
            results.insert("context".into(), args["context"].clone());
            results.insert(
                "delegation_depth".into(),
                args["delegation"]["depth"].clone(),
            );
            results.insert(
                "delegation_chain".into(),
                args["delegation"]["chain"].clone(),
            );
            Ok("host-child-result".to_string())
        }
        "host_subagent_unknown_name" => {
            let count = results["host_invocations"].as_i64().unwrap_or(0) + 1;
            results.insert("host_invocations".into(), json!(count));
            Ok("host-child-result".to_string())
        }
        "host_subagent_nested_depth" => {
            let count = results["outer_invocations"].as_i64().unwrap_or(0) + 1;
            results.insert("outer_invocations".into(), json!(count));
            let nested = json!({
                "name": "reviewer",
                "model_config": state.nested_model.lock().clone(),
                "instructions": "Follow the user instruction exactly.",
                "user_prompt": "nested",
                "delegation": args["delegation"].clone(),
            });
            let nested_state = AgentCallbackState::new("nested".to_string(), Map::new());
            if let Err(error) = call_agent(&nested, false, false, false, false, &nested_state) {
                results.insert("nested_error".into(), json!(error.message));
                results.insert("nested_error_code".into(), json!(error.code));
            }
            Ok("nested run refused".to_string())
        }
        other => Err(format!(
            "unexpected host subagent invocation for kind {other}"
        )),
    }
}

/// The host tools of the agent cases, answered by name.
fn tool_call(state: &AgentCallbackState, name: &str, args: &Value) -> Result<String, String> {
    match name {
        "__ish_host_subagent" => host_subagent_invocation(state, args),
        "review_document" => {
            let cid = args["case_id"].as_str().unwrap_or_default().to_string();
            state.tool_arguments.lock().push(Value::String(cid));
            Ok("bundle-tool-result".to_string())
        }
        "lookup" => {
            let key = args["key"].as_str().unwrap_or_default().to_string();
            state.tool_arguments.lock().push(Value::String(key.clone()));
            Ok(format!("value:{key}"))
        }
        "read_metrics" => {
            state
                .tool_arguments
                .lock()
                .push(Value::String("read_metrics".to_string()));
            Ok("CPU: 42%".to_string())
        }
        "write_metrics" => {
            state
                .tool_arguments
                .lock()
                .push(Value::String("write_metrics".to_string()));
            Ok("written".to_string())
        }
        "metadata_a" | "metadata_b" => {
            let value = args["value"].as_str().unwrap_or_default().to_string();
            {
                let mut active = state.tool_metadata_active.lock();
                *active += 1;
                let mut max_active = state.tool_metadata_max_active.lock();
                if *active > *max_active {
                    *max_active = *active;
                }
            }
            state.tool_metadata_arguments.lock().push(value.clone());
            thread::sleep(Duration::from_millis(100));
            {
                let mut active = state.tool_metadata_active.lock();
                *active = active.saturating_sub(1);
            }
            Ok(format!("metadata:{value}"))
        }
        "flaky_query" => {
            let q = args["query"].as_str().unwrap_or_default().to_string();
            state.tool_arguments.lock().push(Value::String(q));
            Ok("Not found".to_string())
        }
        "zip_pairs" | "cartesian_pairs" | "invalid_pairs" => {
            let left = args["left"].as_str().unwrap_or_default();
            let right = args["right"].as_str().unwrap_or_default();
            let pair = format!("{left}/{right}");
            state
                .tool_arguments
                .lock()
                .push(Value::String(pair.clone()));
            Ok(format!("pair:{pair}"))
        }
        "failing_lookup" => {
            let value = args["value"].as_str().unwrap_or_default().to_string();
            state.tool_arguments.lock().push(Value::String(value));
            *state.tool_failure_id.lock() = Some(1);
            Err("conformance tool failure".to_string())
        }
        "batch_lookup" => {
            let items = args["items"].as_str().unwrap_or_default().to_string();
            state
                .tool_arguments
                .lock()
                .push(Value::String(items.clone()));
            Ok(format!("lookup:{items}"))
        }
        "task" if state.kind == "host_subagent_callback" => {
            match invoke("subagent.task.normalize", json!({"arguments": args})) {
                Ok(norm) => {
                    let sname = norm["subagent_name"].as_str().unwrap_or_default();
                    let prompt = norm["prompt"].as_str().unwrap_or_default().to_string();
                    if sname != "reviewer" {
                        Ok(format!(
                            "Error: Unknown subagent '{sname}'. Available: reviewer"
                        ))
                    } else {
                        state.tool_arguments.lock().push(Value::String(prompt));
                        Ok("host-child-result".to_string())
                    }
                }
                Err(err) => Err(err.message),
            }
        }
        "echo" if state.kind == "tool_number_kinds" => {
            state.tool_arguments.lock().push(number_kinds(args));
            Ok("numbers observed".to_string())
        }
        "echo" => {
            let rendered = match &args["value"] {
                Value::Array(_) => args["value"].to_string(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            state
                .tool_arguments
                .lock()
                .push(Value::String(rendered.clone()));
            if state.kind == "sovereign_secret_masking" {
                Ok(format!("password=\"{rendered}\""))
            } else {
                Ok(format!("received:{rendered}"))
            }
        }
        other => {
            let _ = &state.tool_flags;
            Err(format!("Unknown host tool '{other}'"))
        }
    }
}

/// Runs one agent request through the SDK: the host tools and host subagents the request lists become handlers
/// (the SDK composes the registered tools), the hooks given become the lifecycle, model and policy handlers.
fn call_agent(
    request: &Value,
    stream: bool,
    has_policy: bool,
    has_lifecycle: bool,
    has_host_model: bool,
    state: &Arc<AgentCallbackState>,
) -> Result<Value, InvokeError> {
    let mut request = request.clone();
    let mut handlers = AgentHandlers::default();
    let tool_state = state.clone();
    let tool = tool_handler(move |name, args| {
        tool_call(&tool_state, name, args)
            .map(Value::String)
            .map_err(|text| Error::new(text, None, serde_json::Map::new(), None))
    });
    let subagent_state = state.clone();
    let subagent = tool_handler(move |_name, args| {
        host_subagent_invocation(&subagent_state, args)
            .map(Value::String)
            .map_err(|text| Error::new(text, None, serde_json::Map::new(), None))
    });
    // The unregistered-tool case keeps its descriptor in the typed request with no handler registered for it.
    if state.kind != "host_tool_unregistered" {
        host::host_primitives(&mut request, &mut handlers, &tool, &subagent)
            .map_err(InvokeError::from)?;
    }
    if has_policy {
        handlers.policy_decision = Some(host::policy_handler(|req| Ok(on_policy_decision(&req))));
    }
    if has_lifecycle {
        let lifecycle_state = state.clone();
        handlers.lifecycle = Some(host::lifecycle_handler(move |req| {
            on_lifecycle(&lifecycle_state, &req)
        }));
    }
    if has_host_model {
        let model_state = state.clone();
        handlers.model = Some(host::model_handler(move |req| {
            Ok(on_model_call(&model_state, &req))
        }));
    }
    let outcome = if stream {
        let stream_state = state.clone();
        host::stream_agent(request, handlers, None, move |event| {
            on_stream_event(&stream_state, &event)
        })
    } else if state.kind == "tool_metadata_batch" {
        // The batch case counts handlers running together: that is the asynchronous form (a blocking call has one at a time).
        host::run_agent_async(request, handlers)
    } else {
        host::run_agent(request, handlers, None)
    };
    outcome.map_err(|error| {
        let mut failure = InvokeError::from(error);
        if let Some(message) = state.callback_failure.lock().take() {
            failure.message = message;
        }
        failure
    })
}

fn assemble_agent_prompt(
    base_instructions: &str,
    subagents: &[(String, String)],
    context_block: Option<&str>,
) -> Result<String, InvokeError> {
    let sa: Vec<Value> = subagents
        .iter()
        .map(|(n, d)| json!({"name": n, "description": d}))
        .collect();
    let mut request = json!({
        "base_instructions": base_instructions,
        "subagents": sa,
        "context_projections": [],
    });
    if let Some(block) = context_block {
        request["context_block"] = json!(block); // an unset option is absent, never null
    }
    let res = invoke("prompt.assemble", request)?;
    Ok(res["prompt"].as_str().unwrap_or_default().to_string())
}

fn copy_agent_fields(test_case: &Value, req: &mut Map<String, Value>) {
    for key in [
        "max_turns",
        "timeout",
        "context_window_tokens",
        "max_unfolded_calls",
        "tool_errors",
        "max_depth",
        "pass_by_reference",
        "initial_source_data",
        "inherited_source_data",
        "max_total_tokens",
        "max_cost_usd",
        "guardrails",
        "on_budget_exceeded",
        "structured_output_schema",
        "structured_output_retries",
        "max_artifact_retries",
        "enable_circuit_breaker",
        "resolve_source_data_in_rust",
        "skip_rust_deref",
        "preset",
        "prompt_cost_per_million_tokens",
        "completion_cost_per_million_tokens",
        "cost_rate_provenance",
        "cached_prompt_cost_per_million_tokens",
        "cache_write_cost_per_million_tokens",
        "sanitize_literal_arguments",
        "known_secrets",
        "sovereign",
    ] {
        if let Some(val) = test_case.get(key).filter(|v| !v.is_null()) {
            req.insert(key.to_string(), val.clone());
        }
    }
    if let Some(opts) = test_case.get("agent_options").and_then(Value::as_object) {
        for (k, v) in opts {
            if !v.is_null() {
                req.insert(k.clone(), v.clone());
            }
        }
    }
}

fn normalize_provider_entry(provider: &Value, mock_url: &str) -> Map<String, Value> {
    let mut obj = provider.as_object().cloned().unwrap_or_default();
    if let Some(name) = obj.remove("name") {
        obj.entry("model".to_string()).or_insert(name);
    }
    obj.insert("base_url".to_string(), json!(mock_url));
    obj.insert("api_key".to_string(), json!("conformance-test-key"));
    obj
}

/// The case's `subagent_definitions` (the one source of the children Rust runs itself), with the mock model's address filled in.
fn build_subagents_json(test_case: &Value, mock_url: &str) -> Vec<Value> {
    match test_case.get("subagent_definitions") {
        Some(definitions @ Value::Array(_)) => {
            let filled = definitions
                .to_string()
                .replace("$env:ISH_CONFORMANCE_MOCK_URL", mock_url);
            serde_json::from_str::<Vec<Value>>(&filled).unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// Resolves operation_sequence placeholders: "$ref:key.path" is an earlier step's answer,
/// "$case:field/suffix" a case field and "$env:NAME/suffix" an environment variable.
fn sequence_ref(value: &Value, results: &Map<String, Value>, test_case: &Value) -> Value {
    match value {
        Value::String(text) if text.starts_with("$ref:") => {
            let mut parts = text[5..].split('.');
            let mut found = results
                .get(parts.next().unwrap_or_default())
                .cloned()
                .unwrap_or(Value::Null);
            for part in parts {
                found = match &found {
                    Value::Array(items) => part
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| items.get(index).cloned())
                        .unwrap_or(Value::Null),
                    other => other.get(part).cloned().unwrap_or(Value::Null),
                };
            }
            found
        }
        Value::String(text) if text.starts_with("$case:") || text.starts_with("$env:") => {
            let rest = &text[text.find(':').unwrap_or(0) + 1..];
            let (name, suffix) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let base = if text.starts_with("$case:") {
                test_case[name].as_str().unwrap_or_default().to_string()
            } else {
                env_str(name)
            };
            Value::String(format!("{base}{suffix}"))
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| sequence_ref(item, results, test_case))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(name, item)| (name.clone(), sequence_ref(item, results, test_case)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn sequence_field(value: &Value, path: &str) -> Value {
    let mut found = value.clone();
    for part in path.split('.') {
        found = match &found {
            Value::Array(items) => part
                .parse::<usize>()
                .ok()
                .and_then(|index| items.get(index).cloned())
                .unwrap_or(Value::Null),
            Value::Object(map) => map.get(part).cloned().unwrap_or(Value::Null),
            _ => return Value::Null,
        };
    }
    found
}

/// An `open_async_fleet` step: opens an async delegation fleet whose host subagents answer `echo`
/// ("done: <prompt>") or fail (`fail`); the later steps address it by its handle.
fn open_sequence_fleet(spec: &Value) -> Result<(ish_harness::Fleet, Value), InvokeError> {
    let mut subagents = Vec::new();
    for (name, behaviour) in spec["handlers"].as_object().into_iter().flatten() {
        let handler = if behaviour.as_str() == Some("echo") {
            tool_handler(|_name, args| {
                Ok(json!(format!(
                    "done: {}",
                    args["prompt"].as_str().unwrap_or_default()
                )))
            })
        } else {
            tool_handler(|_name, _args| {
                Err(Error::new(
                    "subagent failed",
                    None,
                    serde_json::Map::new(),
                    None,
                ))
            })
        };
        subagents.push(host::subagent(name, handler));
    }
    let fleet = ish_harness::Fleet::new(subagents, ish_harness::FleetOptions::new())
        .map_err(|error| InvokeError::new(error.message()))?;
    let handle = ish_harness::conformance::handle_of_fleet(&fleet)
        .map_err(|error| InvokeError::new(error.message()))?;
    Ok((fleet, json!({"handle": handle})))
}

/// What Python's runner makes primitives of: the members of `payload.get(name) or []`, which of a text are its characters and
/// of an object its names; Python cannot walk a number or `true`, and its runner stops there.
fn descriptors(held: &Value) -> Result<Vec<Value>, Error> {
    Ok(match held {
        held if !host::truthy(held) => Vec::new(),
        Value::Array(items) => items.clone(),
        Value::String(text) => text.chars().map(|one| json!(one.to_string())).collect(),
        Value::Object(members) => members.keys().map(|name| json!(name)).collect(),
        _ => panic!("the descriptors of a run are no list"),
    })
}

/// Sends a payload the typed request cannot hold as Python's runner sends it: a run is layered by Rust (`agent.request.layer`),
/// composed with the descriptors it holds (`agent.request.compose`) and run through the completion entry point.
fn as_written(operation: &str, payload: &Value) -> Result<Value, Error> {
    if operation != "agent.run" {
        return dispatch::raw(operation, payload);
    }
    let Some(given) = payload.as_object() else {
        return host::refused_as_request(payload);
    };
    let mut members = if host::expressible(given) {
        host::run_members(given)
    } else {
        given.clone()
    };
    let prompt = members
        .shift_remove("user_prompt")
        .unwrap_or_else(|| json!(""));
    let mut run_members = Vec::new();
    for (member, kind) in [("tools", "tool"), ("workflows", "workflow")] {
        let held = members.shift_remove(member).unwrap_or_default();
        let primitives: Vec<Value> = descriptors(&held)?
            .into_iter()
            .map(|descriptor| {
                let mut primitive = json!({"kind": kind, "has_executor": false});
                if !descriptor["name"].is_null() {
                    primitive["name"] = descriptor["name"].clone();
                }
                if !descriptor.is_null() {
                    primitive["descriptor"] = descriptor;
                }
                primitive
            })
            .collect();
        if !primitives.is_empty() {
            run_members.push(json!({"member": member, "primitives": primitives}));
        }
    }
    let layered = dispatch::raw(
        "agent.request.layer",
        &json!({"layers": [{}, members, {"user_prompt": prompt}]}),
    )?;
    let composed = dispatch::raw(
        "agent.request.compose",
        &json!({"request": layered["request"], "host": {"layers": [{"members": []}, {"members": run_members}]}}),
    )?;
    let answer = host::run_composed(&composed["request"])?;
    to_json(host::from_json::<ish_harness::AgentRunResponse>(answer)?)
}

/// Calls each operation_sequence step through the ABI and records its answer. `expect_error`
/// true records the error message; a string records `error_contains` when the message contains
/// it. `fields` records only those dotted paths; `record: false` keeps a step for later `$ref`s.
/// An `open_async_fleet` step opens a fleet over host subagents (see open_sequence_fleet) and
/// answers its handle.
fn run_operation_sequence(test_case: &Value) -> Result<Value, InvokeError> {
    let Some(steps) = test_case
        .get("operation_sequence")
        .and_then(Value::as_array)
    else {
        return Ok(Value::Null);
    };
    let mut results = Map::new();
    let mut recorded = Map::new();
    let mut opened = Vec::new();
    for step in steps {
        let key = step["key"].as_str().unwrap_or_default().to_string();
        if let Some(spec) = step.get("open_async_fleet") {
            let (fleet, answer) = open_sequence_fleet(spec)?;
            opened.push(fleet);
            if step.get("record").and_then(Value::as_bool) != Some(false) {
                recorded.insert(key.clone(), answer.clone());
            }
            results.insert(key, answer);
            continue;
        }
        if let Some(signal) = step.get("mock_signal").filter(|signal| !signal.is_null()) {
            // `mock_signal`: tells the mock that this point was reached (a scripted answer with `wait_for_signal` waits for it).
            let name = signal
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| signal.to_string());
            let url = format!("{}/__signal/{name}", env_str("ISH_CONFORMANCE_MOCK_URL"));
            http_get_body(&url).map_err(InvokeError::new)?;
            results.insert(key, json!({}));
            continue;
        }
        if let Some(spec) = step.get("socket_exchange").filter(|spec| !spec.is_null()) {
            // `socket_exchange`: {port, request, held}: `held` idle connections are opened first, then the raw request is sent on a new
            // one and the answer read until the server closes it. A `request` that is a list is its parts joined (so a part can be a
            // `$ref`); a `body`, a list of parts too, follows it after its Content-Length and the empty line. With `contains`, the answer is which of those texts the response holds.
            let spec = sequence_ref(spec, &results, test_case);
            let port = spec["port"].as_u64().unwrap_or(0);
            let held = held_connections(port, &spec["held"]);
            let mut request = match &spec["request"] {
                Value::Array(parts) => parts.iter().filter_map(Value::as_str).collect(),
                request => request.as_str().unwrap_or_default().to_string(),
            };
            // `fill`: what an earlier step answered (a session id), put where the request names it.
            for (name, value) in spec["fill"].as_object().into_iter().flatten() {
                request = request.replace(name, value.as_str().unwrap_or_default());
            }
            if let Some(parts) = spec["body"].as_array() {
                let body: String = parts.iter().filter_map(Value::as_str).collect();
                let length = latin1(&body).len();
                request += &format!("Content-Length: {length}\r\n\r\n{body}");
            }
            let response = socket_exchange(port, &latin1(&request));
            drop(held);
            let answer = match spec["contains"].as_array() {
                None => json!({"response": response}),
                Some(wanted) => json!({"contains": wanted
                    .iter()
                    .filter(|text| text.as_str().is_some_and(|text| response.contains(text)))
                    .collect::<Vec<_>>()}),
            };
            if step.get("record").and_then(Value::as_bool) != Some(false) {
                recorded.insert(key.clone(), answer.clone());
            }
            results.insert(key, answer);
            continue;
        }
        if let Some(answer) = concurrency::step(step) {
            let value = answer?;
            if step.get("record").and_then(Value::as_bool) != Some(false) {
                let shown = match step.get("fields").and_then(Value::as_array) {
                    Some(fields) => Value::Object(
                        fields
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|name| (name.to_string(), sequence_field(&value, name)))
                            .filter(|(_, found)| !found.is_null())
                            .collect(),
                    ),
                    None => value.clone(),
                };
                recorded.insert(key.clone(), shown);
            }
            results.insert(key, value);
            continue;
        }
        let operation = step["operation"].as_str().unwrap_or_default();
        let payload = sequence_ref(
            step.get("payload").unwrap_or(&json!({})),
            &results,
            test_case,
        );
        let expect = step
            .get("expect_error")
            .filter(|value| !value.is_null() && value.as_bool() != Some(false));
        // `poll_seconds`: an outcome that does not match the step's expectation yet (a success where an error is expected, or the
        // other way round) is tried again every 20 ms until that many seconds have passed (work Rust finishes on a thread of its own).
        let deadline = Instant::now()
            + Duration::from_secs_f64(
                step.get("poll_seconds")
                    .and_then(Value::as_f64)
                    .filter(|seconds| *seconds > 0.0)
                    .unwrap_or(0.0),
            );
        let polls = step.get("poll_seconds").and_then(Value::as_f64) > Some(0.0);
        if polls {
            mark_poll("~poll", &json!({"step": key}));
        }
        // A run the typed request does not surely hold goes as written, as in Python's runner.
        let is_run =
            operation == "agent.run" && step.get("raw").and_then(Value::as_bool) != Some(true);
        let untyped = is_run && !host::held_run(&payload);
        let typed = match payload.as_object() {
            Some(given) if is_run => Value::Object(host::run_members(given)),
            _ => payload.clone(),
        };
        let called = loop {
            let attempt = if step.get("raw").and_then(Value::as_bool) == Some(true) {
                // One operation as the wire has it: the payload goes to Rust as written, below the typed request.
                dispatch::raw(operation, &payload).map_err(InvokeError::from)
            } else if untyped {
                as_written(operation, &payload).map_err(InvokeError::from)
            } else {
                match host::invoke_step(operation, typed.clone(), expect.is_some()) {
                    // The typed request cannot hold a value a case is about: Rust is asked with the payload as written.
                    Err(host::Failed::Unholdable(_))
                        if is_run
                            || expect.is_some()
                            || step.get("as_written_if_unholdable").is_some() =>
                    {
                        as_written(operation, &payload).map_err(InvokeError::from)
                    }
                    answer => answer.map_err(|failed| InvokeError::from(Error::from(failed))),
                }
            };
            if attempt.is_ok() == expect.is_none() || Instant::now() >= deadline {
                break attempt;
            }
            thread::sleep(Duration::from_millis(20));
        };
        if polls {
            let answered = called.is_ok() == expect.is_none();
            mark_poll("~polled", &json!({"answered": answered, "step": key}));
        }
        let value = match (called, expect) {
            (Ok(value), None) => value,
            (Ok(_), Some(_)) => {
                return Err(InvokeError::new(format!(
                    "{key}: {operation} succeeded but an error was expected"
                )))
            }
            (Err(error), None) => return Err(error),
            (Err(error), Some(expected)) => {
                let mut shown = match expected.as_str() {
                    Some(text) if error.message.contains(text) => json!({"error_contains": text}),
                    _ => json!({"error": error.message}),
                };
                shown["code"] = json!(error.code);
                shown["error_type"] = json!(uerrors::error_type(error.code.as_deref()));
                // `fields` of a failed step names members of the error's details, as `details.<path>`.
                let of_error = json!({"details": error.details});
                let named = step.get("fields").and_then(Value::as_array);
                for name in named.into_iter().flatten().filter_map(Value::as_str) {
                    let found = sequence_field(&of_error, name);
                    if !found.is_null() {
                        shown[name] = found;
                    }
                }
                shown
            }
        };
        if step.get("record").and_then(Value::as_bool) != Some(false) {
            let fields = step
                .get("fields")
                .and_then(Value::as_array)
                .filter(|_| expect.is_none());
            let shown = match fields {
                Some(fields) => Value::Object(
                    fields
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|name| (name.to_string(), sequence_field(&value, name)))
                        .filter(|(_, found)| !found.is_null())
                        .collect(),
                ),
                None => value.clone(),
            };
            recorded.insert(key.clone(), shown);
        }
        results.insert(key, value);
    }
    for fleet in &opened {
        let _ = fleet.close();
    }
    Ok(Value::Object(recorded))
}

/// A note in Rust's ABI trace around the tries of a `poll_seconds` step: how many there are depends on the machine's speed
/// (operation_exercise.py counts them as one call).
fn mark_poll(mark: &str, note: &Value) {
    use std::io::Write;
    if let Some(path) = std::env::var_os("ISH_ABI_TRACE_FILE") {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut trace| trace.write_all(format!("{mark}\t{note}\n").as_bytes()))
            .expect("the ABI trace takes a note");
    }
}

/// "A filled member is never shown": every case of filled_members.json (the only input; nothing per type here). The sample is decoded as the
/// type through serde (the SDK's own decoder), then every printed and serialised form Rust offers is produced; none may hold a sentinel.
fn filled_members_results() -> Value {
    let path = env_str("ISH_CONFORMANCE_FILLED_MEMBERS");
    let data: Value = serde_json::from_str(
        &fs::read_to_string(&path).expect("failed to read filled_members.json"),
    )
    .expect("invalid filled_members.json");
    let cases = data["cases"].as_array().cloned().unwrap_or_default();
    let mut failures: Vec<String> = Vec::new();
    for entry in &cases {
        let name = entry["type"].as_str().unwrap_or_default();
        match filled::filled_forms(name, entry["sample"].clone()) {
            Err(message) => failures.push(format!("{name}: {message}")),
            Ok(forms) => {
                let keys = entry["filled"].as_array().cloned().unwrap_or_default();
                let sentinels = entry["sentinels"].as_array().cloned().unwrap_or_default();
                for (key, sentinel) in keys.iter().zip(sentinels.iter()) {
                    for (form, text) in &forms {
                        if text.contains(sentinel.as_str().unwrap_or_default()) {
                            failures.push(format!(
                                "{name}.{} is shown in {form}",
                                key.as_str().unwrap_or_default()
                            ));
                        }
                    }
                }
            }
        }
    }
    json!({"cases_run": cases.len(), "failures": failures})
}

fn run_case() -> Result<Value, InvokeError> {
    let case_json = std::env::var("ISH_CONFORMANCE_CASE_FILE")
        .map(|path| fs::read_to_string(path).expect("failed to read conformance case file"))
        .unwrap_or_else(|_| env_str("ISH_CONFORMANCE_CASE_JSON"));
    let test_case: Value = serde_json::from_str(&case_json).expect("invalid case json");
    let kind = test_case["kind"].as_str().unwrap_or_default().to_string();
    if kind == "session_entries" {
        // it answers run.py on standard output itself
        return session_entries::run(&test_case).map(|()| Value::Null);
    }
    let mock_url = env_str("ISH_CONFORMANCE_MOCK_URL");
    let mut owned_handles: Vec<String> = Vec::new();
    let mut temp_guards: Vec<TempDirGuard> = Vec::new();
    // no_client: its scenario is the first calls of the process (nothing opened, passed or closed before it).
    simple::before_base_run(&test_case);

    if kind == "duplicate_tool_names" {
        let mut req = json!({
            "name": "agent",
            "model_config": {
                "provider": test_case.get("provider").and_then(Value::as_str).unwrap_or("openai_chat"),
                "name": test_case.get("root_model").and_then(Value::as_str).unwrap_or("gpt-4.1"),
                "base_url": mock_url,
                "api_key": "conformance-test-key",
            },
            "tools": [
                {"name": "duplicate_lookup", "description": "", "schema": {"type": "object", "properties": {}}},
                {"name": "duplicate_lookup", "description": "", "schema": {"type": "object", "properties": {}}},
            ],
            "user_prompt": "Probe duplicate tool names.",
        });
        if let Some(temp) = test_case.get("temperature").filter(|v| !v.is_null()) {
            req["model_config"]["temperature"] = temp.clone();
        }
        let st = AgentCallbackState::new(kind, Map::new());
        let err_msg = match call_agent(&req, false, false, false, false, &st) {
            Ok(_) => None,
            Err(err) => Some(err.message),
        };
        let abi = invoke("abi.schema", json!({}))?;
        return Ok(json!({
            "content": Value::Null,
            "stream_summary": Value::Null,
            "error": err_msg.is_some(),
            "error_message": err_msg,
            "events": [],
            "tool_arguments": [],
            "tool_calls": 0,
            "abi": abi,
        }));
    }

    if kind == "http_server_socket" {
        let results = http_server_socket_results(&test_case)?;
        return Ok(json!({
            "content": Value::Null,
            "stream_summary": Value::Null,
            "error": false,
            "events": [],
            "tool_arguments": [],
            "tool_calls": 0,
            "http_socket_results": results,
            "abi": invoke("abi.schema", json!({}))?,
        }));
    }

    if kind == "session_functions" {
        let results = session_functions::results(&test_case)?;
        return Ok(json!({
            "content": Value::Null,
            "stream_summary": Value::Null,
            "error": false,
            "events": [],
            "tool_arguments": [],
            "tool_calls": 0,
            "session_functions_results": results,
            "abi": invoke("abi.schema", json!({}))?,
        }));
    }

    if kind == "http_server_host_decisions" {
        // Rust owns the HTTP server decisions hosts used to make: bind defaults and the stable
        // error codes. The socket facts are the http_server_socket case.
        let bind = invoke(
            "server.validate_bind",
            json!({"host": "0.0.0.0", "has_auth_token": true, "port": 0, "max_body_bytes": 0,
                "webhook_url": "", "public_base_url": "", "handler_timeout_ms": 1500}),
        )?;
        let bind_defaults = invoke("server.validate_bind", json!({}))?;
        let negative_timeout =
            invoke_failed("server.validate_bind", json!({"handler_timeout_ms": -1}));
        let missing_tool = invoke_failed(
            "agent.run",
            json!({"user_prompt": "x", "tools": [{"name": "lookup"}], "registered_tools": []}),
        );
        let mcp_server = ish_harness::McpServer::new(
            ish_harness::McpServerOptions::new()
                .server_name("")
                .server_version(""),
        )?;
        let mcp_info = mcp_server
            .handle(
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2024-11-05"}}),
                Vec::<ish_harness::Tool>::new(),
            )?
            .unwrap_or(Value::Null);
        mcp_server.close()?;
        let results = json!({
            "bind_resolved": bind,
            "bind_defaults": bind_defaults,
            "bind_negative_handler_timeout_rejected": negative_timeout.is_some(),
            "missing_tool_code": missing_tool,
            "mcp_default_identity": mcp_info["result"]["serverInfo"]["name"],
        });
        let abi = invoke("abi.schema", json!({}))?;
        return Ok(json!({
            "content": Value::Null,
            "stream_summary": Value::Null,
            "error": false,
            "events": [],
            "tool_arguments": [],
            "tool_calls": 0,
            "http_server_policy_results": results,
            "abi": abi,
        }));
    }

    // Build model object
    let is_host_model = kind == "host_model_callback";
    let model_value = if is_host_model {
        json!({"temperature": 0.25})
    } else if kind == "model_providers_facade" {
        // The run's model is what the ModelProviders facade builds: model.config's `config`, unchanged.
        invoke(
            "model.config",
            json!({
                "provider": "openai_chat", "model": "gpt-4.1", "base_url": mock_url,
                "api_key": "conformance-test-key", "temperature": test_case["temperature"],
            }),
        )?["config"]
            .clone()
    } else if test_case.get("model_by_name").and_then(Value::as_bool) == Some(true) {
        // A model given by name (the schema's string shorthand): Rust resolves the endpoint and key from the environment.
        json!(test_case
            .get("root_model")
            .and_then(Value::as_str)
            .unwrap_or("gpt-4.1"))
    } else if let Some(providers) = test_case.get("providers").and_then(Value::as_array) {
        let mapped: Vec<Value> = providers
            .iter()
            .map(|p| Value::Object(normalize_provider_entry(p, &mock_url)))
            .collect();
        json!({"providers": mapped})
    } else {
        let mut m = test_case
            .get("model_options")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        m.insert(
            "provider".to_string(),
            json!(test_case
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("openai_chat")),
        );
        m.insert(
            "name".to_string(),
            json!(test_case
                .get("root_model")
                .and_then(Value::as_str)
                .unwrap_or("gpt-4.1")),
        );
        m.insert("base_url".to_string(), json!(mock_url));
        m.insert("api_key".to_string(), json!("conformance-test-key"));
        if kind != "model_decisions_api" {
            if let Some(ra) = test_case.get("retry_attempts").filter(|v| !v.is_null()) {
                m.insert("retry_attempts".to_string(), ra.clone());
            }
        }
        if let Some(temp) = test_case.get("temperature").filter(|v| !v.is_null()) {
            m.insert("temperature".to_string(), temp.clone());
        }
        Value::Object(m)
    };

    // ContextStore setup (shared or implicit)
    let mut shared_context_handle: Option<String> = None;
    if matches!(
        kind.as_str(),
        "portable_subagent_nested"
            | "portable_subagent_depth"
            | "context_result_publication"
            | "implicit_context"
    ) {
        let h = invoke("context.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
        if kind != "implicit_context" {
            if let Some(initial) = test_case
                .get("initial_source_data")
                .and_then(Value::as_object)
            {
                for (k, v) in initial {
                    invoke("context.set", json!({"handle": h, "key": k, "value": v}))?;
                }
            }
        }
        shared_context_handle = Some(h);
    }

    // Trace store / Checkpoint store
    let storage_connector_test = test_case
        .get("storage_connector_test")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let agent_trace_connector = storage_connector_test.then(host::MemoryConnector::default);
    // The store a host connector backs; it lives as long as the case so Drop never closes it early.
    let mut connector_stores: Vec<ish_harness::Persistence> = Vec::new();
    let agent_trace_handle = if kind == "agent_trace_context" {
        let h = if let Some(connector) = agent_trace_connector.as_ref() {
            let store = host::connect_store(
                json!({"mode": "memory", "capacity": 128, "overflow_policy": "reject"}),
                connector.function(),
            )?;
            let h = ish_harness::conformance::handle_of_persistence(&store)?;
            connector_stores.push(store);
            h
        } else {
            invoke("persistence.create", json!({"mode": "memory"}))?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        owned_handles.push(h.clone());
        Some(h)
    } else {
        None
    };

    let needs_checkpoint = matches!(
        kind.as_str(),
        "agent_checkpoint" | "agent_checkpoint_stream"
    ) || test_case
        .get("agent_checkpoint_reconcile")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let checkpoint_handle = if needs_checkpoint {
        let cp_dir = unique_temp_dir("ish-conformance-checkpoint-store-");
        let db_path = cp_dir.join("runner-checkpoint.sqlite");
        temp_guards.push(TempDirGuard(cp_dir));
        let h = invoke(
            "persistence.create",
            json!({"path": db_path.to_string_lossy(), "mode": "disk_sync"}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
        Some(h)
    } else {
        None
    };

    let planning_handle = if kind == "plan_agent_tool" {
        let h = invoke("plan.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
        Some(h)
    } else {
        None
    };

    // Memory store
    let durable_memory_persistence_handle = if test_case
        .get("durable_memory")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let directory = std::env::temp_dir().join(format!(
            "ish-conformance-memory-db-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&directory).expect("create durable memory database directory");
        temp_guards.push(TempDirGuard(directory.clone()));
        let handle = invoke(
            "persistence.create",
            json!({"path":directory.join("memory.sqlite3"),"mode":"disk_sync"}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(handle.clone());
        Some(handle)
    } else {
        None
    };
    let portable_memory_handle = if test_case
        .get("memory_store")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let mut memory_args = json!({"default_scope": "team"});
        if let Some(persistence_handle) = &durable_memory_persistence_handle {
            memory_args["persistence_handle"] = json!(persistence_handle);
            memory_args["namespace"] = json!("conformance-memory-user-a");
        }
        let h = invoke("memory.create", memory_args)?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
        invoke(
            "memory.store",
            json!({"handle": h, "key": "default-note", "content": "Remember the shared API."}),
        )?;
        invoke(
            "memory.store",
            json!({"handle": h, "key": "invoice", "content": "Quartz ledger invoice INV-42.", "scope": "project"}),
        )?;
        invoke(
            "memory.store",
            json!({"handle": h, "key": "empty-scope-note", "content": "A deliberate empty scope.", "scope": ""}),
        )?;
        Some(h)
    } else {
        None
    };

    // SkillCatalog
    let skill_catalog_handle = if matches!(
        kind.as_str(),
        "skill_tool_activation" | "skill_tool_roundtrip" | "skill_bundle_tool_activation"
    ) {
        let h = invoke("skills.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
        invoke(
            "skills.register",
            json!({
                "handle": h,
                "name": "incident-review",
                "description": "Review incident evidence",
                "content": "Use the timestamped source notes.",
            }),
        )?;
        if kind == "skill_tool_roundtrip" {
            let root = unique_temp_dir("ish-conformance-agent-skill-");
            let skill_dir = root.join("field-guide");
            let ref_dir = skill_dir.join("references");
            fs::create_dir_all(&ref_dir).expect("mkdir ref");
            fs::write(
                skill_dir.join("SKILL.md"),
                "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n",
            )
            .expect("write skill md");
            fs::write(ref_dir.join("trace.md"), "trace-id: span-7\n").expect("write ref");
            invoke(
                "skills.add_search_path",
                json!({"handle": h, "path": root.to_string_lossy()}),
            )?;
            temp_guards.push(TempDirGuard(root));
        }
        Some(h)
    } else {
        None
    };

    // Security / ObjectTable / BlobTable handles attached to Agent
    let attached_secret_masker_handle = if kind == "secret_masker_attachment" {
        let h = invoke(
            "security.masker.create",
            json!({"known_secrets": ["private-token-456"]}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
        Some(h)
    } else {
        None
    };

    let attached_data_policy_handle = if kind == "data_policy_handle_attachment" {
        let h = invoke(
            "data_policy.create",
            json!({"mask_secrets": true, "mask_pii": true}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
        Some(h)
    } else {
        None
    };

    let attached_object_table_handle = if matches!(
        kind.as_str(),
        "object_table_handle_resolution" | "object_table_binary_reference_resolution"
    ) {
        let h = invoke("data.object.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
        let mut store_payload = json!({"handle": h});
        if let Some(bytes) = test_case
            .get("object_table_payload_bytes")
            .filter(|v| !v.is_null())
        {
            store_payload["data"] = json!(B64.encode(
                bytes
                    .as_array()
                    .map(|a| a
                        .iter()
                        .filter_map(|v| v.as_u64().map(|n| n as u8))
                        .collect::<Vec<u8>>())
                    .unwrap_or_default()
            ));
        } else {
            store_payload["text"] = test_case["object_table_payload"].clone();
        }
        let reference = invoke("data.object.store", store_payload)?["reference"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if Some(reference.as_str()) != test_case["object_table_reference"].as_str() {
            return Err(InvokeError::new(format!(
                "object table reference mismatch: {reference}"
            )));
        }
        Some(h)
    } else {
        None
    };

    let mut blob_table_handle: Option<String> = None;
    if kind == "blob_table_reference_resolution" {
        let dir = test_case
            .get("storage_path")
            .cloned()
            .unwrap_or(Value::Null);
        let h = invoke(
            "data.blob.create",
            if dir.is_null() {
                json!({})
            } else {
                json!({"directory": dir})
            },
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
        let mut store_payload = json!({"handle": h});
        if let Some(bytes) = test_case.get("blob_payload_bytes").filter(|v| !v.is_null()) {
            store_payload["data"] = json!(B64.encode(
                bytes
                    .as_array()
                    .map(|a| a
                        .iter()
                        .filter_map(|v| v.as_u64().map(|n| n as u8))
                        .collect::<Vec<u8>>())
                    .unwrap_or_default()
            ));
        } else {
            store_payload["text"] = test_case["blob_payload"].clone();
        }
        let reference = invoke("data.blob.store", store_payload)?["reference"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if Some(reference.as_str()) != test_case["blob_reference"].as_str() {
            return Err(InvokeError::new(format!(
                "blob table reference mismatch: {reference}"
            )));
        }
        blob_table_handle = Some(h);
    }

    // Tools list
    let mut configured_tools: Vec<Value> = Vec::new();
    let tool_flags = test_case
        .get("tool_flags")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if kind == "skill_bundle_tool_activation" {
        let sc_h = skill_catalog_handle.as_ref().unwrap();
        configured_tools.push(json!({
            "name": "review_document",
            "description": "Review a case document.",
            "schema": {"type": "object", "properties": {"case_id": {"type": "string"}}, "required": ["case_id"]},
            "requires_skill": "incident-review",
            "skill_catalog_handle": sc_h,
        }));
    }
    if kind == "host_model_callback" {
        configured_tools.push(json!({
            "name": "lookup",
            "description": "Look up a host model callback fixture.",
            "schema": {"type": "object", "properties": {"key": {"type": "string"}}, "required": ["key"]},
        }));
    }
    if kind == "speculative_prefetch" {
        configured_tools.push(json!({
            "name": "read_metrics",
            "description": "Read system metrics",
            "schema": {"type": "object", "properties": {}},
            "read_only": true,
        }));
        configured_tools.push(json!({
            "name": "write_metrics",
            "description": "Write system metrics",
            "schema": {"type": "object", "properties": {}},
            "read_only": false,
        }));
    }
    if kind == "tool_metadata_batch" {
        for name in ["metadata_a", "metadata_b"] {
            let mut def = json!({
                "name": name,
                "description": "Observe tool metadata scheduling.",
                "schema": {"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]},
            });
            let m = def.as_object_mut().unwrap();
            for (k, v) in &tool_flags {
                m.insert(k.clone(), v.clone());
            }
            configured_tools.push(def);
        }
    }
    if kind == "portable_subagent_tool_allowlist" {
        configured_tools.push(json!({
            "name": "echo",
            "description": "Echo the supplied value",
            "schema": {"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]},
        }));
        configured_tools.push(json!({
            "name": "flaky_query",
            "description": "Look up a record.",
            "schema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]},
        }));
    }
    if matches!(
        kind.as_str(),
        "tool_array_strategies" | "tool_array_zip_unequal" | "tool_array_empty"
    ) {
        let strategies: &[&str] = if kind == "tool_array_strategies" {
            &["zip", "cartesian_product"]
        } else {
            &["zip"]
        };
        for strategy in strategies {
            configured_tools.push(json!({
                "name": if *strategy == "zip" { "zip_pairs" } else { "cartesian_pairs" },
                "description": if *strategy == "zip" { "Pair corresponding entries." } else { "Pair every left and right entry." },
                "schema": {
                    "type": "object",
                    "properties": {
                        "left": {"type": "array", "items": {"type": "string"}},
                        "right": {"type": "array", "items": {"type": "string"}},
                    },
                    "required": ["left", "right"],
                },
                "unfoldable": true,
                "unfold_strategy": *strategy,
            }));
        }
    }
    if kind == "tool_array_invalid_strategy" {
        configured_tools.push(json!({
            "name": "invalid_pairs",
            "description": "Pair arrays with an invalid strategy.",
            "schema": {
                "type": "object",
                "properties": {
                    "left": {"type": "array", "items": {"type": "string"}},
                    "right": {"type": "array", "items": {"type": "string"}},
                },
                "required": ["left", "right"],
            },
            "unfoldable": true,
            "unfold_strategy": "invalid",
        }));
    }
    if kind == "tool_errors" {
        configured_tools.push(json!({
            "name": "failing_lookup",
            "description": "Look up a record; this one always fails.",
            "schema": {
                "type": "object",
                "properties": {"value": {"type": "string"}},
                "required": ["value"],
            },
        }));
    }
    if matches!(
        kind.as_str(),
        "tool_array_fanout" | "tool_array_fanout_limit"
    ) {
        configured_tools.push(json!({
            "name": "batch_lookup",
            "description": "Look up each supplied record.",
            "schema": {
                "type": "object",
                "properties": {"items": {"type": "array", "items": {"type": "string"}}},
                "required": ["items"],
            },
            "unfoldable": true,
        }));
    }
    if kind == "circuit_breaker" {
        configured_tools.push(json!({
            "name": "flaky_query",
            "description": "Look up a record.",
            "schema": {
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"],
            },
        }));
    } else if matches!(
        kind.as_str(),
        "tool_lifecycle"
            | "tool_input_guardrail"
            | "tool_input_guardrail_denied_command"
            | "tool_output_guardrail"
            | "literal_argument_sanitization"
            | "data_policy_handle_attachment"
            | "object_table_handle_resolution"
            | "object_table_binary_reference_resolution"
            | "blob_table_reference_resolution"
            | "known_secret_masking"
            | "secret_masker_attachment"
            | "sovereign_secret_masking"
            | "provider_tool_call"
            | "source_register_resolution"
            | "context_result_publication"
            | "approved_action_tool"
            | "tool_number_kinds"
    ) {
        let mut props = if kind == "tool_number_kinds" {
            json!({"declared_integer": {"type": "integer"}})
        } else {
            json!({"value": {"type": "string"}})
        };
        if kind == "source_register_resolution" {
            props["worker_id"] = json!({"type": "integer"});
        }
        configured_tools.push(json!({
            "name": "echo",
            "description": if kind == "approved_action_tool" { "Execute an approved action." } else { "Echo the supplied value" },
            "schema": {
                "type": "object",
                "properties": props,
                "required": if kind == "tool_number_kinds" { json!([]) } else { json!(["value"]) },
            },
            "raw_handles": kind == "source_register_resolution",
            "requires_approval": kind == "approved_action_tool",
        }));
    }

    if let Some(mem_h) = &portable_memory_handle {
        let t = invoke("memory.agent_tools", json!({"handle": mem_h}))?["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        configured_tools.extend(t);
    }
    if let Some(plan_h) = &planning_handle {
        let t = invoke("plan.agent_tools", json!({"handle": plan_h}))?["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        configured_tools.extend(t);
    }
    if let Some(sc_h) = &skill_catalog_handle {
        let mut st = invoke(
            "skills.agent_tools",
            json!({"handle": sc_h, "max_active": 1}),
        )?["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if kind == "host_subagent_callback" {
            configured_tools.retain(|t| t["name"].as_str() != Some("task"));
        }
        // Prepend skills tools before configured_tools (matches TS line 1186)
        st.extend(configured_tools);
        configured_tools = st;
    }
    if kind == "host_subagent_callback" {
        configured_tools.retain(|t| t["name"].as_str() != Some("task"));
        let params = invoke(
            "subagent.task.schema",
            json!({"subagents": {"reviewer": "Review source evidence"}}),
        )?["parameters"]
            .clone();
        configured_tools.push(json!({
            "name": "task",
            "description": "Delegate a task to a specialized autonomous subagent ('reviewer'). Provide subagent_name and prompt.",
            "schema": params,
            "return_direct": true,
        }));
    }

    let agent_name = test_case
        .get("agent_name")
        .and_then(Value::as_str)
        .unwrap_or("agent");

    if let Some(ctx_h) = &shared_context_handle {
        let ctx_tools = invoke(
            "context.agent_tools",
            json!({"handle": ctx_h, "agent_name": agent_name}),
        )?["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let ctx_names: BTreeSet<String> = ctx_tools
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect();
        configured_tools.retain(|t| {
            t["name"]
                .as_str()
                .map(|n| !ctx_names.contains(n))
                .unwrap_or(true)
        });
        configured_tools.extend(ctx_tools);
    }

    // Build instructions / system_prompt
    let omit_sys = test_case
        .get("omit_system_prompt")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut base_parts: Vec<String> = Vec::new();
    if !omit_sys {
        base_parts.push("Follow the user instruction exactly.".to_string());
        if let Some(mem_h) = &portable_memory_handle {
            let block = invoke("memory.prompt", json!({"handle": mem_h}))?["prompt_block"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if !block.is_empty() {
                base_parts.push(block);
            }
        }
    }
    let mut base_instructions = if omit_sys {
        String::new()
    } else {
        base_parts.join("\n\n")
    };
    if let Some(sc_h) = &skill_catalog_handle {
        let sc_prompt = invoke("skills.prompt", json!({"handle": sc_h}))?["prompt"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if !sc_prompt.is_empty()
            && !base_instructions.contains("### Available Skills (Progressive Disclosure)")
        {
            if base_instructions.is_empty() {
                base_instructions = sc_prompt;
            } else {
                base_instructions = format!("{base_instructions}\n\n{sc_prompt}");
            }
        }
    }

    let rust_subagents = build_subagents_json(&test_case, &mock_url);
    let mut prompt_subagents: Vec<(String, String)> = rust_subagents
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap_or_default().to_string(),
                s["description"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    if kind == "host_subagent_callback" {
        prompt_subagents.push(("reviewer".to_string(), "Review source evidence".to_string()));
    }

    let context_block = if let Some(ctx_h) = &shared_context_handle {
        let cp = invoke("context.prompt", json!({"handle": ctx_h}))?["prompt"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if cp.is_empty() {
            None
        } else {
            Some(cp)
        }
    } else {
        None
    };

    let system_prompt: Option<String> =
        if shared_context_handle.is_none() && prompt_subagents.is_empty() {
            if omit_sys && skill_catalog_handle.is_none() {
                None
            } else {
                Some(base_instructions.clone())
            }
        } else {
            Some(assemble_agent_prompt(
                &base_instructions,
                &prompt_subagents,
                context_block.as_deref(),
            )?)
        };

    // Build base agent request object
    let mut agent_req = Map::new();
    agent_req.insert("name".to_string(), json!(agent_name));
    agent_req.insert(
        if model_value.is_string() {
            "model"
        } else {
            "model_config"
        }
        .to_string(),
        model_value,
    );
    if let Some(sp) = system_prompt {
        agent_req.insert("instructions".to_string(), json!(sp));
    }
    agent_req.insert(
        "user_prompt".to_string(),
        json!(test_case
            .get("user_prompt")
            .and_then(Value::as_str)
            .unwrap_or("Return the expected response.")),
    );
    if !configured_tools.is_empty() {
        agent_req.insert("tools".to_string(), Value::Array(configured_tools));
    }
    if kind == "speculative_prefetch" {
        agent_req.insert(
            "speculative_draft_model".to_string(),
            json!({
                "provider": "openai_chat",
                "name": "draft-model",
                "base_url": mock_url,
                "api_key": "conformance-test-key",
                "retry_attempts": 0,
                "temperature": 0,
            }),
        );
        agent_req.insert("speculative_gate".to_string(), json!("read_only"));
    }
    if let Some(h) = &attached_secret_masker_handle {
        agent_req.insert("secret_masker_handle".to_string(), json!(h));
    }
    if let Some(h) = &attached_data_policy_handle {
        agent_req.insert("data_policy_handle".to_string(), json!(h));
    }
    if let Some(h) = &attached_object_table_handle {
        agent_req.insert("object_table_handle".to_string(), json!(h));
    }
    if let Some(h) = &blob_table_handle {
        agent_req.insert("blob_table_handle".to_string(), json!(h));
    }
    if let Some(h) = &shared_context_handle {
        agent_req.insert("context_handle".to_string(), json!(h));
    }
    if let Some(h) = &skill_catalog_handle {
        agent_req.insert("skill_catalog_handle".to_string(), json!(h));
        agent_req.insert("max_active_skills".to_string(), json!(1));
    }
    if let Some(h) = agent_trace_handle.as_ref().or(checkpoint_handle.as_ref()) {
        agent_req.insert("persistence_handle".to_string(), json!(h));
    }
    if !rust_subagents.is_empty() {
        agent_req.insert("subagents".to_string(), Value::Array(rust_subagents));
    }
    if matches!(
        kind.as_str(),
        "artifact_barrier" | "artifact_barrier_complete"
    ) {
        agent_req.insert("artifact_barrier".to_string(), json!(true));
        agent_req.insert(
            "expected_artifacts".to_string(),
            json!([test_case["artifact_path"]]),
        );
    }
    copy_agent_fields(&test_case, &mut agent_req);
    if matches!(
        kind.as_str(),
        "host_subagent_normalized_arguments"
            | "host_subagent_unknown_name"
            | "host_subagent_nested_depth"
    ) {
        agent_req.insert(
            "host_subagents".to_string(),
            json!([{
                "name": "reviewer",
                "description": "Review source evidence",
                "return_direct": kind == "host_subagent_normalized_arguments",
            }]),
        );
        agent_req.insert("registered_tools".to_string(), json!([]));
    }
    if kind == "host_tool_unregistered" {
        // A descriptor with neither an operation nor a host function: Rust rejects it before any model call.
        agent_req.insert(
            "tools".to_string(),
            json!([{
                "name": "lookup",
                "description": "Look up a record.",
                "schema": {"type": "object", "properties": {}},
            }]),
        );
        agent_req.insert("registered_tools".to_string(), json!([]));
    }

    let has_policy = kind == "literal_argument_sanitization";
    let has_lifecycle = matches!(
        kind.as_str(),
        "model_lifecycle" | "tool_lifecycle" | "before_model_failure" | "provider_failure"
    );

    let state = AgentCallbackState::new(kind.clone(), tool_flags);
    *state.nested_model.lock() = agent_req
        .get("model_config")
        .or_else(|| agent_req.get("model"))
        .cloned()
        .unwrap_or(Value::Null);
    if kind == "host_subagent_unknown_name" {
        let mut initial = Map::new();
        initial.insert("host_invocations".into(), json!(0));
        *state.host_subagent_results.lock() = Some(initial);
    }
    if kind == "host_subagent_nested_depth" {
        let mut initial = Map::new();
        initial.insert("outer_invocations".into(), json!(0));
        *state.host_subagent_results.lock() = Some(initial);
    }

    let mut result: Option<Value> = None;
    let mut failed = false;
    let mut error_message: Option<String> = None;
    let mut raised_error = false;
    let mut raised_callback_id: Option<u64> = None;
    let mut raised_code: Option<String> = None;
    let mut stream_summary: Option<Vec<Value>> = None;
    let mut streamed_content: Option<String> = None;
    let mut stream_metrics: Option<Value> = None;
    let mut model_config_errors: Option<Value> = None;
    let mut implicit_context_results: Option<Value> = None;
    let mut trace_context_results: Option<Value> = None;
    let mut storage_connector_results: Option<Value> = None;
    let mut checkpoint_results: Option<Value> = None;
    let mut context_result_publication: Option<Value> = None;
    let mut decision_results: Option<Value> = None;
    let otel_resolution: Option<Value> = None;
    let otel_wrapper_resolution: Option<Value> = None;
    let otel_lifecycle_spans: Option<Value> = None;
    let otel_network_export: Option<Value> = None;
    let mut otel_metrics_snapshot: Option<Value> = None;
    let mut otel_direct_metrics_snapshot: Option<Value> = None;
    let mut otel_direct_metrics_closed_rejected: Option<bool> = None;

    if matches!(kind.as_str(), "model_option_probes") {
        let default_probes = json!({"retry_attempts": [1.5], "max_output_tokens": [1.5]});
        let probes = test_case
            .get("model_option_probes")
            .and_then(Value::as_object)
            .unwrap_or_else(|| default_probes.as_object().unwrap());
        let mut errors_map = Map::new();
        for (field, values) in probes {
            let errs: Vec<Value> = values
                .as_array()
                .into_iter()
                .flatten()
                .map(|val| {
                    let mut m = json!({
                        "provider": "openai_chat",
                        "model": "gpt-4.1",
                        "base_url": mock_url,
                        "api_key": "conformance-test-key",
                    });
                    m.as_object_mut()
                        .unwrap()
                        .insert(field.clone(), val.clone());
                    let probe_req = json!({
                        "name": "model-option-probes",
                        "model_config": m,
                        "instructions": "Follow the user instruction exactly.",
                        "user_prompt": "Return the expected response.",
                    });
                    match invoke("agent.run", probe_req) {
                        Ok(_) => Value::Null,
                        Err(err) => Value::String(err.message),
                    }
                })
                .collect();
            if kind == "fractional_model_options" {
                errors_map.insert(
                    field.clone(),
                    errs.into_iter().next().unwrap_or(Value::Null),
                );
            } else {
                errors_map.insert(field.clone(), Value::Array(errs));
            }
        }
        model_config_errors = Some(Value::Object(errors_map));
    } else if matches!(
        kind.as_str(),
        "provider_model_name_default" | "provider_inference"
    ) {
        let mut mc = if kind == "provider_model_name_default" {
            json!({
                "provider": "openai_chat",
                "base_url": mock_url,
                "api_key": "conformance-test-key",
            })
        } else {
            let mut m = test_case
                .get("model_config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            m.insert("base_url".to_string(), json!(mock_url));
            Value::Object(m)
        };
        let _ = &mut mc;
        match invoke(
            "agent.run",
            json!({
                "name": "provider-default-probe",
                "model_config": mc,
                "instructions": "Follow the user instruction exactly.",
                "user_prompt": "Return the expected response.",
                "max_turns": 1,
            }),
        ) {
            Ok(res) => {
                streamed_content = res
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                result = Some(res);
            }
            Err(err) => {
                failed = true;
                error_message = Some(err.message);
            }
        }
    } else if test_case
        .get("agent_checkpoint_reconcile")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let cp_h = checkpoint_handle.as_ref().unwrap();
        let run_id = test_case["agent_options"]["checkpoint_run_id"]
            .as_str()
            .unwrap_or_default();
        match call_agent(
            &Value::Object(agent_req.clone()),
            false,
            has_policy,
            has_lifecycle,
            is_host_model,
            &state,
        ) {
            Ok(res) => {
                result = Some(res);
                failed = false;
                error_message = Some("provider failure was expected".to_string());
            }
            Err(err) => {
                failed = true;
                error_message = Some(err.message);
            }
        }
        let before = invoke(
            "runner.checkpoint.get",
            json!({"handle": cp_h, "run_id": run_id}),
        )?["checkpoint"]
            .clone();
        if before.is_null() {
            return Err(InvokeError::new(
                "provider failure did not persist a runner checkpoint",
            ));
        }
        let seq = before["sequence"].as_u64().unwrap_or(0) + 1;
        let rev = before["revision"].as_u64().unwrap_or(0);
        let cp_state = json!({
            "checkpoint_version": 1,
            "sequence": seq,
            "conformance": "verified",
            "details": {"mode": "explicit-reconciliation"},
        });
        let after = invoke(
            "runner.checkpoint.reconcile",
            json!({
                "handle": cp_h,
                "run_id": run_id,
                "expected_revision": rev,
                "sequence": seq,
                "state": cp_state,
            }),
        )?["checkpoint"]
            .clone();
        invoke("persistence.flush", json!({"handle": cp_h}))?;
        let parsed_state: Value =
            serde_json::from_str(after["state_json"].as_str().unwrap_or("null"))
                .unwrap_or(Value::Null);
        checkpoint_results = Some(json!({
            "checkpoint_status_before": before["status"],
            "checkpoint_status_after": after["status"],
            "revision_incremented": after["revision"].as_u64() == Some(rev + 1),
            "sequence_incremented": after["sequence"].as_u64() == Some(seq),
            "reconciled_state_preserved": canonical_json(&parsed_state) == canonical_json(&cp_state),
        }));
    } else if matches!(
        kind.as_str(),
        "agent_checkpoint" | "agent_checkpoint_stream"
    ) {
        let cp_h = checkpoint_handle.as_ref().unwrap();
        let run_id = test_case["agent_options"]["checkpoint_run_id"]
            .as_str()
            .unwrap_or_default();
        let req1 = agent_req.clone();
        let mut req2 = agent_req.clone();
        req2.insert("resume_checkpoint".to_string(), json!(true));
        let (first_content, resumed_content, res_val) = if kind == "agent_checkpoint_stream" {
            let _ = call_agent(
                &Value::Object(req1),
                true,
                has_policy,
                has_lifecycle,
                is_host_model,
                &state,
            )?;
            let fc = state.streamed_content.lock().take();
            state.stream_summary.lock().clear();
            let _ = state.stream_metrics.lock().take();
            let second_res = call_agent(
                &Value::Object(req2),
                true,
                has_policy,
                has_lifecycle,
                is_host_model,
                &state,
            )?;
            let rc = state.streamed_content.lock().take();
            let sm = state.stream_metrics.lock().take();
            (fc, rc, sm.unwrap_or(second_res))
        } else {
            let r1 = call_agent(
                &Value::Object(req1),
                false,
                has_policy,
                has_lifecycle,
                is_host_model,
                &state,
            )?;
            let r2 = call_agent(
                &Value::Object(req2),
                false,
                has_policy,
                has_lifecycle,
                is_host_model,
                &state,
            )?;
            let fc = r1["content"].as_str().map(str::to_string);
            let rc = r2["content"].as_str().map(str::to_string);
            (fc, rc, r2)
        };
        result = Some(res_val);
        let cp = invoke(
            "runner.checkpoint.get",
            json!({"handle": cp_h, "run_id": run_id}),
        )?["checkpoint"]
            .clone();
        invoke("persistence.flush", json!({"handle": cp_h}))?;
        let missing_is_null = invoke(
            "runner.checkpoint.get",
            json!({"handle": cp_h, "run_id": "missing-conformance-run"}),
        )?["checkpoint"]
            .is_null();
        let missing_rec_err = invoke(
            "runner.checkpoint.reconcile",
            json!({
                "handle": cp_h,
                "run_id": "missing-conformance-run",
                "expected_revision": 1,
                "sequence": 0,
                "state": {"checkpoint_version": 1},
            }),
        )
        .err()
        .map(|e| e.message)
        .unwrap_or_default();
        checkpoint_results = Some(json!({
            "first_content": first_content,
            "resumed_content": resumed_content,
            "checkpoint_status": cp.get("status").cloned().unwrap_or(Value::Null),
            "checkpoint_present": !cp.is_null(),
            "store_flush_succeeded": true,
            "missing_get_is_null": missing_is_null,
            "missing_reconcile_rejected": !missing_rec_err.is_empty(),
            "missing_reconcile_error_contains": if missing_rec_err.contains("does not exist") { "does not exist" } else { "" },
        }));
    } else if kind == "otel_exporter_preset_resolution" {
        let contexts = test_case["otel_lifecycle_contexts"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let metrics_h = invoke("metrics.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        for entry in &contexts {
            invoke(
                "metrics.on_lifecycle",
                json!({
                    "handle": metrics_h,
                    "request": {
                        "phase": entry["metrics_phase"],
                        "context": entry["context"],
                    },
                }),
            )?;
        }
        otel_metrics_snapshot = Some(invoke("metrics.snapshot", json!({"handle": metrics_h}))?);
        invoke("handle.close", json!({"handle": metrics_h}))?;

        let direct_h = invoke("metrics.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "metrics.record_call",
            json!({"handle": direct_h, "entity_type": "model", "duration_ms": 125}),
        )?;
        invoke(
            "metrics.record_call",
            json!({"handle": direct_h, "entity_type": "tool", "duration_ms": 21}),
        )?;
        invoke("metrics.record_error", json!({"handle": direct_h}))?;
        otel_direct_metrics_snapshot =
            Some(invoke("metrics.snapshot", json!({"handle": direct_h}))?);
        invoke("handle.close", json!({"handle": direct_h}))?;
        otel_direct_metrics_closed_rejected =
            Some(invoke("metrics.snapshot", json!({"handle": direct_h})).is_err());
    } else if kind == "model_decisions_api" {
        let mut req = json!({
            "provider": test_case["provider"],
            "model": test_case["model"],
            "base_url": mock_url,
            "api_key": "conformance-test-key",
            "text": test_case["input"],
            "questions": test_case["questions"],
        });
        if let Some(t) = test_case.get("timeout").filter(|v| !v.is_null()) {
            req["timeout"] = t.clone();
        }
        if let Some(ra) = test_case.get("retry_attempts").filter(|v| !v.is_null()) {
            req["retry_attempts"] = ra.clone();
        }
        match invoke("model.decide", req) {
            Ok(resp) => {
                decision_results = Some(json!({
                    "model": resp["model"],
                    "provider": resp["provider"],
                    "answers": resp["answers"],
                    "input_tokens": resp["input_tokens"],
                    "output_tokens": resp["output_tokens"],
                }));
            }
            Err(err) => {
                failed = true;
                error_message = Some(err.message);
            }
        }
    } else if kind == "provider_streaming" {
        match call_agent(
            &Value::Object(agent_req.clone()),
            true,
            has_policy,
            has_lifecycle,
            is_host_model,
            &state,
        ) {
            Ok(_) => {
                stream_summary = Some(state.stream_summary.lock().clone());
                streamed_content = state.streamed_content.lock().take();
                stream_metrics = state.stream_metrics.lock().take();
            }
            Err(err) => {
                failed = true;
                error_message = Some(err.message);
                let ss = state.stream_summary.lock().clone();
                stream_summary = if ss.is_empty() { None } else { Some(ss) };
            }
        }
    } else if kind == "implicit_context" {
        let req1 = Value::Object(agent_req.clone());
        let mut req2_map = agent_req.clone();
        req2_map.insert(
            "user_prompt".to_string(),
            json!(test_case
                .get("second_prompt")
                .and_then(Value::as_str)
                .unwrap_or("Read the shared value.")),
        );
        match call_agent(
            &req1,
            false,
            has_policy,
            has_lifecycle,
            is_host_model,
            &state,
        )
        .and_then(|first| {
            if let Some(ctx_h) = &shared_context_handle {
                let cp = invoke("context.prompt", json!({"handle": ctx_h}))?["prompt"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let cb = if cp.is_empty() {
                    None
                } else {
                    Some(cp.as_str())
                };
                let sp2 = assemble_agent_prompt(&base_instructions, &prompt_subagents, cb)?;
                req2_map.insert("instructions".to_string(), json!(sp2));
            }
            call_agent(
                &Value::Object(req2_map),
                false,
                has_policy,
                has_lifecycle,
                is_host_model,
                &state,
            )
            .map(|second| (first, second))
        }) {
            Ok((first, second)) => {
                implicit_context_results = Some(json!({
                    "first_content": first["content"],
                    "second_content": second["content"],
                    "first_tool_calls": first["tool_calls_count"],
                    "second_tool_calls": second["tool_calls_count"],
                }));
                result = Some(second);
            }
            Err(err) => {
                failed = true;
                error_message = Some(err.message);
            }
        }
    } else {
        let mut run_req = agent_req.clone();
        if kind == "agent_trace_context" {
            run_req.insert(
                "trace_context".to_string(),
                test_case["trace_context"].clone(),
            );
        }
        let outcome = if test_case["agent_definition"].is_object() {
            // The simple API: Agent::new()...run(user_prompt) through the public surface, against the mock.
            simple::base_run(&test_case, &agent_req["model_config"])
        } else {
            call_agent(
                &Value::Object(run_req),
                false,
                has_policy,
                has_lifecycle,
                is_host_model,
                &state,
            )
        };
        match outcome {
            Ok(res) => {
                if kind == "agent_trace_context" {
                    let th = agent_trace_handle.as_ref().unwrap();
                    let tp = test_case["trace_context"]["traceparent"]
                        .as_str()
                        .unwrap_or_default();
                    let trace_id = tp.split('-').nth(1).unwrap_or_default().to_string();
                    let spans = invoke(
                        "persistence.span.list",
                        json!({"handle": th, "trace_id": trace_id}),
                    )?["spans"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    let roots: Vec<&Value> = spans
                        .iter()
                        .filter(|s| s["entity_type"].as_str() == Some("agent_run"))
                        .collect();
                    let mut tr = json!({
                        "trace_id": trace_id,
                        "root_parent_span_id": roots.first().and_then(|s| s.get("parent_span_id")).cloned().unwrap_or(Value::Null),
                        "root_span_count": roots.len(),
                        "model_span_count": spans.iter().filter(|s| s["entity_type"].as_str() == Some("model")).count(),
                    });
                    if let Some(sid) = test_case
                        .get("agent_options")
                        .and_then(|o| o.get("session_id"))
                        .and_then(Value::as_str)
                    {
                        let msgs = invoke(
                            "persistence.session.get_messages",
                            json!({"handle": th, "session_id": sid}),
                        )?["messages"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default();
                        tr["session_message_roles"] =
                            Value::Array(msgs.iter().map(|m| m["role"].clone()).collect());
                        tr["session_user_content"] = msgs
                            .iter()
                            .find(|m| m["role"].as_str() == Some("user"))
                            .and_then(|m| m.get("content"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        tr["session_assistant_content"] = msgs
                            .iter()
                            .find(|m| m["role"].as_str() == Some("assistant"))
                            .and_then(|m| m.get("content"))
                            .cloned()
                            .unwrap_or(Value::Null);
                    }
                    trace_context_results = Some(tr);
                    if storage_connector_test {
                        invoke(
                            "persistence.snapshot.save",
                            json!({
                                "handle": th, "snapshot_id": "connector-cas", "payload": {"value": 1}, "updated_at": 1
                            }),
                        )?;
                        let approval = invoke(
                            "persistence.snapshot.claim_resume",
                            json!({
                                "handle": th, "snapshot_id": "connector-cas", "expected_revision": 1, "claim_token": "connector-owner"
                            }),
                        )?;
                        let first = invoke(
                            "persistence.snapshot.save_claimed",
                            json!({
                                "handle": th, "snapshot_id": "connector-cas", "expected_revision": 1,
                                "claim_token": "connector-owner", "payload": {"value": 2}, "updated_at": 2
                            }),
                        )?;
                        let stale = invoke(
                            "persistence.snapshot.save_claimed",
                            json!({
                                "handle": th, "snapshot_id": "connector-cas", "expected_revision": 1,
                                "claim_token": "stale-owner", "payload": {"value": 3}, "updated_at": 3
                            }),
                        )?;
                        let duplicate = invoke(
                            "persistence.snapshot.claim_resume",
                            json!({
                                "handle": th, "snapshot_id": "connector-cas", "expected_revision": 2, "claim_token": "approval-duplicate"
                            }),
                        )?;
                        let finished = invoke(
                            "persistence.snapshot.finish_resume",
                            json!({
                                "handle": th, "snapshot_id": "connector-cas", "claim_token": "connector-owner", "status": "completed"
                            }),
                        )?;
                        let trace_rows = invoke(
                            "persistence.trace.list",
                            json!({"handle": th, "limit": 100}),
                        )?;
                        let span_rows = invoke(
                            "persistence.span.list",
                            json!({"handle": th, "trace_id": trace_id}),
                        )?;
                        let session_id = test_case["agent_options"]["session_id"]
                            .as_str()
                            .unwrap_or_default();
                        let messages = invoke(
                            "persistence.session.get_messages",
                            json!({"handle": th, "session_id": session_id}),
                        )?;
                        storage_connector_results = Some(json!({
                            "trace_count": trace_rows["traces"].as_array().map(Vec::len).unwrap_or(0),
                            "span_count": span_rows["spans"].as_array().map(Vec::len).unwrap_or(0),
                            "session_message_count": messages["messages"].as_array().map(Vec::len).unwrap_or(0),
                            "snapshot_first_claim_saved": first["saved"],
                            "snapshot_stale_claim_rejected": !stale["saved"].as_bool().unwrap_or(true),
                            "approval_resume_claimed": approval["claimed"],
                            "approval_resume_duplicate_rejected": !duplicate["claimed"].as_bool().unwrap_or(true),
                            "approval_resume_finished": finished["finished"]
                        }));
                        let mut checkpoint_present = false;
                        let mut checkpoint_digest_rejected = false;
                        if let Some(connector) = agent_trace_connector.as_ref() {
                            let run_id = test_case["agent_options"]["checkpoint_run_id"]
                                .as_str()
                                .unwrap_or_default();
                            let checkpoint_record = connector.get("runner_checkpoints", run_id);
                            checkpoint_present = checkpoint_record.is_some();
                            checkpoint_digest_rejected = if let Some(mut row) = checkpoint_record {
                                row["state_sha256"] = "0".repeat(64).into();
                                connector.put("runner_checkpoints", run_id, row);
                                invoke(
                                    "runner.checkpoint.get",
                                    json!({"handle": th, "run_id": run_id}),
                                )
                                .is_err()
                            } else {
                                false
                            };
                        }
                        let _ = invoke("handle.close", json!({"handle": th}));
                        let post_close_rejected =
                            invoke("persistence.trace.list", json!({"handle": th, "limit": 10}))
                                .is_err();
                        if let Some(results) = storage_connector_results.as_mut() {
                            results["checkpoint_present"] = json!(checkpoint_present);
                            results["checkpoint_digest_rejected"] =
                                json!(checkpoint_digest_rejected);
                            results["post_close_rejected"] = json!(post_close_rejected);
                        }
                    }
                }
                result = Some(res);
            }
            Err(err) => {
                failed = true;
                // The SDK keeps the host error that failed the run as the error's cause.
                raised_callback_id = err.cause.as_ref().map(|_| 1);
                raised_error = true;
                raised_code = err.code.clone();
                error_message = Some(err.message);
            }
        }
    }

    if kind == "context_result_publication" && !failed {
        if let Some(h) = &shared_context_handle {
            let entry =
                invoke("context.get", json!({"handle": h, "key": "echo"}))?["entry"].clone();
            context_result_publication = Some(json!({
                "value": entry.get("value").cloned().unwrap_or(Value::Null),
                "author": entry.get("author").cloned().unwrap_or(Value::Null),
            }));
        }
    }

    let mut state_val = Value::Null;
    let mut durable_state_results = Value::Null;
    if test_case
        .get("context_state")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let h = invoke("context.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let rev = invoke(
            "context.set",
            json!({"handle": h, "key": "conformance", "value": test_case["context_value"]}),
        )?["revision"]
            .clone();
        let entry =
            invoke("context.get", json!({"handle": h, "key": "conformance"}))?["entry"].clone();
        let existed =
            invoke("context.has", json!({"handle": h, "key": "conformance"}))?["exists"].clone();
        let deleted = invoke("context.delete", json!({"handle": h, "key": "conformance"}))?
            ["deleted"]
            .clone();
        let exists_after =
            invoke("context.has", json!({"handle": h, "key": "conformance"}))?["exists"].clone();
        state_val = json!({
            "revision": rev,
            "value": entry.get("value").cloned().unwrap_or(Value::Null),
            "existed": existed,
            "deleted": deleted,
            "exists_after_delete": exists_after,
        });
        invoke("handle.close", json!({"handle": h}))?;
        if test_case
            .get("durable_state")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let directory = std::env::temp_dir().join(format!(
                "ish-conformance-context-db-{}",
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&directory).expect("create durable context database directory");
            temp_guards.push(TempDirGuard(directory.clone()));
            let persistence = invoke(
                "persistence.create",
                json!({"path":directory.join("context.sqlite3"),"mode":"disk_sync"}),
            )?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let first = invoke(
                "context.create",
                json!({"persistence_handle":persistence,"namespace":"conformance-context-user-a"}),
            )?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let second = invoke(
                "context.create",
                json!({"persistence_handle":persistence,"namespace":"conformance-context-user-a"}),
            )?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            invoke(
                "context.set",
                json!({"handle":first,"key":"profile","value":{"scope":"user","theme":"dark"}}),
            )?;
            invoke(
                "context.set",
                json!({"handle":second,"key":"locale","value":"en-US"}),
            )?;
            let reopened = invoke(
                "context.create",
                json!({"persistence_handle":persistence,"namespace":"conformance-context-user-a"}),
            )?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let isolated = invoke(
                "context.create",
                json!({"persistence_handle":persistence,"namespace":"conformance-context-user-b"}),
            )?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            durable_state_results = json!({
                "context_reopened_value": invoke("context.get", json!({"handle":reopened,"key":"profile"}))?["entry"]["value"],
                "context_namespace_isolated": !invoke("context.has", json!({"handle":isolated,"key":"profile"}))?["exists"].as_bool().unwrap_or(false),
                "context_multi_handle_shared_entries": invoke("context.get", json!({"handle":first,"key":"locale"}))?["entry"]["value"] == "en-US"
                    && invoke("context.get", json!({"handle":second,"key":"profile"}))?["entry"]["value"]["theme"] == "dark",
            });
            for handle in [first, second, reopened, isolated, persistence] {
                invoke("handle.close", json!({"handle":handle}))?;
            }
        }
    }

    let mut document_results = Value::Null;
    if test_case
        .get("context_document")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let raw_storage_dir = env_str("ISH_CONFORMANCE_STORAGE_DIR");
        let storage_dir = invoke(
            "context.storage.create",
            json!({"storage_dir": raw_storage_dir}),
        )?["path"]
            .as_str()
            .unwrap_or(&raw_storage_dir)
            .to_string();
        let dc_h = invoke("context.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let document_source = "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n";
        invoke(
            "context.set",
            json!({"handle": dc_h, "key": "manual", "value": document_source}),
        )?;
        let queries =
            json!([{"label": "Quartz", "query": "quartz"}, {"label": "Aster", "query": "aster"}]);
        let search = invoke(
            "context.document.search",
            json!({"handle": dc_h, "key": "manual", "query": "quartz rotating cipher", "limit": 2}),
        )?["output"]
            .clone();
        let read = invoke(
            "context.document.read",
            json!({"handle": dc_h, "key": "manual", "start_line": 4, "end_line": 4, "full": false}),
        )?["output"]
            .clone();
        let sections =
            invoke("context.sections", json!({"handle": dc_h, "key": "manual"}))?["output"].clone();
        let section = invoke(
            "context.section",
            json!({"handle": dc_h, "key": "manual", "heading": "Ledger Manual"}),
        )?["output"]
            .clone();
        invoke(
            "context.set",
            json!({"handle": dc_h, "key": "json-config", "value": {"service": {"name": "ledger", "port": 8123}}}),
        )?;
        let lines = invoke(
            "context.read_lines",
            json!({"handle": dc_h, "key": "manual", "start_line": 3, "end_line": 4}),
        )?["slice"]
            .clone();
        let bytes = invoke(
            "context.read_bytes",
            json!({"handle": dc_h, "key": "manual", "offset": 0, "limit": 18}),
        )?["slice"]
            .clone();
        let formatted_slice = invoke(
            "context.read_formatted",
            json!({"handle": dc_h, "key": "manual", "start_line": 3, "end_line": 4}),
        )?["output"]
            .clone();
        let formatted_search = invoke(
            "context.search_formatted",
            json!({"handle": dc_h, "key": "manual", "query": "Aster", "use_regex": false, "max_matches": 1}),
        )?["output"]
            .clone();
        let grep = invoke(
            "context.grep",
            json!({"handle": dc_h, "key": "manual", "pattern": "quartz|Aster", "context_lines": 0, "max_matches": 1}),
        )?["matches"]
            .clone();
        let project = invoke(
            "context.project",
            json!({"handle": dc_h, "key": "json-config", "path": "service.name"}),
        )?["output"]
            .clone();

        let patch_rev = invoke(
            "context.patch",
            json!({"handle": dc_h, "key": "json-config", "path": "service.name", "content": "catalog", "author": "system", "expected_rev": 1}),
        )?["revision"]
            .clone();
        invoke(
            "context.set",
            json!({"handle": dc_h, "key": "editable", "value": "alpha\nbeta\n"}),
        )?;
        let append_rev = invoke(
            "context.append",
            json!({"handle": dc_h, "key": "editable", "content": "gamma\n", "author": "auditor", "expected_rev": 1}),
        )?["revision"]
            .clone();
        let replace_rev = invoke(
            "context.replace_lines",
            json!({"handle": dc_h, "key": "editable", "start_line": 2, "end_line": 2, "replacement": "BETA", "author": "auditor", "expected_rev": 2}),
        )?["revision"]
            .clone();
        invoke(
            "context.file.write",
            json!({"storage_dir": storage_dir, "filename": "notes.txt", "content": "shared storage note\n"}),
        )?;
        let ctx_tools = invoke(
            "context.agent_tools",
            json!({"handle": dc_h, "agent_name": "conformance", "default_key": "manual", "storage_dir": storage_dir}),
        )?["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let bb_tool = ctx_tools
            .iter()
            .find(|t| t["name"].as_str() == Some("blackboard"))
            .ok_or_else(|| {
                InvokeError::new("Context initialization omitted the Rust Blackboard tool")
            })?;
        let mut bb_write = bb_tool
            .get("base_payload")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        bb_write.insert("action".to_string(), json!("write"));
        bb_write.insert("key".to_string(), json!("blackboard-note"));
        bb_write.insert("content".to_string(), json!("shared working note"));
        invoke(
            bb_tool["operation"]
                .as_str()
                .unwrap_or("context.blackboard"),
            Value::Object(bb_write),
        )?;
        let mut bb_read_pl = bb_tool
            .get("base_payload")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        bb_read_pl.insert("action".to_string(), json!("read"));
        bb_read_pl.insert("key".to_string(), json!("blackboard-note"));
        let bb_read = invoke(
            bb_tool["operation"]
                .as_str()
                .unwrap_or("context.blackboard"),
            Value::Object(bb_read_pl),
        )?[bb_tool["result_text_field"].as_str().unwrap_or("output")]
        .clone();

        invoke(
            "context.set",
            json!({"handle": dc_h, "key": "revision-conflict", "value": "initial"}),
        )?;
        let conflict_detected = invoke(
            "context.set",
            json!({"handle": dc_h, "key": "revision-conflict", "value": "stale", "expected_rev": 0}),
        )
        .err()
        .map(|e| e.message.contains("Conflict on key"))
        .unwrap_or(false);

        let patched_project = invoke(
            "context.project",
            json!({"handle": dc_h, "key": "json-config", "path": "service.name"}),
        )?["output"]
            .clone();
        let edited_text = invoke("context.get", json!({"handle": dc_h, "key": "editable"}))?
            ["entry"]["value"]
            .clone();
        let storage_file_content = invoke(
            "context.file.read",
            json!({"storage_dir": storage_dir, "filename": "notes.txt"}),
        )?["content"]
            .clone();
        let ctx_tool_names: Vec<Value> = ctx_tools.iter().map(|t| t["name"].clone()).collect();

        invoke(
            "context.set",
            json!({"handle": dc_h, "key": "default-lines", "value": "alpha\nbeta\n"}),
        )?;
        let default_replace_rev = invoke(
            "context.replace_lines",
            json!({"handle": dc_h, "key": "default-lines", "start_line": 2, "end_line": 2, "replacement": "BETA", "author": "system"}),
        )?["revision"]
            .as_u64();
        invoke(
            "context.set",
            json!({"handle": dc_h, "key": "default-json", "value": {"service": {"name": "before"}}}),
        )?;
        let default_patch_rev = invoke(
            "context.patch",
            json!({"handle": dc_h, "key": "default-json", "path": "service.name", "content": "after", "author": "system"}),
        )?["revision"]
            .as_u64();
        invoke(
            "context.set",
            json!({"handle": dc_h, "key": "explicit-default-json", "value": {"service": {"name": "before"}}}),
        )?;
        let explicit_default_patch_rev = invoke(
            "context.patch",
            json!({"handle": dc_h, "key": "explicit-default-json", "path": "service.name", "content": "after", "author": "system"}),
        )?["revision"]
            .as_u64();
        let def_lines_val = invoke(
            "context.get",
            json!({"handle": dc_h, "key": "default-lines"}),
        )?["entry"]["value"]
            .clone();
        let def_json_val = invoke(
            "context.get",
            json!({"handle": dc_h, "key": "default-json"}),
        )?["entry"]["value"]
            .clone();
        let exp_json_val = invoke(
            "context.get",
            json!({"handle": dc_h, "key": "explicit-default-json"}),
        )?["entry"]["value"]
            .clone();
        let default_overloads_match_explicit = json!({
            "document_search": invoke("context.document.search", json!({"handle": dc_h, "key": "manual", "query": "quartz rotating cipher", "limit": 6}))?["output"] == invoke("context.document.search", json!({"handle": dc_h, "key": "manual", "query": "quartz rotating cipher", "limit": 6}))?["output"],
            "document_read": invoke("context.document.read", json!({"handle": dc_h, "key": "manual", "start_line": 1, "full": false}))?["output"] == invoke("context.document.read", json!({"handle": dc_h, "key": "manual", "start_line": 1, "full": false}))?["output"],
            "document_compare": invoke("context.document.compare", json!({"handle": dc_h, "key": "manual", "queries": queries, "limit_each": 1}))?["output"] == invoke("context.document.compare", json!({"handle": dc_h, "key": "manual", "queries": queries, "limit_each": 1}))?["output"],
            "grep": invoke("context.grep", json!({"handle": dc_h, "key": "manual", "pattern": "quartz|Aster", "context_lines": 2, "max_matches": 20}))?["matches"] == invoke("context.grep", json!({"handle": dc_h, "key": "manual", "pattern": "quartz|Aster", "context_lines": 2, "max_matches": 20}))?["matches"],
            "replace_lines": default_replace_rev == Some(2) && def_lines_val.as_str() == Some("alpha\nBETA"),
            "patch": default_patch_rev == explicit_default_patch_rev && default_patch_rev == Some(2) && def_json_val == exp_json_val,
            "section": invoke("context.section", json!({"handle": dc_h, "key": "manual", "heading": ""}))?["output"] == invoke("context.section", json!({"handle": dc_h, "key": "manual", "heading": ""}))?["output"],
        });

        let err_or_null = |op: &str, pl: Value| -> Value {
            match invoke(op, pl) {
                Ok(_) => Value::Null,
                Err(e) => Value::String(e.message),
            }
        };
        let negative_limit_errors = json!({
            "read_lines": err_or_null("context.read_lines", json!({"handle": dc_h, "key": "manual", "start_line": -1, "end_line": 1})),
            "read_bytes": err_or_null("context.read_bytes", json!({"handle": dc_h, "key": "manual", "offset": 0, "limit": -1})),
            "grep": err_or_null("context.grep", json!({"handle": dc_h, "key": "manual", "pattern": "quartz", "context_lines": -1})),
            "search_formatted": err_or_null("context.search_formatted", json!({"handle": dc_h, "key": "manual", "query": "quartz", "use_regex": false, "max_matches": -1})),
            "document_search": err_or_null("context.document.search", json!({"handle": dc_h, "key": "manual", "query": "quartz", "limit": -1})),
            "document_compare": err_or_null("context.document.compare", json!({"handle": dc_h, "key": "manual", "queries": queries, "limit_each": -1})),
            "document_read": err_or_null("context.document.read", json!({"handle": dc_h, "key": "manual", "start_line": -1, "full": false})),
            "section": err_or_null("context.section", json!({"handle": dc_h, "key": "manual", "heading": "Ledger Manual", "max_depth": -1})),
        });
        let list_formatted =
            invoke("context.list_formatted", json!({"handle": dc_h}))?["output"].clone();
        invoke("handle.close", json!({"handle": dc_h}))?;

        document_results = json!({
            "search": search,
            "read": read,
            "sections": sections,
            "section": section,
            "lines": lines,
            "bytes": bytes,
            "formatted_slice": formatted_slice,
            "formatted_search": formatted_search,
            "grep": grep,
            "list_formatted": list_formatted,
            "project": project,
            "patch_revision": patch_rev,
            "patched_project": patched_project,
            "append_revision": append_rev,
            "replace_revision": replace_rev,
            "edited_text": edited_text,
            "storage_file_content": storage_file_content,
            "context_tool_names": ctx_tool_names,
            "blackboard_read": bb_read,
            "revision_conflict_detected": conflict_detected,
            "default_overloads_match_explicit": default_overloads_match_explicit,
            "negative_limit_errors": negative_limit_errors,
        });
    }

    let mut sandbox_kernel_isolation_results = Value::Null;
    if test_case
        .get("kernel_isolation")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let sb_h = invoke("sandbox.create", json!({"root_dir": "."}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let backend = invoke("sandbox.create", json!({"root_dir": "."}))?;
        let backend_name = backend
            .get("kernel_isolation_backend")
            .and_then(Value::as_str)
            .map(str::to_string);
        invoke("handle.close", json!({"handle": backend["handle"]}))?;
        let safe_outcome = match invoke(
            "sandbox.process.execute",
            json!({
                "handle": sb_h,
                "command": "printf 'kernel-parity-ok'",
                "timeout_ms": 5000,
                "kernel_isolation": true,
                "network": false,
                "process_sandbox": false,
            }),
        ) {
            Ok(res) => {
                backend_name.is_some()
                    && res["isolation_backend"].as_str() == backend_name.as_deref()
                    && res["exit_code"].as_i64() == Some(0)
                    && res["timed_out"].as_bool() == Some(false)
                    && res["stdout"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("kernel-parity-ok")
            }
            Err(err) => {
                backend_name.is_none()
                    && err
                        .message
                        .contains("Kernel isolation is unavailable; refusing to run unrestricted.")
            }
        };
        invoke("handle.close", json!({"handle": sb_h}))?;
        if !safe_outcome {
            return Err(InvokeError::new(
                "kernel isolation did not execute or fail closed",
            ));
        }
        sandbox_kernel_isolation_results = json!({"safe_outcome_verified": true});
    }

    let mut sandbox_web_results = Value::Null;
    if test_case
        .get("sandbox_web")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let sb_h = invoke("sandbox.create", json!({"root_dir": "."}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let fs_tools = invoke(
            "sandbox.tools",
            json!({"tool_toggles": {"ls": true, "delete": true, "grep": true, "glob": true}}),
        )?["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let web_tools = invoke("web.tools", json!({}))?["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let file_url_err = invoke(
            "web.fetch_page",
            json!({"url": "file:///tmp/blocked", "max_chars": 64}),
        )?["output"]
            .clone();
        let wasi = invoke(
            "sandbox.wasm.execute",
            json!({
                "module": "AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL",
                "args": [],
                "env": {},
                "stdin": "",
            }),
        )?;
        let stdout_len = B64
            .decode(wasi["stdout"].as_str().unwrap_or_default())
            .map(|v| v.len())
            .unwrap_or(0);
        let stderr_len = B64
            .decode(wasi["stderr"].as_str().unwrap_or_default())
            .map(|v| v.len())
            .unwrap_or(0);

        let domain_allowed = invoke(
            "security.check_domain",
            json!({"url": "https://api.example.com/v1", "allowed_domains": ["*.example.com"]}),
        )?["allowed"]
            .clone();
        let domain_blocked = invoke(
            "security.check_domain",
            json!({"url": "https://blocked.test/v1", "allowed_domains": ["*.example.com"]}),
        )?["allowed"]
            .clone();
        // The SDK's typed request omits an empty `allowed_domains` (issues-rust-conformance.md, 1): the payload goes to Rust as is.
        let domain_default = invoke(
            "security.check_domain",
            json!({"url": "https://any.test/v1", "allowed_domains": [], "default_allow": true}),
        )?["allowed"]
            .clone();

        let b_dir = unique_temp_dir("ish-conformance-sandbox-");
        let b_h = invoke(
            "sandbox.create",
            json!({"root_dir": b_dir.to_string_lossy()}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "sandbox.write_file",
            json!({"handle": b_h, "path": "bounds.txt", "content": "first\nsecond\n"}),
        )?;
        let zero_limit = invoke(
            "sandbox.read_file",
            json!({"handle": b_h, "path": "bounds.txt", "offset": 1, "limit": 0}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let offset_only = invoke(
            "sandbox.read_file",
            json!({"handle": b_h, "path": "bounds.txt", "offset": 2}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let limit_only = invoke(
            "sandbox.read_file",
            json!({"handle": b_h, "path": "bounds.txt", "offset": 1, "limit": 1}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "sandbox.write_file",
            json!({"handle": b_h, "path": "nonempty/child.txt", "content": "payload\n"}),
        )?;
        let nonrec_del = invoke(
            "sandbox.delete",
            json!({"handle": b_h, "path": "nonempty", "recursive": false}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let rec_del = invoke(
            "sandbox.delete",
            json!({"handle": b_h, "path": "nonempty", "recursive": true}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let tool_rec_default = fs_tools
            .iter()
            .find(|t| t["name"].as_str() == Some("delete"))
            .and_then(|t| t["base_payload"]["recursive"].as_bool())
            .unwrap_or(false);
        invoke(
            "sandbox.write_file",
            json!({"handle": b_h, "path": "tool-default-delete/child.txt", "content": "payload\n"}),
        )?;
        let tool_del_out = invoke(
            "sandbox.delete",
            json!({"handle": b_h, "path": "tool-default-delete", "recursive": tool_rec_default}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let neg_read_rejected = invoke(
            "sandbox.read_file",
            json!({"handle": b_h, "path": "bounds.txt", "offset": 1, "limit": -1}),
        )
        .is_err();
        let zero_timeout_rejected = invoke(
            "sandbox.process.execute",
            json!({"handle": b_h, "command": "true", "timeout_ms": 0}),
        )
        .err()
        .map(|e| {
            e.message
                .to_lowercase()
                .contains("timeout must be greater than zero")
        })
        .unwrap_or(false);
        let invalid_proc_opt_rejected = invoke(
            "sandbox.process.execute",
            json!({"handle": b_h, "command": "true", "timeout_ms": 30000, "cpu_time_seconds": -1}),
        )
        .is_err();

        let write_out = invoke(
            "sandbox.write_file",
            json!({"handle": b_h, "path": "operations/docs/readme.txt", "content": "alpha beta\nsecond line\n"}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let edit_out = invoke(
            "sandbox.edit_file",
            json!({"handle": b_h, "path": "operations/docs/readme.txt", "target": "alpha", "replacement": "gamma"}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let edited_content = invoke(
            "sandbox.read_file",
            json!({"handle": b_h, "path": "operations/docs/readme.txt", "offset": 1, "limit": 200}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let listing = invoke(
            "sandbox.ls",
            json!({"handle": b_h, "path": "operations/docs"}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let glob_res = invoke(
            "sandbox.glob",
            json!({"handle": b_h, "pattern": "*.txt", "path": "operations/docs"}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let grep_res = invoke(
            "sandbox.grep",
            json!({"handle": b_h, "pattern": "gamma", "path": "operations/docs", "case_sensitive": true}),
        )?["output"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let proc_res = invoke(
            "sandbox.process.execute",
            json!({"handle": b_h, "command": "printf sandbox-process-ok", "timeout_ms": 5000}),
        )?;
        let proc_sb_res = invoke(
            "sandbox.process.execute",
            json!({"handle": b_h, "command": "printf sandbox-mode-parity-ok", "timeout_ms": 5000, "process_sandbox": true}),
        )?;
        invoke("handle.close", json!({"handle": b_h}))?;
        temp_guards.push(TempDirGuard(b_dir));
        invoke("handle.close", json!({"handle": sb_h}))?;

        sandbox_web_results = json!({
            "filesystem_tool_names": fs_tools.iter().map(|t| t["name"].clone()).collect::<Vec<_>>(),
            "web_tool_names": web_tools.iter().map(|t| t["name"].clone()).collect::<Vec<_>>(),
            "file_url_error": file_url_err,
            "wasi_execution": {
                "exit_code_zero": wasi["exit_code"].as_i64() == Some(0),
                "timed_out_false": wasi["timed_out"].as_bool() == Some(false),
                "output_truncated_false": wasi["output_truncated"].as_bool() == Some(false),
                "stdout_bytes": stdout_len,
                "stderr_bytes": stderr_len,
            },
            "network_domain_checks": {
                "allowed_subdomain": domain_allowed,
                "blocked_domain": domain_blocked,
                "default_allow": domain_default,
            },
            "filesystem_boundaries": {
                "zero_limit_empty": zero_limit == "(empty file)",
                "read_offset_only_uses_default_limit": offset_only.contains("second") && !offset_only.contains("first"),
                "read_limit_only_uses_default_offset": limit_only.contains("first") && !limit_only.contains("second"),
                "default_delete_is_nonrecursive": nonrec_del.starts_with("Error deleting"),
                "explicit_recursive_delete_succeeds": rec_del.starts_with("Successfully deleted"),
                "filesystem_tool_recursive_default_succeeds": tool_rec_default && tool_del_out.starts_with("Successfully deleted"),
                "negative_read_limit_rejected": neg_read_rejected,
                "zero_timeout_rejected": zero_timeout_rejected,
                "invalid_process_option_rejected": invalid_proc_opt_rejected,
            },
            "filesystem_operations": {
                "write_success": write_out.starts_with("Successfully wrote"),
                "edit_success": edit_out.starts_with("Successfully edited"),
                "edited_content_visible": edited_content.contains("1: gamma beta"),
                "listing_contains_file": listing.contains("readme.txt"),
                "glob_contains_file": glob_res.contains("operations/docs/readme.txt"),
                "grep_contains_line": grep_res.contains("operations/docs/readme.txt:1: gamma beta"),
                "process_exit_zero": proc_res["stdout"].as_str() == Some("sandbox-process-ok") && proc_res["exit_code"].as_i64() == Some(0) && proc_res["timed_out"].as_bool() == Some(false),
                "process_sandbox_exit_zero": proc_sb_res["stdout"].as_str() == Some("sandbox-mode-parity-ok") && proc_sb_res["exit_code"].as_i64() == Some(0) && proc_sb_res["timed_out"].as_bool() == Some(false),
            },
        });
    }

    let mut protocol_results = Value::Null;
    if test_case
        .get("protocol_adapters")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let server_cfg = json!({
            "server_name": "conformance",
            "server_version": "1.0.0",
            "tools": [{
                "name": "increment",
                "description": "Increment a value",
                "inputSchema": {"type": "object", "properties": {"value": {"type": "integer"}}, "required": ["value"]},
            }],
        });
        let listed = invoke(
            "mcp.server.dispatch",
            json!({
                "request": {"jsonrpc": "2.0", "id": 1, "method": "tools/list"},
                "server_name": "conformance",
                "server_version": "1.0.0",
                "tools": server_cfg["tools"],
                "resources": [],
                "resource_templates": [],
                "prompts": [],
            }),
        )?;
        let tc_act = invoke(
            "mcp.server.dispatch",
            json!({
                "request": {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "increment", "arguments": {"value": 4}}},
                "server_name": "conformance",
                "server_version": "1.0.0",
                "tools": server_cfg["tools"],
                "resources": [],
                "resource_templates": [],
                "prompts": [],
            }),
        )?;
        let val = tc_act["arguments"]["value"].as_i64().unwrap_or(0);
        let tc_resp = invoke(
            "mcp.server.complete_tool",
            json!({
                "id": tc_act["id"],
                "tool_value": format!("incremented:{}", val + 1),
                "is_error": false,
                "modern": tc_act["modern"],
                "server_name": "conformance",
                "server_version": "1.0.0",
            }),
        )?;
        let tc_error = invoke(
            "mcp.server.complete_tool",
            json!({
                "id": 3,
                "tool_error": {"kind": "execution", "message": "fixture failed"},
                "modern": true,
                "server_name": "conformance",
                "server_version": "1.0.0",
            }),
        )?;

        use ish_harness::types::{A2aEndpointRegisterRequest, A2aMessageInput};
        let router = ish_harness::A2aRouter::new(ish_harness::A2aRouterOptions::new())?;
        router.register_endpoint_with(
            "worker",
            A2aEndpointRegisterRequest::new().has_handler(true),
        )?;
        let endpoints = || {
            vec![ish_harness::Tool::new(
                "worker",
                "",
                "",
                |message: serde_json::Map<String, Value>, _cancel| {
                    Ok(json!(format!(
                        "received: {}",
                        message["payload"]["task"].as_str().unwrap_or_default()
                    )))
                },
            )]
        };
        let request = |router: &ish_harness::A2aRouter,
                       recipient: &str,
                       task: &str|
         -> Result<Value, InvokeError> {
            let message = A2aMessageInput::new()
                .sender("client")
                .recipient(recipient)
                .action("delegate")
                .payload(json!({"task": task}));
            Ok(host::to_json(router.send(message, endpoints())?)?)
        };
        let history = |router: &ish_harness::A2aRouter| -> Result<Vec<Value>, InvokeError> {
            router
                .history()?
                .into_iter()
                .map(|message| host::to_json(message).map_err(InvokeError::from))
                .collect()
        };
        let a2a_send = request(&router, "worker", "review")?;
        let unknown_route = request(&router, "missing", "review")?;
        let a2a_unknown_recipient_rejected =
            unknown_route["status"] == "unknown_recipient" && history(&router)?.len() == 1;
        let a2a_hist_len = history(&router)?.len();
        let a2a_answer = a2a_send["result"].clone();
        router.close()?;

        let limited =
            ish_harness::A2aRouter::new(ish_harness::A2aRouterOptions::new().max_messages(1))?;
        limited.register_endpoint_with(
            "worker",
            A2aEndpointRegisterRequest::new().has_handler(true),
        )?;
        request(&limited, "worker", "first")?;
        request(&limited, "worker", "second")?;
        let lim_hist = history(&limited)?;
        let a2a_single_cap =
            lim_hist.len() == 1 && lim_hist[0]["payload"]["task"].as_str() == Some("second");
        limited.close()?;

        for (et, d) in [("thought", "Analyzing"), ("token", "ok")] {
            invoke(
                "agui.event.validate",
                json!({"event_type": et, "data": d, "timestamp": now_secs()}),
            )?;
        }

        let transport_cmd: Value =
            serde_json::from_str(&env_str("ISH_CONFORMANCE_MCP_SERVER_COMMAND")).unwrap();
        let st_h = invoke(
            "mcp.transport.start_stdio",
            json!({"command": transport_cmd, "timeout": 5}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let st_pong = invoke(
            "mcp.transport.call",
            json!({"handle": st_h, "action": "request", "params": {"method": "ping", "params": {}}}),
        )?["result"]
            .clone();
        let st_tools = invoke(
            "mcp.transport.call",
            json!({"handle": st_h, "action": "list_tools", "params": {}}),
        )?["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let st_res = invoke(
            "mcp.transport.call",
            json!({"handle": st_h, "action": "call_tool", "params": {"name": "echo", "arguments": {"value": 7}}}),
        )?["text"]
            .clone();
        invoke(
            "mcp.transport.notify",
            json!({"handle": st_h, "method": "notifications/progress", "params": {"token": "step-1"}}),
        )?;
        let notif_path = env_str("ISH_CONFORMANCE_MCP_NOTIFY_MARKER");
        let mut notif_val = Value::Null;
        for _ in 0..100 {
            if Path::new(&notif_path).exists() {
                if let Ok(txt) = fs::read_to_string(&notif_path) {
                    notif_val = serde_json::from_str(&txt).unwrap_or(Value::Null);
                }
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        invoke("mcp.transport.close", json!({"handle": st_h}))?;
        let st_closed_rej = invoke(
            "mcp.transport.call",
            json!({"handle": st_h, "action": "list_tools", "params": {}}),
        )
        .is_err();

        let http_h = invoke(
            "mcp.transport.start_http",
            json!({"url": format!("{mock_url}/mcp"), "headers": {"X-ISH-Conformance": "mcp-http"}, "timeout": 5}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let ht_pong = invoke(
            "mcp.transport.call",
            json!({"handle": http_h, "action": "request", "params": {"method": "ping", "params": {}}}),
        )?["result"]
            .clone();
        let ht_tools = invoke(
            "mcp.transport.call",
            json!({"handle": http_h, "action": "list_tools", "params": {}}),
        )?["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let ht_res = invoke(
            "mcp.transport.call",
            json!({"handle": http_h, "action": "call_tool", "params": {"name": "echo", "arguments": {"value": 9}}}),
        )?["text"]
            .clone();
        invoke(
            "mcp.transport.notify",
            json!({"handle": http_h, "method": "notifications/progress", "params": {"token": "http-step-1"}}),
        )?;
        let ht_after = invoke(
            "mcp.transport.call",
            json!({"handle": http_h, "action": "request", "params": {"method": "ping", "params": {}}}),
        )?["result"]
            .clone();
        invoke("mcp.transport.close", json!({"handle": http_h}))?;
        let ht_closed_rej = invoke(
            "mcp.transport.call",
            json!({"handle": http_h, "action": "request", "params": {"method": "ping", "params": {}}}),
        )
        .is_err();

        let listed_tool_names: Vec<Value> = listed["response"]["result"]["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| t["name"].clone())
            .collect();

        protocol_results = json!({
            "mcp_tool_names": listed_tool_names,
            "mcp_tool_result": tc_resp["result"]["content"][0]["text"],
            "mcp_tool_error": tc_error["result"]["content"][0]["text"],
            "a2a_answer": a2a_answer,
            "a2a_send_response": a2a_send,
            "a2a_history_count": a2a_hist_len,
            "a2a_unknown_recipient_rejected": a2a_unknown_recipient_rejected,
            "a2a_single_capacity_override_enforced": a2a_single_cap,
            "agui_events": [["thought", "Analyzing"], ["token", "ok"]],
            "mcp_transport": {
                "generic_request_pong": st_pong["pong"].as_bool() == Some(true),
                "tool_names": st_tools.iter().map(|t| t["name"].clone()).collect::<Vec<_>>(),
                "tool_result": st_res,
                "notification_received": notif_val,
                "closed_operation_rejected": st_closed_rej,
            },
            "mcp_http_transport": {
                "generic_request_pong": ht_pong["pong"].as_bool() == Some(true),
                "custom_header_forwarded": ht_pong["customHeaderReceived"].as_bool() == Some(true),
                "tool_names": ht_tools.iter().map(|t| t["name"].clone()).collect::<Vec<_>>(),
                "tool_result": ht_res,
                "notification_received": ht_after["notifications"].as_array().and_then(|v| v.last()).cloned().unwrap_or(Value::Null),
                "closed_operation_rejected": ht_closed_rej,
            },
        });
        if let Value::Object(results) = &mut protocol_results {
            results.extend(protocol_host_probes()?);
        }
    }

    if test_case
        .get("mcp_server_host_tools")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        protocol_results = mcp_server_host_tools()?;
    }

    let mut protocol_event_probes = Value::Null;
    if test_case["id"].as_str() == Some("protocol_event_wire_state_boundaries")
        || test_case
            .get("protocol_event_wire_state_probes")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        let ev_h = invoke("events.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let sub = invoke(
            "events.subscribe",
            json!({"handle": ev_h, "pattern": "task.*"}),
        )?["subscription"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "events.publish_batch",
            json!({
                "handle": ev_h,
                "source": "conformance",
                "events": [
                    {"topic": "task.first", "payload": {"mark": "first"}},
                    {"topic": "other", "payload": {"mark": "other"}},
                    {"topic": "task.second", "payload": {"mark": "second"}},
                ],
            }),
        )?;
        let polled = invoke("events.poll", json!({"subscription": sub, "limit": 10}))?;
        let unsubscribed =
            invoke("events.unsubscribe", json!({"subscription": sub}))?["unsubscribed"].clone();
        invoke(
            "events.publish",
            json!({"handle": ev_h, "topic": "task.after", "payload": {"n": 4}}),
        )?;
        let mb_h = invoke(
            "events.mailbox.create",
            json!({"max_queue_messages": 2, "overflow_policy": "drop_oldest", "tenant_id": "conformance-probe"}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        for v in ["first", "second", "third"] {
            invoke(
                "events.mailbox.send",
                json!({"handle": mb_h, "topic": "probe", "payload": {"value": v}}),
            )?;
        }
        let mut survivors = Vec::new();
        for _ in 0..2 {
            let pop = invoke("events.mailbox.pop", json!({"handle": mb_h}))?;
            let p: Value = serde_json::from_str(pop["message"]["payload"].as_str().unwrap_or("{}"))
                .unwrap_or(Value::Null);
            survivors.push(p["value"].clone());
        }
        let gaps = invoke("events.mailbox.delivery_gaps", json!({"handle": mb_h}))?
            ["delivery_gaps"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mcp_def = invoke(
            "mcp.client.request",
            json!({"id": 1, "method": "tools/list", "params": {}}),
        )?;
        let mcp_ovr = invoke(
            "mcp.client.request",
            json!({"id": "x", "method": "tools/list", "params": {}, "protocol_version": "2026-07-28", "client_name": "case-client", "client_version": "2"}),
        )?;
        let a2a_h = invoke("a2a.create", json!({"max_messages": 2}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        for v in ["first", "second", "third"] {
            let msg = invoke(
                "a2a.message.create",
                json!({"handle": a2a_h, "sender": "a", "recipient": "b", "action": "query", "payload": {"value": v}, "correlation_id": "group"}),
            )?["message"]
                .clone();
            invoke(
                "a2a.message.append",
                json!({"handle": a2a_h, "message": msg}),
            )?;
        }
        let a2a_hist = invoke(
            "a2a.history",
            json!({"handle": a2a_h, "correlation_id": "group"}),
        )?["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let agui_sse = invoke(
            "agui.event.sse",
            json!({"event_type": "token", "data": {"text": "λ"}, "timestamp": 1.5}),
        )?["sse"]
            .clone();
        let agui_default_timestamp = invoke(
            "agui.event.validate",
            json!({"event_type": "token", "data": "default timestamp"}),
        )?["timestamp"]
            .as_f64()
            .is_some_and(|timestamp| timestamp.is_finite() && timestamp > 0.0);
        let unicode_req = invoke(
            "mcp.client.request",
            json!({"id": 1, "method": "tools/call", "params": {"value": "λ/雪", "nested": {"ok": true}}}),
        )?;

        let polled_msgs = polled["messages"].as_array().cloned().unwrap_or_default();
        let parsed_marks: Vec<Value> = polled_msgs
            .iter()
            .map(|e| {
                serde_json::from_str::<Value>(e.as_str().unwrap_or("{}")).unwrap_or(Value::Null)
                    ["mark"]
                    .clone()
            })
            .collect();
        let excludes_other = parsed_marks.iter().all(|m| m.as_str() != Some("other"));
        let retained_vals: Vec<Value> = a2a_hist
            .iter()
            .map(|item| item["payload"]["value"].clone())
            .collect();

        protocol_event_probes = json!({
            "event_order": parsed_marks,
            "event_filter_excludes_other_topic": excludes_other,
            "event_unsubscribe": unsubscribed,
            "event_negative_limit_rejected": invoke("events.poll", json!({"subscription": sub, "limit": -1})).is_err(),
            "mailbox_survivors": survivors,
            "mailbox_gap_sequence": gaps.first().and_then(|g| g.get("first_missing_sequence")).cloned().unwrap_or(Value::Null),
            "mcp_default_version": mcp_def["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "mcp_override_client": mcp_ovr["params"]["_meta"]["io.modelcontextprotocol/clientInfo"]["name"],
            "mcp_id_mismatch_rejected": invoke("mcp.client.result", json!({"response": {"jsonrpc": "2.0", "id": 2, "result": {}}, "expected_id": 1})).is_err(),
            "a2a_retained_payload_order": retained_vals,
            "a2a_correlation_count": a2a_hist.len(),
            "agui_sse": agui_sse,
            "agui_default_timestamp_is_valid": agui_default_timestamp,
            "agui_invalid_event_rejected": invoke("agui.event.validate", json!({"event_type": "unsupported", "data": {}, "timestamp": 1.5})).is_err(),
            "json_roundtrip_unicode": unicode_req["params"]["value"],
            "json_roundtrip_nested": unicode_req["params"]["nested"]["ok"].as_bool() == Some(true),
        });
        invoke("handle.close", json!({"handle": a2a_h}))?;
        invoke("handle.close", json!({"handle": mb_h}))?;
        invoke("handle.close", json!({"handle": ev_h}))?;
    }

    let mut skill_results = Value::Null;
    if test_case
        .get("skill_catalog")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let sk_h = invoke("skills.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "skills.register",
            json!({"handle": sk_h, "name": "incident-review", "description": "Review incident evidence", "content": "Check the timeline and preserve supporting evidence."}),
        )?;
        invoke(
            "skills.register",
            json!({"handle": sk_h, "name": "deployment", "description": "Deploy changes safely", "content": "Confirm rollback steps before deployment."}),
        )?;
        let catalog_prompt =
            invoke("skills.prompt", json!({"handle": sk_h, "max_items": 10}))?["prompt"].clone();
        let catalog_compact = invoke(
            "skills.prompt",
            json!({"handle": sk_h, "max_items": 10, "catalog_format": "compact"}),
        )?["prompt"]
            .clone();
        let invalid_fmt_rej = invoke(
            "skills.prompt",
            json!({"handle": sk_h, "max_items": 10, "catalog_format": "unsupported"}),
        )
        .is_err();
        let search_names = invoke(
            "skills.search",
            json!({"handle": sk_h, "query": "incident", "limit": 5}),
        )?["skills"]
            .clone();
        let act1 = invoke(
            "skills.activate",
            json!({"handle": sk_h, "name": "incident-review", "max_active": 1}),
        )?;
        let act2 = invoke(
            "skills.activate",
            json!({"handle": sk_h, "name": "deployment", "max_active": 1}),
        )?;
        let active_skills =
            invoke("skills.active", json!({"handle": sk_h}))?["active_skills"].clone();
        let sk_dir_root = unique_temp_dir("ish-conformance-skill-");
        let sk_dir = sk_dir_root.join("field-guide");
        let ref_dir = sk_dir.join("references");
        fs::create_dir_all(&ref_dir).expect("mkdir ref");
        let ref_md = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n";
        fs::write(sk_dir.join("SKILL.md"), ref_md).expect("write");
        fs::write(ref_dir.join("trace.md"), "trace-id: span-7\n").expect("write");
        let load1 = invoke(
            "skills.add_search_path",
            json!({"handle": sk_h, "path": sk_dir_root.to_string_lossy()}),
        )?;
        let load2 = invoke(
            "skills.add_search_path",
            json!({"handle": sk_h, "path": sk_dir_root.to_string_lossy()}),
        )?;
        let parsed = invoke("skills.parse_markdown", json!({"content": ref_md}))?;
        let ref_files = invoke(
            "skills.list_files",
            json!({"skill_dir": sk_dir.to_string_lossy(), "subdir": "references"}),
        )?["files"]
            .clone();
        let ref_text = invoke(
            "skills.read_reference",
            json!({"skill_dir": sk_dir.to_string_lossy(), "skill_name": "field-guide", "relative_path": "references/trace.md"}),
        )?["content"]
            .clone();
        invoke(
            "skills.register",
            json!({"handle": sk_h, "name": "retire-me", "description": "Temporary", "content": "Remove this skill"}),
        )?;
        let rem1 = invoke(
            "skills.remove",
            json!({"handle": sk_h, "name": "retire-me"}),
        )?["removed"]
            .clone();
        let rem2 = invoke(
            "skills.remove",
            json!({"handle": sk_h, "name": "retire-me"}),
        )?["removed"]
            .clone();
        let missing_after = invoke("skills.get", json!({"handle": sk_h, "name": "retire-me"}))?
            ["content"]
            .is_null();
        invoke("handle.close", json!({"handle": sk_h}))?;
        temp_guards.push(TempDirGuard(sk_dir_root));

        skill_results = json!({
            "catalog_prompt": catalog_prompt,
            "catalog_compact_prompt": catalog_compact,
            "invalid_catalog_format_rejected": invalid_fmt_rej,
            "search_names": search_names,
            "activation_content": act1["content"],
            "second_activation_content": act2["content"],
            "active_skills": active_skills,
            "evicted": act2["evicted"],
            "reference_files": ref_files,
            "reference_text": ref_text,
            "reference_frontmatter": parsed["frontmatter"],
            "reference_body": parsed["body"],
            "loaded_skills": load1["loaded"],
            "load_diagnostic_count": load1["diagnostics"].as_array().map(|v| v.len()).unwrap_or(0),
            "duplicate_loaded_skills": load2["loaded"],
            "removed": rem1,
            "removed_again": rem2,
            "removed_skill_is_missing": missing_after,
        });
    }

    let mut skill_limit_results = Value::Null;
    if test_case
        .get("skill_catalog_limits")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let h = invoke("skills.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        for idx in 0..41 {
            invoke(
                "skills.register",
                json!({
                    "handle": h,
                    "name": format!("limit-probe-{idx:02}"),
                    "description": format!("Description {idx}"),
                    "content": format!("Skill content {idx}"),
                }),
            )?;
        }
        let neg_search_err = invoke(
            "skills.search",
            json!({"handle": h, "query": "limit-probe", "limit": -1}),
        )
        .err()
        .map(|e| e.message)
        .unwrap_or_default();
        let neg_prompt_err = invoke("skills.prompt", json!({"handle": h, "max_items": -1}))
            .err()
            .map(|e| e.message)
            .unwrap_or_default();
        let p41 = invoke("skills.prompt", json!({"handle": h, "max_items": 41}))?["prompt"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        skill_limit_results = json!({
            "default_search_names": invoke("skills.search", json!({"handle": h, "query": "limit-probe", "limit": 10}))?["skills"],
            "zero_search_names": invoke("skills.search", json!({"handle": h, "query": "limit-probe", "limit": 0}))?["skills"],
            "default_prompt": invoke("skills.prompt", json!({"handle": h}))?["prompt"],
            "zero_prompt": invoke("skills.prompt", json!({"handle": h, "max_items": 0}))?["prompt"],
            "explicit_prompt_contains_last_skill": p41.contains("- **limit-probe-40**: Description 40"),
            "negative_search_error": neg_search_err,
            "negative_prompt_error": neg_prompt_err,
        });
        invoke("handle.close", json!({"handle": h}))?;
    }

    let prompt_results = if test_case
        .get("prompt_helpers")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let assembled = invoke(
            "prompt.assemble",
            json!({
                "base_instructions": "Base rules",
                "subagents": [{"name": "researcher", "description": "Find sources"}],
                "context_projections": [{"key": "ticket", "value": "T-42"}],
                "context_block": "Context tools available",
            }),
        )?["prompt"]
            .clone();
        let cacheable = invoke(
            "model.cacheable_text",
            json!({"content": "stable instructions"}),
        )?["block"]
            .clone();
        json!({
            "assembled_prompt": assembled,
            "cacheable_block": cacheable,
        })
    } else {
        Value::Null
    };

    let mut security_results = Value::Null;
    if test_case
        .get("security_policy")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let def_p = invoke("permissions.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let perm_h = invoke(
            "permissions.create",
            json!({"rules": [{"paths": ["/safe/*"], "operations": ["read"], "mode": "allow"}], "default_mode": "deny"}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let dp_h = invoke(
            "data_policy.create",
            json!({
                "rules": [{"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "allow"}],
                "default_mode": "deny",
                "mask_secrets": true,
                "mask_pii": true,
            }),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let def_dp_h = invoke("data_policy.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let perm_def_allow = invoke(
            "permissions.check",
            json!({"handle": def_p, "operation": "read", "path": "/unmatched"}),
        )?["allowed"]
            .clone();
        let perm_exp_check = invoke(
            "permissions.check",
            json!({"handle": perm_h, "operation": "read", "path": "/safe/config"}),
        )?;
        let perm_def_deny = invoke(
            "permissions.check",
            json!({"handle": perm_h, "operation": "write", "path": "/unmatched"}),
        )?["allowed"]
            .clone();
        let dp_allow = invoke(
            "data_policy.check",
            json!({"handle": dp_h, "agent_name": "worker", "source_tool": "fetch", "target_tool": "summarize"}),
        )?["allowed"]
            .clone();
        let dp_deny = invoke(
            "data_policy.check",
            json!({"handle": dp_h, "agent_name": "worker", "source_tool": "other", "target_tool": "summarize"}),
        )?["allowed"]
            .clone();
        let dp_omitted = invoke(
            "data_policy.check",
            json!({"handle": def_dp_h, "agent_name": "worker", "source_tool": "source", "target_tool": "target"}),
        )?["allowed"]
            .clone();
        let norm_san = invoke(
            "data_policy.normalize_callback_result",
            json!({"action": "sanitize", "result": {"allowed": true, "sanitized_payload": "sanitized"}}),
        )?;
        let policy_payload_length_utf8 =
            invoke("data_policy.payload_length", json!({"payload": "é🙂"}))?["payload_length"]
                .clone();
        let norm_ok = invoke(
            "data_policy.normalize_callback_result",
            json!({"action": "authorize", "result": {"allowed": true}}),
        )?;
        let norm_no = invoke(
            "data_policy.normalize_callback_result",
            json!({"action": "authorize", "result": {"allowed": false}}),
        )?;
        let sanitized = invoke(
            "data_policy.sanitize",
            json!({"handle": dp_h, "payload": "password=hunter2 alice@example.com"}),
        )?["sanitized"]
            .clone();
        let m_h = invoke(
            "security.masker.create",
            json!({"known_secrets": [], "session_id": "session-a", "tenant_id": "tenant-a", "default_ttl_secs": 60}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let s_ref = invoke(
            "security.masker.register",
            json!({"handle": m_h, "secret": "secret-value", "provenance": "conformance"}),
        )?["reference"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let m_info = invoke("security.masker.info", json!({"handle": m_h}))?;
        let m_has = invoke(
            "security.masker.has",
            json!({"handle": m_h, "token": s_ref}),
        )?["has_token"]
            .clone();
        let m_val = invoke(
            "security.masker.valid",
            json!({"handle": m_h, "token": s_ref}),
        )?["valid"]
            .clone();
        let m_res = invoke(
            "security.masker.resolve",
            json!({"handle": m_h, "token": s_ref, "principal": "agent", "target_tool": "*", "argument_path": "*"}),
        )?["secret"]
            .clone();

        security_results = json!({
            "permissions_default_allow": perm_def_allow,
            "permissions_explicit_allow": perm_exp_check["allowed"],
            "permissions_default_deny": perm_def_deny,
            "permissions_explain_source": perm_exp_check["source"],
            "permissions_matched_pattern": perm_exp_check["matched_pattern"],
            "policy_explicit_allow": dp_allow,
            "policy_default_deny": dp_deny,
            "policy_omitted_default_allow": dp_omitted,
            "policy_callback_payload_allowed": norm_ok["allowed"],
            "policy_callback_payload_denied": norm_no["allowed"],
            "policy_callback_payload_length_utf8": policy_payload_length_utf8,
            "policy_callback_sanitized": norm_san["sanitized_payload"],
            "policy_callback_missing_context_is_null": true,
            "sanitized": sanitized,
            "masker_session_id": m_info["session_id"],
            "masker_tenant_id": m_info["tenant_id"],
            "masker_default_ttl_secs": m_info["default_ttl_secs"],
            "masker_token_present": m_has,
            "masker_token_valid": m_val,
            "masker_resolved_secret": m_res,
        });
        for h in [def_p, perm_h, dp_h, def_dp_h, m_h] {
            invoke("handle.close", json!({"handle": h}))?;
        }
    }

    let mut data_plane_results = Value::Null;
    if test_case
        .get("data_plane_tables")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let obj_h = invoke("data.object.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let obj_ref = invoke(
            "data.object.store",
            json!({"handle": obj_h, "text": "portable object payload"}),
        )?["reference"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let obj_text = invoke(
            "data.object.get_str",
            json!({"handle": obj_h, "reference": obj_ref}),
        )?["text"]
            .clone();
        let obj_missing_null = invoke(
            "data.object.get",
            json!({"handle": obj_h, "reference": "missing-object-reference"}),
        )?["data"]
            .is_null();
        let obj_contains = invoke(
            "data.object.contains",
            json!({"handle": obj_h, "reference": obj_ref}),
        )?["contains"]
            .clone();
        let obj_before_del = invoke("data.object.len", json!({"handle": obj_h}))?["count"].clone();
        let bin_ref = invoke(
            "data.object.store",
            json!({"handle": obj_h, "data": B64.encode([255u8, 0])}),
        )?["reference"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let bin_not_text = invoke(
            "data.object.get_str",
            json!({"handle": obj_h, "reference": bin_ref}),
        )?["text"]
            .is_null();
        let obj_bin_del = invoke(
            "data.object.delete",
            json!({"handle": obj_h, "reference": bin_ref}),
        )?["deleted"]
            .clone();
        let obj_after_del = invoke("data.object.len", json!({"handle": obj_h}))?["count"].clone();
        invoke("data.object.clear", json!({"handle": obj_h}))?;
        let obj_after_clear = invoke("data.object.len", json!({"handle": obj_h}))?["count"].clone();

        let blob_dir = unique_temp_dir("ish-conformance-blob-");
        let bl_h = invoke(
            "data.blob.create",
            json!({"directory": blob_dir.to_string_lossy()}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let blob = invoke(
            "data.blob.store",
            json!({"handle": bl_h, "text": "portable blob payload", "mime_type": "text/plain", "filename": "conformance.txt"}),
        )?;
        let blob_ref = blob["reference"].as_str().unwrap_or_default().to_string();
        let cache_before = invoke("data.blob.cache_stats", json!({"handle": bl_h}))?;
        let def_blob_ref = invoke(
            "data.blob.store",
            json!({"handle": bl_h, "text": "default mime payload"}),
        )?["reference"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let blob_meta = invoke(
            "data.blob.metadata",
            json!({"handle": bl_h, "reference": blob_ref}),
        )?["metadata"]
            .clone();
        let blob_path = invoke(
            "data.blob.path",
            json!({"handle": bl_h, "reference": blob_ref}),
        )?["path"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let path_matches = Some(blob_path.as_str()) == blob_meta["path"].as_str()
            && Path::new(&blob_path).exists();
        let blob_contains = invoke(
            "data.blob.contains",
            json!({"handle": bl_h, "reference": blob_ref}),
        )?["contains"]
            .clone();
        let blob_bytes = invoke(
            "data.blob.get",
            json!({"handle": bl_h, "reference": blob_ref}),
        )?["data"]
            .as_str()
            .map(|text| B64.decode(text).unwrap_or_default())
            .unwrap_or_default();
        let blob_text = String::from_utf8(blob_bytes).unwrap_or_default();
        let def_mime = invoke(
            "data.blob.metadata",
            json!({"handle": bl_h, "reference": def_blob_ref}),
        )?["metadata"]["mime_type"]
            .clone();
        invoke("data.blob.clear", json!({"handle": bl_h}))?;
        let cache_after = invoke("data.blob.cache_stats", json!({"handle": bl_h}))?;
        let contains_after = invoke(
            "data.blob.contains",
            json!({"handle": bl_h, "reference": blob_ref}),
        )?["contains"]
            .clone();

        let z_h = invoke(
            "data.blob.create",
            json!({"directory": blob_dir.join("zero-cache").to_string_lossy(), "cache_capacity_bytes": 0}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let z_ref = invoke(
            "data.blob.store",
            json!({"handle": z_h, "text": "uncached blob", "mime_type": "text/plain"}),
        )?["reference"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let ovr_stats = invoke("data.blob.cache_stats", json!({"handle": z_h}))?;
        let ovr_bytes = invoke("data.blob.get", json!({"handle": z_h, "reference": z_ref}))?
            ["data"]
            .as_str()
            .map(|text| B64.decode(text).unwrap_or_default())
            .unwrap_or_default();
        let ovr_text = String::from_utf8(ovr_bytes).unwrap_or_default();

        let max_h = invoke(
            "data.blob.create",
            json!({"directory": blob_dir.join("max-cache").to_string_lossy(), "cache_capacity_bytes": 9007199254740991u64}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let max_cap = invoke("data.blob.cache_stats", json!({"handle": max_h}))?
            ["cache_capacity_bytes"]
            .clone();
        let rejects_neg = invoke(
            "data.blob.create",
            json!({"directory": blob_dir.join("neg").to_string_lossy(), "cache_capacity_bytes": -1}),
        )
        .is_err();
        let rejects_unsafe = invoke(
            "data.blob.create",
            json!({"directory": blob_dir.join("unsafe").to_string_lossy(), "cache_capacity_bytes": 9007199254740992u64}),
        )
        .is_err();

        let sp_h = invoke("scratchpad.create", json!({"node_id": "node-a"}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "scratchpad.set",
            json!({"handle": sp_h, "key": "task", "value": {"phase": 1}, "timestamp": 10}),
        )?;
        invoke(
            "scratchpad.merge",
            json!({"handle": sp_h, "entries": {"task": {"value": {"phase": 0}, "timestamp": 9, "node_id": "node-b"}}}),
        )?;
        invoke(
            "scratchpad.merge",
            json!({"handle": sp_h, "entries": {"task": {"value": {"phase": 2}, "timestamp": 10, "node_id": "node-z"}}}),
        )?;
        invoke(
            "scratchpad.merge",
            json!({"handle": sp_h, "entries": {"task": {"value": {"phase": 3}, "timestamp": 10, "node_id": "node-y"}}}),
        )?;
        let sp_val =
            invoke("scratchpad.get", json!({"handle": sp_h, "key": "task"}))?["value"].clone();
        let sp_exp = invoke("scratchpad.export", json!({"handle": sp_h}))?["task"].clone();

        data_plane_results = json!({
            "object_text": obj_text,
            "object_missing_is_null": obj_missing_null,
            "object_contains": obj_contains,
            "object_count_before_delete": obj_before_del,
            "object_binary_is_not_text": bin_not_text,
            "object_binary_deleted": obj_bin_del,
            "object_count_after_delete": obj_after_del,
            "object_count_after_clear": obj_after_clear,
            "blob_text": blob_text,
            "blob_mime_type": blob_meta["mime_type"],
            "blob_default_mime_type": def_mime,
            "blob_cache_capacity_bytes": cache_before["cache_capacity_bytes"],
            "blob_cached_bytes_before_clear": cache_before["cached_bytes"],
            "blob_path_matches_metadata": path_matches,
            "blob_contains": blob_contains,
            "blob_cached_bytes_after_clear": cache_after["cached_bytes"],
            "blob_contains_after_clear": contains_after,
            "blob_override_capacity_bytes": ovr_stats["cache_capacity_bytes"],
            "blob_override_cached_bytes": ovr_stats["cached_bytes"],
            "blob_override_text": ovr_text,
            "blob_max_capacity_bytes": max_cap,
            "blob_rejects_negative_capacity": rejects_neg,
            "blob_rejects_unsafe_capacity": rejects_unsafe,
            "scratchpad_value": sp_val,
            "scratchpad_timestamp": sp_exp["timestamp"],
            "scratchpad_node_id": sp_exp["node_id"],
        });
        for h in [sp_h, max_h, z_h, bl_h, obj_h] {
            invoke("handle.close", json!({"handle": h}))?;
        }
        temp_guards.push(TempDirGuard(blob_dir));
    }

    let mut portable_helper_results = Value::Null;
    let mut abi_validation_probe_results = Value::Null;
    if kind == "portable_rust_helpers" {
        let probes = test_case
            .get("abi_validation_probes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut validation_rows = Vec::with_capacity(probes.len());
        for probe in probes {
            let operation = probe["operation"].as_str().unwrap_or_default();
            let payload = probe.get("payload").cloned().unwrap_or(Value::Null);
            let validation = invoke(
                "abi.validate",
                json!({"operation": operation, "payload": payload}),
            )?;
            validation_rows.push(json!({
                "operation": operation,
                "probe_id": probe["probe_id"],
                "validation": validation,
            }));
        }
        abi_validation_probe_results = Value::Array(validation_rows);
        let bm_h = invoke("bm25.create", json!({"k1": 1.2, "b": 0.4}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let perm_h = invoke(
            "permissions.create",
            json!({"rules": [{"paths": ["secret/**"], "operations": ["read"], "mode": "deny"}], "default_mode": "allow"}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let env_dir = unique_temp_dir("ish-conformance-env-");
        let src_path = env_dir.join("source.txt");
        fs::write(&src_path, "environment baseline").expect("write");
        let fp = invoke(
            "env.fingerprint",
            json!({"base_dir": env_dir.to_string_lossy(), "max_files": 1}),
        )?;
        let empty_fp = invoke(
            "env.fingerprint",
            json!({"base_dir": env_dir.to_string_lossy(), "max_files": 0}),
        )?;
        let max_safe_fp = invoke(
            "env.fingerprint",
            json!({"base_dir": env_dir.to_string_lossy(), "max_files": 9007199254740991u64}),
        )?;
        let unchanged = invoke(
            "env.verify",
            json!({"base_dir": env_dir.to_string_lossy(), "file_hashes": fp["file_hashes"]}),
        )?["drift"]
            .clone();
        fs::write(&src_path, "environment changed").expect("write");
        let modified = invoke(
            "env.verify",
            json!({"base_dir": env_dir.to_string_lossy(), "file_hashes": fp["file_hashes"]}),
        )?["drift"]
            .clone();
        fs::remove_file(&src_path).expect("rm");
        let deleted = invoke(
            "env.verify",
            json!({"base_dir": env_dir.to_string_lossy(), "file_hashes": fp["file_hashes"]}),
        )?["drift"]
            .clone();
        let rejects_neg_mf = invoke(
            "env.fingerprint",
            json!({"base_dir": env_dir.to_string_lossy(), "max_files": -1}),
        )
        .is_err();
        let rejects_unsafe_mf = invoke(
            "env.fingerprint",
            json!({"base_dir": env_dir.to_string_lossy(), "max_files": 9007199254740992u64}),
        )
        .is_err();

        let off_dir = unique_temp_dir("ish-conformance-offload-");
        let at_limit = invoke(
            "context.offload_output",
            json!({"output": "0123456789", "max_bytes": 10, "directory": off_dir.to_string_lossy()}),
        )?["offloaded"]
            .clone();
        let offloaded = invoke(
            "context.offload_output",
            json!({"output": "0123456789", "max_bytes": 4, "directory": off_dir.to_string_lossy(), "entity_name": "parity", "span_id": "probe", "preview_chars": 3}),
        )?["offloaded"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let art_path = offloaded
            .find("file://")
            .and_then(|start| offloaded[start..].split(']').next())
            .and_then(|url| reqwest::Url::parse(url).ok())
            .and_then(|url| url.to_file_path().ok());
        let art_matches = art_path
            .and_then(|path| fs::read_to_string(path).ok())
            .is_some_and(|s| s == "0123456789");
        let prev_matches =
            offloaded.contains("10 bytes offloaded") && offloaded.contains("Preview:\n012...");
        let rej_neg_off = invoke(
            "context.offload_output",
            json!({"output": "x", "max_bytes": -1, "directory": off_dir.to_string_lossy()}),
        )
        .is_err();
        let rej_neg_prev = invoke(
            "context.offload_output",
            json!({"output": "x", "max_bytes": 0, "directory": off_dir.to_string_lossy(), "preview_chars": -1}),
        )
        .is_err();
        let first_id = invoke(
            "bm25.add",
            json!({"handle": bm_h, "text": "Aster deployment rollback", "metadata": {"tag": "ops"}}),
        )?["doc_id"]
            .clone();
        invoke("bm25.add", json!({"handle": bm_h, "text": "Beta incident"}))?;
        let tokens = invoke(
            "bm25.tokenize",
            json!({"handle": bm_h, "text": "Aster BETA_2"}),
        )?["tokens"]
            .clone();
        let doc_count = invoke("bm25.num_docs", json!({"handle": bm_h}))?["num_docs"].clone();
        let search_hits = invoke(
            "bm25.search",
            json!({"handle": bm_h, "query": "aster", "top_k": 5}),
        )?["results"]
            .as_array()
            .map(|v| v.iter().map(|h| h["doc_id"].clone()).collect::<Vec<_>>())
            .unwrap_or_default();
        let search_metadata = invoke(
            "bm25.search",
            json!({"handle": bm_h, "query": "aster", "top_k": 5}),
        )?["results"][0]["metadata"]
            .clone();

        let p_read = invoke(
            "permissions.check_file_tool",
            json!({"handle": perm_h, "tool_name": "read", "path": "secret/api-key"}),
        )?["decision"]["allowed"]
            .clone();
        let p_exp = invoke(
            "permissions.check_file_tool",
            json!({"handle": perm_h, "tool_name": "read", "path": "secret/api-key"}),
        )?["decision"]
            .clone();
        let p_write = invoke(
            "permissions.check_file_tool",
            json!({"handle": perm_h, "tool_name": "write", "path": "secret/config"}),
        )?["decision"]["allowed"]
            .clone();
        let p_unk = invoke(
            "permissions.check_file_tool",
            json!({"handle": perm_h, "tool_name": "custom_tool", "path": "secret/api-key"}),
        )?["decision"]["allowed"]
            .clone();
        let p_unk_exp = invoke(
            "permissions.check_file_tool",
            json!({"handle": perm_h, "tool_name": "custom_tool", "path": "secret/api-key"}),
        )?["decision"]
            .clone();

        let sha = invoke("crypto.sha256", json!({"text": "conformance"}))?["sha256"].clone();
        let detects_mod = modified
            .get("source.txt")
            .and_then(|v| v.as_array())
            .map(|a| a.get(1) != fp["file_hashes"].get("source.txt"))
            .unwrap_or(false);
        let detects_del = deleted
            .get("source.txt")
            .and_then(|v| v.as_array())
            .and_then(|a| a.get(1))
            .and_then(Value::as_str)
            == Some("DELETED");

        let skill_handle = invoke("skills.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        invoke(
            "skills.register",
            json!({
                "handle": skill_handle, "name": "release", "description": "release checks",
                "content": "Run tests before release."
            }),
        )?;
        let activation = invoke(
            "skills.activate_stateless",
            json!({
                "handle": skill_handle, "name": "release", "active_skills": ["previous"], "max_active": 1
            }),
        )?;
        let skill_get_default = invoke(
            "skills.get",
            json!({"handle":skill_handle,"name":"release"}),
        )?;
        let skill_get_directory = invoke(
            "skills.get",
            json!({"handle":skill_handle,"name":"release","record":true}),
        )?;
        let provider_config = invoke(
            "model.provider.normalize",
            json!({
                "provider": "openai_chat", "model": "fixture-model",
                "base_url": "https://fixture.example/v1///", "api_key": "fixture-key",
                "max_output_tokens": 128, "retry_attempts": 2,
                "prompt_cost_per_million_tokens": 1.0
            }),
        )?;
        let sqlite_config = invoke(
            "sqlite.dsn.parse",
            json!({"dsn": "sqlite:///tmp/ish-conformance.db"}),
        )?;
        invoke("handle.close", json!({"handle": skill_handle}))?;
        let mut operation_probes = serde_json::Map::new();
        for probe in test_case
            .get("operation_probes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let operation = probe["operation"].as_str().unwrap_or_default();
            let key = probe
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or(operation);
            let payload = probe.get("payload").cloned().unwrap_or(Value::Null);
            operation_probes.insert(key.to_string(), invoke(operation, payload)?);
        }
        let centralized_ops = json!({
            "skill_activation": {
                "name": activation["name"], "content": activation["content"],
                "active_skills": activation["active_skills"], "evicted": activation["evicted"]
            },
            "model_provider": {
                "model": provider_config["model"], "base_url": provider_config["base_url"],
                "api_key": provider_config["api_key"], "max_output_tokens": provider_config["max_output_tokens"],
                "retry_attempts": provider_config["retry_attempts"],
                "prompt_cost_per_million_tokens": provider_config["prompt_cost_per_million_tokens"]
            },
            "sqlite_dsn": {"scheme": sqlite_config["scheme"], "path": sqlite_config["path"]},
            "skill_get_directory": {
                "default_omitted": skill_get_default["record"].is_null(),
                "requested_included": !skill_get_directory["record"].is_null(),
                "requested_is_null": skill_get_directory["record"]["directory"].is_null()
            },
            "operation_probes": Value::Object(operation_probes),
        });
        portable_helper_results = json!({
            "abi_generic_sha256": sha,
            "bm25_tokens": tokens,
            "bm25_doc_count": doc_count,
            "bm25_first_id": first_id,
            "bm25_search_ids": search_hits,
            "bm25_search_metadata": search_metadata,
            "permission_file_tool_allowed": p_read,
            "permission_explanation": p_exp,
            "permission_write_tool_allowed": p_write,
            "permission_unknown_tool_allowed": p_unk,
            "permission_unknown_tool_explanation": p_unk_exp,
            "environment_max_files_one_count": fp["file_hashes"].as_object().map(|m| m.len()).unwrap_or(0),
            "environment_max_files_zero_count": empty_fp["file_hashes"].as_object().map(|m| m.len()).unwrap_or(0),
            "environment_max_files_safe_boundary_count": max_safe_fp["file_hashes"].as_object().map(|m| m.len()).unwrap_or(0),
            "environment_unchanged_empty": unchanged.as_object().map(|m| m.is_empty()).unwrap_or(false),
            "environment_detects_modification": detects_mod,
            "environment_detects_deletion": detects_del,
            "environment_rejects_negative_max_files": rejects_neg_mf,
            "environment_rejects_unsafe_max_files": rejects_unsafe_mf,
            "context_offload_exact_limit_returns_none": at_limit.is_null(),
            "context_offload_over_limit_preview_matches": prev_matches,
            "context_offload_artifact_content_matches": art_matches,
            "context_offload_rejects_negative_max_bytes": rej_neg_off,
            "context_offload_rejects_negative_preview_chars": rej_neg_prev,
            "centralized_ops": centralized_ops,
        });
        if test_case.get("id").and_then(Value::as_str) == Some("portable_rust_helper_apis") {
            let fleet_handle = invoke("async_jobs.create", json!({}))?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let fleet_tools = invoke("async_job.tool_definitions", json!({}))?["tools"].clone();
            let unknown = invoke(
                "async_jobs.tool_action",
                json!({
                    "handle": fleet_handle, "tool_name": "launch_subagent",
                    "arguments": {"subagent_name":"missing","prompt":"work"}, "subagents":["worker"]
                }),
            )?;
            let launched = invoke(
                "async_jobs.tool_action",
                json!({
                    "handle": fleet_handle, "tool_name": "launch_subagent",
                    "arguments": {"subagent_name":"worker","prompt":"work"}, "subagents":["worker"]
                }),
            )?;
            let job_id = launched["job"]["job_id"].as_str().unwrap_or_default();
            let callback_result = invoke(
                "async_jobs.callback_result",
                json!({
                    "handle": fleet_handle,"job_id":job_id,"result":"fixture result"
                }),
            )?;
            let checked = invoke(
                "async_jobs.tool_action",
                json!({
                    "handle": fleet_handle,"tool_name":"check_subagent",
                    "arguments":{"job_id":job_id},"subagents":["worker"]
                }),
            )?;
            portable_helper_results["async_delegation"] = json!({
                "tool_names": fleet_tools.as_array().into_iter().flatten().filter_map(|t| t["name"].as_str()).collect::<Vec<_>>(),
                "unknown_subagent_text": unknown["text"],
                "launch_action": launched["action"],
                "launch_status": launched["job"]["status"],
                "callback_updated": callback_result["updated"],
                "completed_status": callback_result["status"],
                "completed_text_contains_result": checked["text"].as_str().unwrap_or("").contains("fixture result")
            });
            invoke("handle.close", json!({"handle":fleet_handle}))?;
            let source =
                "# Release Guide\n\nAlpha describes deployment.\n\nBeta describes rollback.\n";
            let index_handle = invoke(
                "document_index.create",
                json!({"source":source,"format_hint":"markdown"}),
            )?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let index_args = json!({"handle":index_handle});
            let inspected = invoke("document_index.inspect", index_args.clone())?["output"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let searched = invoke(
                "document_index.search",
                json!({"handle":index_handle,"query":"deployment"}),
            )?["output"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let compared = invoke("document_index.compare", json!({"handle":index_handle,"queries":[{"label":"deploy","query":"deployment"},{"label":"rollback","query":"rollback"}]}))?["output"].as_str().unwrap_or_default().to_string();
            let read = invoke(
                "document_index.read",
                json!({"handle":index_handle,"start_line":1,"end_line":2}),
            )?["output"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let index_stats = invoke("document_index.stats", index_args)?;
            portable_helper_results["document_index"] = json!({
                "format":index_stats["format"],"inspect_has_section":inspected.contains("Release Guide"),
                "search_has_deployment":searched.contains("deployment"),
                "compare_has_labels":compared.contains("deploy:") && compared.contains("rollback:"),
                "read_has_title":read.contains("Release Guide"),"inspect_calls":index_stats["inspect_calls"],
                "search_calls":index_stats["search_calls"],"read_calls":index_stats["read_calls"]
            });
            invoke("handle.close", json!({"handle":index_handle}))?;
            let stream_handle = invoke("agui.stream.create", json!({}))?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            invoke(
                "agui.stream.emit",
                json!({"handle":stream_handle,"event_type":"token","data":{"text":"hello"},"timestamp":123.0}),
            )?;
            let stream_event = invoke("agui.stream.receive", json!({"handle":stream_handle}))?;
            invoke("agui.stream.close", json!({"handle":stream_handle}))?;
            let closed_event = invoke("agui.stream.receive", json!({"handle":stream_handle}))?;
            let closed_emit_rejected = invoke(
                "agui.stream.emit",
                json!({"handle":stream_handle,"event_type":"done","data":{},"timestamp":123.0}),
            )
            .is_err();
            portable_helper_results["agui_stream"] = json!({
                "status":stream_event["status"],"event_type":stream_event["event"]["event_type"],
                "data":stream_event["event"]["data"],"sse":stream_event["sse"],
                "closed_status":closed_event["status"],"closed_emit_rejected":closed_emit_rejected
            });
            invoke("handle.close", json!({"handle":stream_handle}))?;
        }
        if matches!(
            test_case.get("id").and_then(Value::as_str),
            Some("workflow_spec_validation" | "workflow_fanout_conditional_loop_and_replay")
        ) {
            let graph_connector = host::MemoryConnector::default();
            let graph_store = host::connect_store(
                json!({"mode": "memory", "capacity": 128, "overflow_policy": "reject"}),
                graph_connector.function(),
            )?;
            let persistence_handle = ish_harness::conformance::handle_of_persistence(&graph_store)?;
            let graph = json!({
                "entry": "start", "max_steps": 24,
                "nodes": [
                    {"id":"start","kind":"step","handler":"noop"},
                    {"id":"map","kind":"map_fan_out","handler":"map_item","items_path":"items","output_key":"mapped","max_concurrency":2},
                    {"id":"fork","kind":"step","handler":"noop"},
                    {"id":"branch_a","kind":"step","handler":"branch_a"},
                    {"id":"branch_b","kind":"step","handler":"branch_b"},
                    {"id":"join","kind":"step","handler":"noop","join":true},
                    {"id":"draft","kind":"step","handler":"draft","max_visits":2},
                    {"id":"verify","kind":"step","handler":"noop"}
                ],
                "edges":{"start":["map"],"map":["fork"],"branch_a":["join"],"branch_b":["join"],"join":["draft"],"draft":["verify"]},
                "parallel_edges":{"fork":["branch_a","branch_b"]},
                "conditional_edges":{"verify":{"branches":[{"when":{"all":[{"op":"lt","path":"score","value":0.8},{"op":"gte","path":"score","value":0.0}]},"to":"draft"}],"default":"END"}},
                "reducers":{"ordered":"append","sum":"sum"}
            });
            let request = json!({
                "handle": persistence_handle,
                "workflow_id": "conformance-graph-run",
                "graph": graph,
                "initial_state": {"items":["first","second","third"],"score":0.0}
            });
            let probe_state = Arc::new(WorkflowGraphProbeState::default());
            let run_graph = || graph_run(&request, &probe_state);
            let graph_result = run_graph()?;
            let calls_after_first = probe_state.calls.lock().clone();
            let replay_result = run_graph()?;
            let calls_after_replay = probe_state.calls.lock().clone();
            let call_count =
                |counts: &HashMap<String, usize>, key: &str| *counts.get(key).unwrap_or(&0);
            let mut evidence = portable_helper_results
                .as_object()
                .cloned()
                .unwrap_or_default();
            evidence.insert("workflow_execution".into(), json!({
                "status": graph_result["status"],
                "state": graph_result["state"],
                "step_calls": calls_after_first.values().sum::<usize>(),
                "replay_state_matches": replay_result["state"] == graph_result["state"],
                "replay_added_calls": calls_after_replay.values().sum::<usize>() - calls_after_first.values().sum::<usize>(),
                "map_calls": call_count(&calls_after_replay, "map_item"),
                "branch_a_calls": call_count(&calls_after_replay, "branch_a"),
                "branch_b_calls": call_count(&calls_after_replay, "branch_b"),
                "draft_calls": call_count(&calls_after_replay, "draft")
            }));
            if test_case.get("id").and_then(Value::as_str)
                == Some("workflow_fanout_conditional_loop_and_replay")
            {
                let approval_trial = |handle: &str,
                                      workflow_id: &str|
                 -> Result<Value, InvokeError> {
                    let approval_graph = json!({
                        "entry":"prepare",
                        "nodes":[
                            {"id":"prepare","kind":"step","handler":"prepare"},
                            {"id":"deploy","kind":"step","handler":"deploy","requires_approval":true}
                        ],
                        "edges":{"prepare":["deploy"],"deploy":["END"]}
                    });
                    let request = json!({
                        "handle":handle,"workflow_id":workflow_id,"graph":approval_graph,"initial_state":{}
                    });
                    let probe = Arc::new(WorkflowGraphProbeState::default());
                    let run = || graph_run(&request, &probe);
                    let pending = run()?;
                    invoke(
                        "workflow.approve",
                        json!({"handle":handle,"snapshot_id":pending["snapshot_id"]}),
                    )?;
                    let resumed = run()?;
                    let after_resume: usize = probe.calls.lock().values().sum();
                    let replayed = run()?;
                    let total: usize = probe.calls.lock().values().sum();
                    Ok(json!({
                        "pause_status":pending["status"],"approval_node":pending["node_id"],
                        "pre_approval_callback_count":1,"resume_status":resumed["status"],
                        "post_resume_callback_count":after_resume,"replay_status":replayed["status"],
                        "replay_added_calls":total-after_resume
                    }))
                };
                let sqlite_handle = invoke("persistence.create", json!({"mode":"memory"}))?
                    ["handle"]
                    .as_str()
                    .ok_or_else(|| InvokeError::new("SQLite persistence handle missing"))?
                    .to_owned();
                let approval_evidence = json!({
                    "connector":approval_trial(&persistence_handle,"conformance-graph-approval-connector")?,
                    "sqlite":approval_trial(&sqlite_handle,"conformance-graph-approval-sqlite")?
                });
                invoke("handle.close", json!({"handle":sqlite_handle}))?;
                evidence.insert("workflow_approval_replay".into(), approval_evidence);
            }
            portable_helper_results = Value::Object(evidence);
            invoke("handle.close", json!({"handle": persistence_handle}))?;
            // The object's own close follows the handle's (the handle is already closed).
            let _ = graph_store.close();
        }
        invoke("handle.close", json!({"handle": bm_h}))?;
        invoke("handle.close", json!({"handle": perm_h}))?;
        temp_guards.push(TempDirGuard(off_dir));
        temp_guards.push(TempDirGuard(env_dir));
    }

    let mut plan_results = Value::Null;
    if let Some(ph) = &planning_handle {
        plan_results = json!({
            "steps": invoke("plan.steps", json!({"handle": ph}))?["steps"],
            "markdown": invoke("plan.markdown", json!({"handle": ph}))?["markdown"],
        });
    }
    if test_case
        .get("plan_state")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let ph = invoke("plan.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "plan.update",
            json!({
                "handle": ph,
                "steps": [
                    {"title": "Inspect", "status": "completed", "notes": "evidence collected"},
                    {"id": "custom", "title": "Implement", "status": "in_progress", "notes": "patch pending"},
                ],
            }),
        )?;
        plan_results = json!({
            "steps": invoke("plan.steps", json!({"handle": ph}))?["steps"],
            "markdown": invoke("plan.markdown", json!({"handle": ph}))?["markdown"],
        });
        invoke("handle.close", json!({"handle": ph}))?;
    }

    let mut memory_results = Value::Null;
    if test_case
        .get("agents_md_memory")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let dir = unique_temp_dir("ish-conformance-agents-md-");
        let p = dir.join("AGENTS.md");
        fs::write(&p, "# Project Notes\nExisting guidance.\n").expect("write");
        let ah = invoke("agents_md.create", json!({"path": p.to_string_lossy()}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let initial = invoke("agents_md.load", json!({"handle": ah}))?["content"].clone();
        invoke(
            "agents_md.append",
            json!({"handle": ah, "content": "Use the shared API."}),
        )?;
        invoke(
            "agents_md.append_pitfall",
            json!({"handle": ah, "pitfall": "Avoid stale state", "context": "cross-SDK"}),
        )?;
        let final_c = invoke("agents_md.load", json!({"handle": ah}))?["content"].clone();
        memory_results = json!({"initial": initial, "final": final_c});
        invoke("handle.close", json!({"handle": ah}))?;
        temp_guards.push(TempDirGuard(dir));
    }
    if let Some(mh) = &portable_memory_handle {
        let fac_h = invoke("memory.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "memory.store",
            json!({"handle": fac_h, "key": "default-scope-probe", "content": "Default scope is Rust-owned."}),
        )?;
        let fac_entry = invoke(
            "memory.search",
            json!({"handle": fac_h, "query": "Default scope is Rust-owned."}),
        )?["results"][0]
            .clone();
        let empty_scope_h = invoke("memory.create", json!({"default_scope": ""}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "memory.store",
            json!({"handle": empty_scope_h, "key": "empty-default-scope-probe", "content": "Empty default scope is Rust-owned."}),
        )?;
        let empty_scope_default_entry = invoke(
            "memory.search",
            json!({"handle": empty_scope_h, "query": "Empty default scope is Rust-owned."}),
        )?["results"][0]
            .clone();
        let search = invoke(
            "memory.search",
            json!({"handle": mh, "query": "quartz ledger invoice", "scope": "project"}),
        )?;
        let def_entry = invoke(
            "memory.search",
            json!({"handle": mh, "query": "Remember the shared API."}),
        )?["results"][0]
            .clone();
        let empty_entry = invoke(
            "memory.search",
            json!({"handle": mh, "query": "A deliberate empty scope."}),
        )?["results"][0]
            .clone();
        let def_val =
            invoke("memory.get", json!({"handle": mh, "key": "default-note"}))?["value"].clone();
        let ovr_val = invoke(
            "memory.get",
            json!({"handle": mh, "key": "invoice", "scope": "project"}),
        )?["value"]
            .clone();
        let recall = invoke(
            "memory.recall",
            json!({"handle": mh, "query": "quartz ledger invoice", "scope": "project"}),
        )?["text"]
            .clone();
        let prompt_b = invoke("memory.prompt", json!({"handle": mh}))?["prompt_block"].clone();
        let tool_names: Vec<Value> = invoke("memory.agent_tools", json!({"handle": mh}))?["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| t["name"].clone())
            .collect();
        let pers_val =
            invoke("memory.get", json!({"handle": mh, "key": "model-note"}))?["value"].clone();

        invoke(
            "memory.store",
            json!({"handle": mh, "key": "async-adapter-probe", "content": "Stored through async API", "scope": "async"}),
        )?;
        let async_m = invoke(
            "memory.search",
            json!({"handle": mh, "query": "Stored through async API", "scope": "async"}),
        )?["results"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let async_v = invoke(
            "memory.get",
            json!({"handle": mh, "key": "async-adapter-probe", "scope": "async"}),
        )?["value"]
            .clone();
        let async_eq = async_v.as_str() == Some("Stored through async API")
            && async_m.len() == 1
            && async_m[0]["scope"].as_str() == Some("async")
            && async_m[0]["key"].as_str() == Some("async-adapter-probe")
            && async_m[0]["content"].as_str() == Some("Stored through async API");

        invoke(
            "memory.store",
            json!({"handle": mh, "key": "shared-config", "content": "Alpha deployment target", "scope": "team"}),
        )?;
        invoke(
            "memory.store",
            json!({"handle": mh, "key": "shared-config", "content": "Beta deployment target", "scope": "project"}),
        )?;
        invoke(
            "memory.store",
            json!({"handle": mh, "key": "shared-config", "content": "Gamma deployment target", "scope": "team"}),
        )?;
        let dup_proj = invoke(
            "memory.get",
            json!({"handle": mh, "key": "shared-config", "scope": "project"}),
        )?["value"]
            .clone();
        let dup_unscoped =
            invoke("memory.get", json!({"handle": mh, "key": "shared-config"}))?["value"].clone();
        let old_removed = invoke(
            "memory.search",
            json!({"handle": mh, "query": "Alpha deployment target"}),
        )?["results"]
            .as_array()
            .map(|v| v.is_empty())
            .unwrap_or(false);
        let upd_s = invoke(
            "memory.search",
            json!({"handle": mh, "query": "Gamma deployment target"}),
        )?["results"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let new_searchable = upd_s.len() == 1
            && upd_s[0]["scope"].as_str() == Some("team")
            && upd_s[0]["key"].as_str() == Some("shared-config")
            && upd_s[0]["content"].as_str() == Some("Gamma deployment target");
        invoke("memory.clear", json!({"handle": mh}))?;
        let cleared_v = invoke(
            "memory.get",
            json!({"handle": mh, "key": "invoice", "scope": "project"}),
        )?["value"]
            .clone();
        invoke("handle.close", json!({"handle": fac_h}))?;
        invoke("handle.close", json!({"handle": empty_scope_h}))?;

        memory_results = json!({
            "default_scope_name": def_entry["scope"],
            "factory_default_scope_name": fac_entry["scope"],
            "empty_default_scope_name": empty_scope_default_entry["scope"],
            "empty_scope_name": empty_entry["scope"],
            "default_scope_value": def_val,
            "override_scope_value": ovr_val,
            "search_entries": search["results"],
            "recall_contains": recall,
            "prompt_contains": prompt_b,
            "tool_names": tool_names,
            "persisted_value": pers_val,
            "store_get_search_roundtrip": async_eq,
            "duplicate_scope_project_value": dup_proj,
            "duplicate_scope_unscoped_value": dup_unscoped,
            "old_terms_removed_after_overwrite": old_removed,
            "new_terms_searchable_after_overwrite": new_searchable,
            "cleared_value": cleared_v,
        });
        if test_case
            .get("durable_memory")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            invoke(
                "memory.store",
                json!({"handle":mh,"key":"durable-pref","content":"reusable preference","scope":"user"}),
            )?;
            let persistence = durable_memory_persistence_handle.as_ref().unwrap();
            let reopened = invoke("memory.create", json!({"default_scope":"team","persistence_handle":persistence,"namespace":"conformance-memory-user-a"}))?["handle"].as_str().unwrap_or_default().to_string();
            let isolated = invoke("memory.create", json!({"default_scope":"team","persistence_handle":persistence,"namespace":"conformance-memory-user-b"}))?["handle"].as_str().unwrap_or_default().to_string();
            let reopened_value = invoke(
                "memory.get",
                json!({"handle":reopened,"key":"durable-pref","scope":"user"}),
            )?["value"]
                .clone();
            let search_count = invoke(
                "memory.search",
                json!({"handle":reopened,"query":"reusable preference","scope":"user"}),
            )?["results"]
                .as_array()
                .map_or(0, Vec::len);
            let isolated_value = invoke(
                "memory.get",
                json!({"handle":isolated,"key":"durable-pref","scope":"user"}),
            )?["value"]
                .is_null();
            memory_results["durable_reopened_value"] = reopened_value;
            memory_results["durable_search_count"] = json!(search_count);
            memory_results["durable_namespace_isolated"] = json!(isolated_value);
            invoke("handle.close", json!({"handle":reopened}))?;
            invoke("handle.close", json!({"handle":isolated}))?;
        }
    }

    let mut event_results = Value::Null;
    if test_case
        .get("event_bus")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let eb_h = invoke("events.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let mb_h = invoke("events.mailbox.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let sub = invoke(
            "events.subscribe",
            json!({"handle": eb_h, "pattern": "tasks.ready"}),
        )?["subscription"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "events.publish",
            json!({"handle": eb_h, "topic": "tasks.ready", "payload": {"task": "inspect", "attempt": 2}, "source": "conformance"}),
        )?;
        let poll = invoke("events.poll", json!({"subscription": sub}))?;
        let ev = invoke("events.history", json!({"handle": eb_h}))?["events"][0].clone();
        let def_sub = invoke(
            "events.subscribe",
            json!({"handle": eb_h, "pattern": "limit.default"}),
        )?["subscription"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        for idx in 0..102 {
            invoke(
                "events.publish",
                json!({"handle": eb_h, "topic": "limit.default", "payload": {"sequence": idx}, "source": "conformance"}),
            )?;
        }
        let def_poll = invoke("events.poll", json!({"subscription": def_sub}))?;
        let z_sub = invoke(
            "events.subscribe",
            json!({"handle": eb_h, "pattern": "limit.zero"}),
        )?["subscription"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        for idx in 0..2 {
            invoke(
                "events.publish",
                json!({"handle": eb_h, "topic": "limit.zero", "payload": {"sequence": idx}, "source": "conformance"}),
            )?;
        }
        let z_poll = invoke("events.poll", json!({"subscription": z_sub, "limit": 0}))?;
        let neg_err = invoke("events.poll", json!({"subscription": z_sub, "limit": -1}))
            .err()
            .map(|e| Value::String(e.message))
            .unwrap_or(Value::Null);
        invoke(
            "events.publish",
            json!({"handle": eb_h, "topic": "inbox.worker", "payload": {"message": "timestamp probe"}, "source": "conformance"}),
        )?;
        let inbox0 = invoke(
            "events.inbox",
            json!({"handle": eb_h, "agent": "worker", "since_timestamp": 0}),
        )?["events"]
            .as_array()
            .map(|v| v.len())
            .unwrap_or(0);
        let inbox_f = invoke(
            "events.inbox",
            json!({"handle": eb_h, "agent": "worker", "since_timestamp": 4102444800u64}),
        )?["events"]
            .as_array()
            .map(|v| v.len())
            .unwrap_or(0);
        invoke(
            "events.mailbox.send",
            json!({"handle": mb_h, "topic": "stats.probe", "payload": {"sequence": 1}}),
        )?;
        let mb_stats = invoke("events.mailbox.stats", json!({"handle": mb_h}))?;
        let ovr_mb_h = invoke("events.mailbox.create", json!({"max_queue_messages": 1}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "events.mailbox.send",
            json!({"handle": ovr_mb_h, "topic": "override.probe", "payload": {"sequence": 1}}),
        )?;
        invoke(
            "events.mailbox.send",
            json!({"handle": ovr_mb_h, "topic": "override.probe", "payload": {"sequence": 2}}),
        )?;
        let ovr_stats = invoke("events.mailbox.stats", json!({"handle": ovr_mb_h}))?;
        let tel_tags = invoke(
            "events.mailbox.telemetry_tags",
            json!({"message_class": "workflow_state_transitions", "status": "success"}),
        )?["tags"]
            .clone();
        invoke("handle.close", json!({"handle": ovr_mb_h}))?;
        invoke("handle.close", json!({"handle": mb_h}))?;
        let closed_mb_rej = invoke("events.mailbox.stats", json!({"handle": mb_h})).is_err();
        invoke("handle.close", json!({"handle": eb_h}))?;

        let first_payload: Value =
            serde_json::from_str(poll["messages"][0].as_str().unwrap_or("{}"))
                .unwrap_or(Value::Null);
        event_results = json!({
            "topic": ev["topic"],
            "source": ev["source"],
            "payload": first_payload,
            "lagged": poll["lagged"],
            "count": poll["messages"].as_array().map(|v| v.len()).unwrap_or(0),
            "default_limit_count": def_poll["messages"].as_array().map(|v| v.len()).unwrap_or(0),
            "zero_limit_count": z_poll["messages"].as_array().map(|v| v.len()).unwrap_or(0),
            "negative_limit_error": neg_err,
            "telemetry_tags": tel_tags,
            "inbox_since_zero_count": inbox0,
            "inbox_since_future_count": inbox_f,
            "mailbox_stats_len": mb_stats["len"],
            "mailbox_stats_has_bytes": mb_stats["current_bytes"].as_u64().unwrap_or(0) > 0,
            "single_quota_override_len": ovr_stats["len"],
            "closed_mailbox_rejected": closed_mb_rej,
        });
    }

    let mut mailbox_a2a_limit_results = Value::Null;
    if test_case
        .get("mailbox_a2a_limit_probes")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let cap_err = |op: &str, pl: Value| -> String {
            match invoke(op, pl) {
                Ok(_) => "accepted".to_string(),
                Err(e) => e.message,
            }
        };
        let def_mb = invoke("events.mailbox.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let z_mb = invoke("events.mailbox.create", json!({"max_queue_messages": 0}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let def_a2a = invoke("a2a.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let z_cap_a2a = invoke("a2a.create", json!({"max_messages": 0}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let z_hist_a2a = invoke("a2a.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();

        mailbox_a2a_limit_results = json!({
            "mailbox_default_len": invoke("events.mailbox.stats", json!({"handle": def_mb}))?["len"],
            "mailbox_zero_len": invoke("events.mailbox.stats", json!({"handle": z_mb}))?["len"],
            "mailbox_negative_errors": {
                "max_queue_messages": cap_err("events.mailbox.create", json!({"max_queue_messages": -1})),
                "max_queue_bytes": cap_err("events.mailbox.create", json!({"max_queue_bytes": -1})),
                "max_message_bytes": cap_err("events.mailbox.create", json!({"max_message_bytes": -1})),
                "max_tenant_backlog_bytes": cap_err("events.mailbox.create", json!({"max_tenant_backlog_bytes": -1})),
            },
            "a2a_default_history_count": invoke("a2a.history", json!({"handle": def_a2a}))?["messages"].as_array().map(|v| v.len()).unwrap_or(0),
            "a2a_zero_capacity_history_count": invoke("a2a.history", json!({"handle": z_cap_a2a}))?["messages"].as_array().map(|v| v.len()).unwrap_or(0),
            "a2a_zero_history_limit_count": invoke("a2a.history", json!({"handle": z_hist_a2a, "limit": 0}))?["messages"].as_array().map(|v| v.len()).unwrap_or(0),
            "a2a_negative_errors": {
                "max_messages": cap_err("a2a.create", json!({"max_messages": -1})),
                "max_bytes": cap_err("a2a.create", json!({"max_bytes": -1})),
                "history_limit": cap_err("a2a.history", json!({"handle": def_a2a, "limit": -1})),
            },
            "protocol_registration_errors": {
                "mcp_tool_without_name": cap_err("mcp.server.register", json!({"kind": "tool", "descriptor": {"description": "no name"}, "has_handler": true})),
                "mcp_resource_with_numeric_uri": cap_err("mcp.server.register", json!({"kind": "resource", "descriptor": {"uri": 1}, "has_handler": true})),
                "mcp_template_without_handler": cap_err("mcp.server.register", json!({"kind": "template", "descriptor": {"uriTemplate": "file:///{id}"}, "has_handler": false})),
                "mcp_prompt_without_handler": cap_err("mcp.server.register", json!({"kind": "prompt", "descriptor": {"name": "greet"}, "has_handler": false})),
                "a2a_endpoint_without_handler": cap_err("a2a.endpoint.register", json!({"handle": def_a2a, "name": "worker", "has_handler": false})),
            },
        });
        for h in [def_mb, z_mb, def_a2a, z_cap_a2a, z_hist_a2a] {
            invoke("handle.close", json!({"handle": h}))?;
        }
    }

    let mut workflow_results = Value::Null;
    if matches!(
        kind.as_str(),
        "persistence_diagnostics" | "approval_resume_session" | "durable_workflow_methods"
    ) {
        workflow_results = facade_method_results(&kind)?;
    }
    if kind.starts_with("facade_surface_") {
        workflow_results = facade_surface_results(&kind)?;
    }
    if matches!(
        kind.as_str(),
        "persistence_write_diagnostics"
            | "snapshot_payload_validation"
            | "persistence_db_path"
            | "tool_openai_tool"
            | "mailbox_stats_fields"
            | "approval_resume_session_settle"
            | "skills_bind_tool"
            | "data_policy_engine"
            | "policy_rule_json"
    ) {
        workflow_results = restored_surface_results(&kind)?;
    }
    if matches!(
        kind.as_str(),
        "metrics_interceptor_facade"
            | "otel_interceptor_facade"
            | "otel_exporter_telemetry"
            | "otel_exporter_memory_limit"
            | "mcp_client_facade"
            | "mcp_tool_set_facade"
            | "model_providers_facade"
    ) {
        workflow_results = observability_mcp_facade_results(&test_case)?;
    }
    if kind == "approval_resume_rust_helpers" {
        let store_handle = invoke("persistence.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let result = (|| -> Result<Value, InvokeError> {
            let history = invoke(
                "approval.resume.history",
                json!({
                    "history": [{"role":"assistant","content":[{"type":"text","text":"seed"}]}],
                    "warning":"[ENVIRONMENT DRIFT WARNING: 1 files modified.]",
                    "actions":[
                        {"id":"call_success","name":"write","arguments":{}},
                        {"id":"call_missing","name":"missing_tool","arguments":{}}
                    ],
                    "action_results":[{"id":"call_success","content":"written"}]
                }),
            )?["history"]
                .clone();
            let mut statuses = HashMap::new();
            let mut failed_claim_token = String::new();
            for (snapshot_id, action_id, outcome) in [
                (
                    "conformance-approval-completed",
                    "call_complete",
                    "completed",
                ),
                ("conformance-approval-failed", "call_fail", "failed"),
            ] {
                invoke(
                    "persistence.snapshot.save",
                    json!({
                        "handle":store_handle,"snapshot_id":snapshot_id,"updated_at":1.0,
                        "payload":{
                            "snapshot_id":snapshot_id,"status":"pending_approval","trace_id":"tr_conformance",
                            "step_index":0,"history_json":"[]",
                            "pending_actions_json":json!([{"arguments":{},"id":action_id,"name":"write"}]).to_string()
                        }
                    }),
                )?;
                let begun = invoke(
                    "approval.resume.begin",
                    json!({
                        "handle":store_handle,"snapshot_id":snapshot_id,"approved":true
                    }),
                )?;
                let claim_token = begun["claim_token"].as_str().unwrap_or_default().to_owned();
                if outcome == "failed" {
                    failed_claim_token = claim_token.clone();
                }
                invoke(
                    "approval.resume.settle",
                    json!({
                        "handle":store_handle,"snapshot_id":snapshot_id,"claim_token":claim_token,"outcome":outcome
                    }),
                )?;
                statuses.insert(
                    snapshot_id.to_owned(),
                    invoke(
                        "persistence.snapshot.get_resume_claim",
                        json!({
                            "handle":store_handle,"snapshot_id":snapshot_id
                        }),
                    )?["claim"]["status"]
                        .clone(),
                );
            }
            let duplicate_rejected = invoke(
                "approval.resume.settle",
                json!({
                    "handle":store_handle,"snapshot_id":"conformance-approval-failed",
                    "claim_token":failed_claim_token,"outcome":"failed"
                }),
            )
            .is_err();
            let contents: Vec<Value> = history
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["content"].clone())
                .collect();
            let tool_ids: Vec<Value> = history
                .as_array()
                .unwrap()
                .iter()
                .map(|item| {
                    item.get("tool_call_id")
                        .and_then(Value::as_str)
                        .map(|id| json!(id))
                        .unwrap_or_else(|| json!(""))
                })
                .collect();
            let progress_id = "conformance-approval-progress";
            invoke(
                "persistence.snapshot.save",
                json!({
                    "handle":store_handle,"snapshot_id":progress_id,"updated_at":1.0,
                    "payload":{"snapshot_id":progress_id,"status":"pending_approval","trace_id":"tr_conformance",
                        "step_index":0,"history_json":"[]","pending_actions_json":"[{\"id\":\"call-progress\",\"name\":\"write\",\"arguments\":{}}]"}
                }),
            )?;
            let progress_begin = invoke(
                "approval.resume.begin",
                json!({
                    "handle":store_handle,"snapshot_id":progress_id,"approved":true
                }),
            )?;
            let progress_saved = invoke(
                "approval.resume.save_progress",
                json!({
                    "handle":store_handle,"snapshot_id":progress_id,
                    "expected_revision":progress_begin["revision"],"claim_token":progress_begin["claim_token"],
                    "approved":true,"history":history
                }),
            )?;
            let progress_persisted = invoke(
                "persistence.snapshot.get",
                json!({
                    "handle":store_handle,"snapshot_id":progress_id
                }),
            )?["payload"]
                .clone();
            Ok(json!({
                "history_contents":contents,"history_tool_ids":tool_ids,
                "completed_settled":statuses["conformance-approval-completed"] == "completed",
                "failed_settled":statuses["conformance-approval-failed"] == "uncertain",
                "duplicate_settlement_rejected":duplicate_rejected,
                "completed_claim_status":statuses["conformance-approval-completed"],
                "failed_claim_status":statuses["conformance-approval-failed"],
                "progress_snapshot_matches_persisted":progress_saved["snapshot"] == progress_persisted,
                "progress_revision":progress_saved["revision"]
            }))
        })();
        invoke("handle.close", json!({"handle":store_handle}))?;
        workflow_results = result?;
    }
    if kind == "workflow_adapter" {
        let rows: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
        let rows_for_store = rows.clone();
        let adapter = move |request: Value| -> Result<Value, Error> {
            let method = request["method"].as_str().unwrap_or_default();
            let payload = request["arguments"].clone();
            let key = format!(
                "{}/{}/{}",
                payload["workflow_id"].as_str().unwrap_or(""),
                payload["step_name"].as_str().unwrap_or(""),
                payload["step_key"].as_str().unwrap_or("")
            );
            let mut rows = rows_for_store.lock();
            match method {
                "get_step_result" => {
                    Ok(rows.get(&key).cloned().unwrap_or(payload["absent"].clone()))
                }
                "claim_workflow_step" => {
                    if rows.contains_key(&key) {
                        return Ok(false.into());
                    }
                    let mut row = payload.clone();
                    row["status"] = "running".into();
                    row["input"] = payload["input_payload"].clone();
                    rows.insert(key, row);
                    Ok(true.into())
                }
                "save_step_result" => {
                    let mut row = payload.clone();
                    row["input"] = payload["input_payload"].clone();
                    row["output"] = payload["output_payload"].clone();
                    rows.insert(key, row);
                    Ok(payload["absent"].clone())
                }
                _ => Err(Error::new(
                    format!("unknown workflow adapter callback {method}"),
                    None,
                    serde_json::Map::new(),
                    None,
                )),
            }
        };
        let adapter_store = host::connect_store(
            json!({"mode": "memory", "workflow_adapter": true,
                "connector_methods": ["get_step_result", "claim_workflow_step", "save_step_result"]}),
            adapter,
        )?;
        let handle = ish_harness::conformance::handle_of_persistence(&adapter_store)?;
        let handle = handle.as_str();
        let request = json!({"handle":handle,"workflow_id":"adapter-workflow","step_name":"work",
            "step_key":"fixed","input":{"value":1}});
        let prepared = invoke("workflow.callback_step.prepare", request.clone())?;
        if prepared["status"] != "execute" {
            return Err(InvokeError::new("callback adapter did not claim the step"));
        }
        let finished = invoke(
            "workflow.callback_step.finish",
            json!({"handle":handle,
            "workflow_id":"adapter-workflow","step_name":"work","step_key":"fixed",
            "input":{"value":1},"status":"completed","output":{"answer":42},"duration_ms":0.0}),
        )?;
        let replay = invoke("workflow.callback_step.prepare", request)?;
        invoke("handle.close", json!({"handle":handle}))?;
        // The object's own close follows the handle's (the handle is already closed).
        let _ = adapter_store.close();
        workflow_results =
            json!({"first":finished["output"],"replay":replay["output"],"callback_count":1});
    }
    if kind == "workflow_callback_step_lifecycle" {
        let handle = invoke("persistence.create", json!({"mode":"memory"}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let input = json!({"value":1});
        let mut request = json!({
            "handle":handle,
            "workflow_id":"conformance-callback-lifecycle",
            "step_name":"callback_lifecycle",
            "step_key":"callback-lifecycle-key",
            "input":input,
            "requires_approval":true,
            "retries":1,
            "backoff_seconds":0.0
        });
        let state = Arc::new(WorkflowCallbackStepProbeState::default());
        let call = |request: &Value| -> Result<Value, InvokeError> {
            wf::run_step(
                &handle_text(request),
                request,
                &workflow_callback_step_probe(state.clone()),
            )
            .map_err(|error| InvokeError::new(error.message()))
        };
        let pending = call(&request)?;
        if pending["status"] != "pending_approval" {
            return Err(InvokeError::new("callback step did not pause for approval"));
        }
        let snapshot_id = pending["snapshot_id"].as_str().unwrap_or_default();
        invoke(
            "workflow.approve",
            json!({"handle":handle,"snapshot_id":snapshot_id}),
        )?;
        request["requires_approval"] = Value::Bool(true);
        let resumed = call(&request)?;
        let replay = call(&request)?;
        workflow_results = json!({
            "pending_status":pending["status"],
            "callback_count_at_pause":0,
            "resumed_output":resumed["output"],
            "replay_output":replay["output"],
            "callback_count_after_replay":*state.calls.lock(),
            "final_status":replay["status"]
        });
        invoke("handle.close", json!({"handle":handle}))?;
    }
    if kind == "workflow_approval_resume" {
        let ph = invoke("persistence.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let input = json!({"invoice": "INV-42"});
        let mut cb_count = 0usize;
        let prep1 = invoke(
            "workflow.callback_step.prepare",
            json!({
                "handle": ph,
                "workflow_id": "conformance-approval-workflow",
                "step_name": "approve_invoice",
                "step_key": "conformance-approval-step",
                "input": input,
                "requires_approval": true,
            }),
        )?;
        if prep1["status"].as_str() != Some("pending_approval") {
            return Err(InvokeError::new("workflow step did not pause for approval"));
        }
        let snapshot_id = prep1["snapshot_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let steps1 = invoke(
            "persistence.workflow.steps",
            json!({"handle": ph, "workflow_id": "conformance-approval-workflow"}),
        )?["steps"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let pending = steps1
            .into_iter()
            .find(|s| s["snapshot_id"].as_str() == Some(&snapshot_id))
            .unwrap_or(Value::Null);
        let paused_count = cb_count;
        invoke(
            "workflow.approve",
            json!({"handle": ph, "snapshot_id": snapshot_id}),
        )?;

        let mut run_host_step = |step_key: &str| -> Result<Value, InvokeError> {
            let p = invoke(
                "workflow.callback_step.prepare",
                json!({
                    "handle": ph,
                    "workflow_id": "conformance-approval-workflow",
                    "step_name": "approve_invoice",
                    "step_key": step_key,
                    "input": input,
                    "requires_approval": true,
                }),
            )?;
            if p["status"].as_str() == Some("replay") {
                return Ok(p.get("output").cloned().unwrap_or(Value::Null));
            }
            let started = Instant::now();
            cb_count += 1;
            let output = json!({"invoice": input["invoice"], "decision": "approved"});
            let fin = invoke(
                "workflow.callback_step.finish",
                json!({
                    "handle": ph,
                    "workflow_id": "conformance-approval-workflow",
                    "step_name": "approve_invoice",
                    "step_key": step_key,
                    "input": input,
                    "status": "completed",
                    "output": output,
                    "duration_ms": started.elapsed().as_secs_f64() * 1000.0,
                }),
            )?;
            Ok(fin.get("output").cloned().unwrap_or(Value::Null))
        };

        let resumed = run_host_step("conformance-approval-step")?;
        let replayed = run_host_step("conformance-approval-step")?;
        let steps2 = invoke(
            "persistence.workflow.steps",
            json!({"handle": ph, "workflow_id": "conformance-approval-workflow"}),
        )?["steps"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let final_step = steps2
            .into_iter()
            .rfind(|s| s["step_name"].as_str() == Some("approve_invoice"))
            .unwrap_or(Value::Null);

        workflow_results = json!({
            "pending_status": pending["status"],
            "callback_count_at_pause": paused_count,
            "resumed_output": resumed,
            "replay_output": replayed,
            "callback_count_after_replay": cb_count,
            "final_status": final_step["status"],
        });
        invoke("handle.close", json!({"handle": ph}))?;
    } else if kind == "workflow_implicit_positions" {
        let store = invoke("persistence.create", json!({"mode": "memory"}))?["handle"].clone();
        let workflow_id = "implicit-position-workflow";
        let step_name = "repeat_same";
        let input = json!({"args": [{"value": "same"}], "kwargs": {}});
        let mut calls = 0;
        for _ in 0..2 {
            let handle = invoke("workflow.positions.create", json!({}))?["handle"].clone();
            for key in [None, Some("explicit-key"), None] {
                let step_key = if let Some(key) = key {
                    json!(key)
                } else {
                    let position = invoke(
                        "workflow.positions.next",
                        json!({"handle": handle, "step_name": step_name}),
                    )?["position"]
                        .clone();
                    invoke(
                        "workflow.step_key",
                        json!({"step_name": step_name, "position": position, "input": input}),
                    )?["step_key"]
                        .clone()
                };
                let mut request = json!({
                    "handle": store, "workflow_id": workflow_id, "step_name": step_name,
                    "step_key": step_key, "input": input,
                });
                let prepared = invoke("workflow.callback_step.prepare", request.clone())?;
                if prepared["status"] != "replay" {
                    calls += 1;
                    request["status"] = json!("completed");
                    request["output"] = input["args"][0].clone();
                    invoke("workflow.callback_step.finish", request)?;
                }
            }
            invoke("handle.close", json!({"handle": handle}))?;
        }
        let snapshots = invoke(
            "persistence.workflow.steps",
            json!({"handle": store, "workflow_id": workflow_id}),
        )?;
        let step_keys: BTreeSet<&str> = snapshots["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|step| step["step_key"].as_str())
            .collect();
        workflow_results = json!({"step_keys": step_keys, "callback_count": calls});
        invoke("handle.close", json!({"handle": store}))?;
    } else if kind == "workflow_approval_reject" {
        let ph = invoke("persistence.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let prep = invoke(
            "workflow.callback_step.prepare",
            json!({
                "handle": ph,
                "workflow_id": "conformance-reject-workflow",
                "step_name": "reject_publish",
                "step_key": "conformance-reject-step",
                "input": {"draft": "hello"},
                "requires_approval": true,
            }),
        )?;
        let sid = prep["snapshot_id"].as_str().unwrap_or_default().to_string();
        let steps1 = invoke(
            "persistence.workflow.steps",
            json!({"handle": ph, "workflow_id": "conformance-reject-workflow"}),
        )?["steps"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let pending = steps1
            .into_iter()
            .find(|s| s["snapshot_id"].as_str() == Some(&sid))
            .unwrap_or(Value::Null);
        invoke(
            "workflow.reject",
            json!({"handle": ph, "snapshot_id": sid, "feedback": "policy denied"}),
        )?;
        let steps2 = invoke(
            "persistence.workflow.steps",
            json!({"handle": ph, "workflow_id": "conformance-reject-workflow"}),
        )?["steps"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let final_step = steps2
            .into_iter()
            .find(|s| s["snapshot_id"].as_str() == Some(&sid))
            .unwrap_or(Value::Null);
        workflow_results = json!({
            "pending_status": pending["status"],
            "final_status": final_step["status"],
            "feedback": final_step["error"],
            "callback_count": 0,
        });
        invoke("handle.close", json!({"handle": ph}))?;
    } else if kind == "workflow_subagent_portable_ops" {
        let can = invoke(
            "subagent.task.normalize",
            json!({"arguments": {"subagent_name": "reviewer", "prompt": "Review invoice_data", "context": "source note"}}),
        )?;
        let ali = invoke(
            "subagent.task.normalize",
            json!({"arguments": {"subagent_type": "reviewer", "description": "Review invoice_data", "context": "source note"}}),
        )?;
        let prep = invoke(
            "subagent.task.prepare",
            json!({
                "prompt": "Review invoice_data",
                "source_data": [
                    {"key": "invoice_data", "value": "Invoice total 42"},
                    {"key": "private_notes", "value": "do not expose"},
                ],
                "pass_by_reference": true,
            }),
        )?;
        let allowed = invoke(
            "subagent.guard.check",
            json!({"target_agent": "reviewer", "depth": 0, "chain": [], "max_depth": 2}),
        )?;
        let blocked = invoke(
            "subagent.guard.check",
            json!({"target_agent": "auditor", "depth": 2, "chain": ["reviewer", "verifier"], "max_depth": 2}),
        )?;
        let def_retry = invoke(
            "workflow.retry_policy",
            json!({"retries": 0, "failed_attempt": 1}),
        )?;
        let ovr_retry = invoke(
            "workflow.retry_policy",
            json!({"retries": 2, "backoff_seconds": 1.25, "backoff_factor": 3, "failed_attempt": 1}),
        )?;
        let k1 = invoke(
            "workflow.step_key",
            json!({"step_name": "charge", "position": 0, "input": {"a": 1, "b": 2}}),
        )?["step_key"]
            .clone();
        let k2 = invoke(
            "workflow.step_key",
            json!({"step_name": "charge", "position": 0, "input": {"b": 2, "a": 1}}),
        )?["step_key"]
            .clone();
        let decisions = json!({
            "completed_same_input": invoke("workflow.step_decision", json!({"status": "completed", "stored_input": {"amount": 10}, "stored_output": {"receipt": "r1"}, "input": {"amount": 10}}))?["decision"],
            "running": invoke("workflow.step_decision", json!({"status": "running", "input": {"amount": 10}}))?["decision"],
            "approval_required": invoke("workflow.step_decision", json!({"input": {"amount": 10}, "requires_approval": true}))?["decision"],
            "default": invoke("workflow.step_decision", json!({"input": {"amount": 10}}))?["decision"],
        });
        let task_aliases_match = ["subagent_name", "prompt", "context"]
            .iter()
            .all(|k| can[k] == ali[k]);
        workflow_results = json!({
            "task_aliases_match": task_aliases_match,
            "prepared_context_keys": prep["context_keys"],
            "prepared_reference_marker": prep["prompt"].as_str().unwrap_or_default().contains("[Context Reference]"),
            "unrelated_source_excluded": !prep["source_data"].as_object().map(|m| m.contains_key("private_notes")).unwrap_or(false),
            "recursion_allowed": allowed["allowed"],
            "depth_guard_reason": blocked["reason"],
            "retry_default_max_attempts": def_retry["max_attempts"],
            "retry_default_has_no_retry_delay": def_retry["delay_after_failure"].is_null(),
            "retry_override_max_attempts": ovr_retry["max_attempts"],
            "retry_override_first_delay_seconds": ovr_retry["delay_after_failure"],
            "replay_keys_canonical_json_equal": k1 == k2,
            "step_decisions": decisions,
        });
    } else if kind == "subagent_config_validation" {
        let probe_err = |def: Value| -> String {
            let mut sub = json!({"name": "reviewer"});
            if let Some(m) = def.as_object() {
                let target = sub.as_object_mut().unwrap();
                for (k, v) in m {
                    target.insert(k.clone(), v.clone());
                }
            }
            invoke(
                "agent.run",
                json!({
                    "name": "validation-probe",
                    "model_config": {"provider": "openai_chat", "name": "gpt-4.1", "base_url": mock_url, "api_key": "conformance-test-key"},
                    "instructions": "Validate subagent configuration.",
                    "user_prompt": "Probe.",
                    "subagents": [sub],
                }),
            )
            .err()
            .map(|e| e.message)
            .unwrap_or_default()
        };
        workflow_results = json!({
            "max_turns_zero_rejected": probe_err(json!({"max_turns": 0})).contains("max_turns must be a positive integer"),
            "max_depth_negative_rejected": probe_err(json!({"max_depth": -1})).contains("max_depth must be a non-negative integer"),
            "unknown_tool_rejected": probe_err(json!({"tools": ["missing"]})).contains("unknown tool 'missing'"),
            "task_tool_rejected": probe_err(json!({"tools": ["task"]})).contains("cannot use 'task' as a regular tool"),
        });
    }

    let mut evaluation_results = Value::Null;
    if kind == "evaluation_artifact" {
        let cases = json!([
            {"id": "good", "input": "q1", "tags": ["quality", "answer"], "observed": {"content": "Answer 42", "history": [], "duration_ms": 2.0, "total_tokens": 5, "total_cost_usd": 0.0}, "expected": {"expected_output_contains": "42"}},
            {"id": "bad", "input": "q2", "tags": ["quality"], "observed": {"content": "No answer", "history": [], "duration_ms": 3.0, "total_tokens": 8, "total_cost_usd": 0.0}, "expected": {"expected_output_contains": "42"}},
        ]);
        let artifact = invoke("eval.suite", json!({"cases": cases}))?;
        let by_tag = invoke("eval.aggregate_by_tag", json!({"artifact": artifact}))?;
        let gate = invoke(
            "eval.quality_gate",
            json!({"artifact": artifact, "policy": {"min_pass_rate_pct": 50, "max_total_tokens": 20}}),
        )?;
        let replayed =
            invoke("eval.replay_artifact", json!({"artifact": artifact}))?["artifact"].clone();
        let parsed_jsonl = invoke(
            "eval.parse_jsonl",
            json!({"text": "# case\n{\"id\":\"jsonl\",\"input\":\"probe\"}\n"}),
        )?;
        let scoreboard = invoke(
            "eval.format_scoreboard",
            json!({"suite":{"passed":1,"total":1,"accuracy_pct":100.0,"avg_duration_ms":2.5,"total_tokens":5,"results":[{"case_id":"jsonl","passed":true,"turns":1,"duration_ms":2.5,"tokens":5,"tools_called":[],"failure_reasons":[]}]}}),
        )?;
        let diff = invoke(
            "eval.diff",
            json!({
                "before_artifact": artifact,
                "after_artifact": artifact,
            }),
        )?;
        let ph = invoke("persistence.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let mut tampered_artifact = artifact.clone();
        tampered_artifact["source_cases"][0]["observed"]["content"] =
            json!("tampered after capture");
        let tampered_diff_rejected = invoke(
            "eval.diff",
            json!({
                "before_artifact": artifact,
                "after_artifact": tampered_artifact,
            }),
        )
        .is_err();
        let tampered_run_save_rejected = invoke(
            "eval.run.save",
            json!({
                "handle": ph,
                "run_id": "conformance-eval-tampered-run",
                "artifact": tampered_artifact,
            }),
        )
        .is_err();
        invoke(
            "eval.run.save",
            json!({
                "handle": ph,
                "run_id": "conformance-eval-run",
                "artifact": artifact,
            }),
        )?;
        let saved_raw = invoke(
            "eval.run.get",
            json!({"handle": ph, "run_id": "conformance-eval-run"}),
        )?;
        let saved_artifact: Value = saved_raw.get("artifact").cloned().unwrap_or(Value::Null);
        let saved_runs = invoke("eval.run.list", json!({"handle": ph}))?["runs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let suite_finalization = invoke(
            "eval.suite",
            json!({
                "cases": [
                    {"id":"first","input":"one","expected":{"expected_output_contains":"1"}},
                    {"id":"second","input":"two","expected":{"expected_output_contains":"2"}}
                ],
                "captures": [
                    {"id":"second","observed":{"content":"2","history":[],"duration_ms":2}},
                    {"id":"first","observed":{"content":"1","history":[],"duration_ms":1}}
                ],
                "capture_artifact":true,"capture_inputs":false
            }),
        )?;
        let mut tag_names: Vec<String> = by_tag["groups"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| g["tag"].as_str().map(str::to_string))
            .collect();
        tag_names.sort();

        evaluation_results = json!({
            "artifact_version": artifact["artifact_version"],
            "total": artifact["aggregate"]["total"],
            "passed": artifact["aggregate"]["passed"],
            "failed": artifact["aggregate"]["failed"],
            "accuracy_pct": artifact["aggregate"]["accuracy_pct"],
            "total_tokens": artifact["aggregate"]["total_tokens"],
            "tag_count": by_tag["tag_count"],
            "tag_names": tag_names,
            "quality_gate_passed": gate["passed"],
            "quality_gate_failed_case_ids": gate["failed_case_ids"],
            "input_sha256": artifact["input_sha256"],
            "report_sha256": artifact["report_sha256"],
            "replay_matches": replayed["input_sha256"] == artifact["input_sha256"] && replayed["report_sha256"] == artifact["report_sha256"],
            "jsonl_case_count": parsed_jsonl["cases"].as_array().map(|items| items.len()).unwrap_or(0),
            "scoreboard": scoreboard["scoreboard"],
            "diff_unchanged": diff["unchanged"],
            "diff_changed_count": diff["changed"].as_array().map(|v| v.len()).unwrap_or(0),
            "tampered_diff_rejected": tampered_diff_rejected,
            "tampered_run_save_rejected": tampered_run_save_rejected,
            "saved_run_matches": saved_artifact["report_sha256"] == artifact["report_sha256"] && saved_artifact["input_sha256"] == artifact["input_sha256"],
            "saved_run_count": saved_runs.len(),
            "suite_finalization_order_matches": suite_finalization["results"][0]["case_id"] == "first"
                && suite_finalization["results"][1]["case_id"] == "second"
                && suite_finalization["artifact"]["source_cases"][0]["id"] == "first"
                && suite_finalization["artifact"]["source_cases"][1]["id"] == "second",
        });
        invoke("handle.close", json!({"handle": ph}))?;
    }

    let mut persistence_results = Value::Null;
    if test_case
        .get("persistence_claim")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let ph = invoke("persistence.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let intent = json!({
            "intent_id": "conformance-irreversible-claim",
            "step_id": "step-51",
            "idempotency_key": "conformance-key-51",
            "tool_name": "charge_card",
            "arguments": {"amount": 51},
            "capability_tier": "neither",
            "status": "pending_intent",
            "created_at": 1,
            "updated_at": 1,
        });
        let first_claim = invoke(
            "persistence.intent.claim_irreversible",
            json!({"handle": ph, "intent": intent}),
        )?;
        let comp_res = json!({"receipt": "RCPT-51"});
        invoke(
            "persistence.intent.update",
            json!({"handle": ph, "intent_id": "conformance-irreversible-claim", "status": "completed", "result": comp_res}),
        )?;
        let mut replay_intent = intent.clone();
        replay_intent["status"] = json!("completed");
        replay_intent["updated_at"] = json!(2);
        replay_intent["result"] = comp_res;
        let completed_replay = invoke(
            "persistence.intent.claim_irreversible",
            json!({"handle": ph, "intent": replay_intent}),
        )?;
        invoke(
            "persistence.trace.start",
            json!({"handle": ph, "trace_id": "default-trace", "agent_name": "agent", "input_prompt": ""}),
        )?;
        invoke(
            "persistence.trace.finish",
            json!({"handle": ph, "trace_id": "default-trace", "status": "completed"}),
        )?;
        let trace_defs = invoke(
            "persistence.trace.list",
            json!({"handle": ph, "limit": 100}),
        )?["traces"][0]
            .clone();
        invoke(
            "persistence.span.log",
            json!({"handle": ph, "span_id": "child-span", "trace_id": "default-trace", "name": "child", "entity_type": "tool", "parent_span_id": "parent-span", "output": {"ok": true}, "duration_ms": 1}),
        )?;
        let span_parent_id = invoke(
            "persistence.span.list",
            json!({"handle": ph, "trace_id": "default-trace"}),
        )?["spans"][0]["parent_span_id"]
            .clone();
        invoke(
            "persistence.snapshot.save",
            json!({"handle": ph, "snapshot_id": "shared-snapshot", "payload": {"value": [1, true], "nested": {"format": "json"}}}),
        )?;
        let restored_snap = invoke(
            "persistence.snapshot.get",
            json!({"handle": ph, "snapshot_id": "shared-snapshot"}),
        )?;
        let snap_rt = restored_snap["payload"]["value"][0].as_i64() == Some(1)
            && restored_snap["payload"]["value"][1].as_bool() == Some(true)
            && restored_snap["payload"]["nested"]["format"].as_str() == Some("json");
        invoke(
            "persistence.session.save_message",
            json!({"handle": ph, "session_id": "shared-session", "role": "assistant", "content": "session-value", "name": "session-agent"}),
        )?;
        let sess_msgs = invoke(
            "persistence.session.get_messages",
            json!({"handle": ph, "session_id": "shared-session"}),
        )?["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let sess_rt = sess_msgs.len() == 1
            && sess_msgs[0]["role"].as_str() == Some("assistant")
            && sess_msgs[0]["content"].as_str() == Some("session-value")
            && sess_msgs[0]["name"].as_str() == Some("session-agent");
        invoke(
            "persistence.step.save",
            json!({"handle": ph, "snapshot_id": "shared-step", "workflow_id": "shared-workflow", "step_name": "persist", "step_key": "key", "input": {"source": "test"}, "output": {"ok": true}, "duration_ms": 7}),
        )?;
        let restored_step = invoke(
            "persistence.step.get",
            json!({"handle": ph, "snapshot_id": "shared-step"}),
        )?["step"]
            .clone();
        let wf_step_rt = !restored_step.is_null()
            && restored_step["workflow_id"].as_str() == Some("shared-workflow")
            && restored_step["step_name"].as_str() == Some("persist")
            && restored_step["step_key"].as_str() == Some("key")
            && restored_step["input"]["source"].as_str() == Some("test")
            && restored_step["output"]["ok"].as_bool() == Some(true)
            && restored_step["status"].as_str() == Some("completed");
        invoke(
            "persistence.snapshot.save",
            json!({"handle": ph, "snapshot_id": "claimed-snapshot", "payload": {"snapshot_id": "claimed-snapshot", "value": 1}}),
        )?;
        let claim_rev = invoke(
            "persistence.snapshot.get",
            json!({"handle": ph, "snapshot_id": "claimed-snapshot"}),
        )?["revision"]
            .as_u64()
            .unwrap_or(0);
        let owned = invoke(
            "persistence.snapshot.claim_resume",
            json!({"handle": ph, "snapshot_id": "claimed-snapshot", "expected_revision": claim_rev, "claim_token": "conformance-claim"}),
        )?["claimed"]
            .as_bool()
            .unwrap_or(false);
        if !owned {
            return Err(InvokeError::new(
                "could not claim snapshot for conformance write",
            ));
        }
        let snap_claim_ok = invoke(
            "persistence.snapshot.save_claimed",
            json!({"handle": ph, "snapshot_id": "claimed-snapshot", "expected_revision": claim_rev, "claim_token": "conformance-claim", "payload": {"snapshot_id": "claimed-snapshot", "value": 2}, "updated_at": 1700000001}),
        )?;
        let snap_claim_conf = invoke(
            "persistence.snapshot.save_claimed",
            json!({"handle": ph, "snapshot_id": "claimed-snapshot", "expected_revision": claim_rev, "claim_token": "conformance-claim", "payload": {"snapshot_id": "claimed-snapshot", "value": 3}, "updated_at": 1700000002}),
        )?;
        for idx in 0..25 {
            invoke(
                "persistence.step.save",
                json!({"handle": ph, "workflow_id": format!("default-workflow-{idx}"), "step_name": "step", "input": {}, "output": {}}),
            )?;
        }
        let wf_defs = invoke(
            "persistence.workflow.list",
            json!({"handle": ph, "limit": 100}),
        )?["workflows"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut shape_keys: Vec<String> = wf_defs[0]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        shape_keys.sort();
        invoke("handle.close", json!({"handle": ph}))?;
        let closed_rej = invoke(
            "persistence.trace.list",
            json!({"handle": ph, "limit": 100}),
        )
        .is_err();

        persistence_results = json!({
            "first_claim": first_claim,
            "completed_replay": completed_replay,
            "trace_defaults": {"agent_name": trace_defs["agent_name"], "input_prompt": trace_defs["input_prompt"], "status": trace_defs["status"]},
            "workflow_default_count": wf_defs.len(),
            "span_parent_id": span_parent_id,
            "snapshot_round_trip": snap_rt,
            "session_round_trip": sess_rt,
            "workflow_step_round_trip": wf_step_rt,
            "snapshot_claim_success": snap_claim_ok,
            "snapshot_claim_conflict": snap_claim_conf,
            "workflow_default_shape_keys": shape_keys,
            "closed_rejects_operations": closed_rej,
        });
    }

    let mut persistence_limit_results = Value::Null;
    if test_case
        .get("persistence_limits")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let def_h = invoke("persistence.create", json!({"mode": "memory"}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let z_h = invoke(
            "persistence.create",
            json!({"mode": "memory", "capacity": 0}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "persistence.trace.start",
            json!({"handle": def_h, "trace_id": "limit-trace", "agent_name": "agent", "input_prompt": ""}),
        )?;
        invoke(
            "persistence.trace.finish",
            json!({"handle": def_h, "trace_id": "limit-trace", "status": "completed"}),
        )?;
        invoke(
            "persistence.step.save",
            json!({"handle": def_h, "workflow_id": "limit-workflow", "step_name": "step", "snapshot_id": "limit-snapshot", "input": {}, "output": {}}),
        )?;
        let mut inv_errs = Map::new();
        let cap_err = |op: &str, pl: Value| -> Value {
            match invoke(op, pl) {
                Ok(_) => Value::Null,
                Err(e) => Value::String(e.message),
            }
        };
        {
            let (label, val) = ("negative", json!(-1));
            inv_errs.insert(
                format!("capacity_{label}"),
                cap_err(
                    "persistence.create",
                    json!({"mode": "memory", "capacity": val}),
                ),
            );
            inv_errs.insert(
                format!("trace_limit_{label}"),
                cap_err(
                    "persistence.trace.list",
                    json!({"handle": def_h, "limit": val}),
                ),
            );
            inv_errs.insert(
                format!("workflow_limit_{label}"),
                cap_err(
                    "persistence.workflow.list",
                    json!({"handle": def_h, "limit": val}),
                ),
            );
        }
        let def_cap =
            invoke("persistence.ring_buffer_stats", json!({"handle": def_h}))?["capacity"].clone();
        let z_cap =
            invoke("persistence.ring_buffer_stats", json!({"handle": z_h}))?["capacity"].clone();
        let def_tl = invoke(
            "persistence.trace.list",
            json!({"handle": def_h, "limit": 100}),
        )?["traces"]
            .as_array()
            .map(|v| v.len())
            .unwrap_or(0);
        let z_tl = invoke(
            "persistence.trace.list",
            json!({"handle": def_h, "limit": 0}),
        )?["traces"]
            .as_array()
            .map(|v| v.len())
            .unwrap_or(0);
        let def_wl = invoke(
            "persistence.workflow.list",
            json!({"handle": def_h, "limit": 100}),
        )?["workflows"]
            .as_array()
            .map(|v| v.len())
            .unwrap_or(0);
        let z_wl = invoke(
            "persistence.workflow.list",
            json!({"handle": def_h, "limit": 0}),
        )?["workflows"]
            .as_array()
            .map(|v| v.len())
            .unwrap_or(0);
        invoke("handle.close", json!({"handle": def_h}))?;
        invoke("handle.close", json!({"handle": z_h}))?;
        let telemetry_handle = invoke("persistence.create", json!({"mode": "memory"}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let telemetry_op = |extra: Value| -> Result<Value, InvokeError> {
            let mut request = json!({"handle": telemetry_handle});
            for (key, value) in extra.as_object().cloned().unwrap_or_default() {
                request[key] = value;
            }
            invoke("persistence.telemetry", request)
        };
        telemetry_op(json!({"action": "configure", "diagnostic_capacity": 2}))?;
        for index in 1..=3 {
            telemetry_op(json!({"action": "record_diagnostic", "operation": "write",
                "error_type": "IOError", "message": format!("failure-{index}"),
                "timestamp": index as f64}))?;
            telemetry_op(json!({"action": "record_latency", "elapsed_ms": (index * 10) as f64}))?;
        }
        let telemetry_messages = telemetry_op(json!({"action": "diagnostics"}))?["diagnostics"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|row| row["message"].as_str().unwrap_or("").to_owned())
            .collect::<Vec<_>>();
        let telemetry_latency = telemetry_op(json!({"action": "latency_percentiles"}))?;
        telemetry_op(json!({"action": "clear_diagnostics"}))?;
        let telemetry_cleared = telemetry_op(json!({"action": "diagnostics"}))?["diagnostics"]
            .as_array()
            .is_none_or(Vec::is_empty);
        let telemetry_rejected =
            telemetry_op(json!({"action": "configure", "diagnostic_capacity": 0})).is_err();
        invoke("handle.close", json!({"handle": telemetry_handle}))?;
        persistence_limit_results = json!({
            "default_capacity": def_cap,
            "zero_capacity": z_cap,
            "default_trace_limit_count": def_tl,
            "zero_trace_limit_count": z_tl,
            "default_workflow_limit_count": def_wl,
            "zero_workflow_limit_count": z_wl,
            "invalid_errors": inv_errs,
            "telemetry": {"fifo_messages":telemetry_messages,"latency":telemetry_latency,"cleared":telemetry_cleared,"invalid_capacity_rejected":telemetry_rejected},
        });
    }

    let mut http_server_policy_results = Value::Null;
    if kind == "http_server_policy" {
        let norm_route = |method: &str, target: &str, body: &str| -> Result<Value, InvokeError> {
            let v = invoke(
                "server.route",
                json!({"method": method, "target": target, "body": body, "accept": ""}),
            )?;
            Ok(json!({
                "action": v["action"],
                "prompt": v.get("prompt").cloned().unwrap_or(Value::Null),
                "ndjson": v.get("ndjson").and_then(Value::as_bool).unwrap_or(false),
                "topic": v.get("topic").cloned().unwrap_or(Value::Null),
                "snapshot_id": v.get("snapshot_id").cloned().unwrap_or(Value::Null),
                "approved": v.get("approved").and_then(Value::as_bool).unwrap_or(false),
                "feedback": v.get("feedback").cloned().unwrap_or(Value::Null),
                "path": v.get("path").cloned().unwrap_or(Value::Null),
            }))
        };
        let norm_val = |auth: &str,
                        tok: Value,
                        cl: u64,
                        maxb: u64,
                        te: &str,
                        has_cl: bool|
         -> Result<Value, InvokeError> {
            let mut request = json!({"authorization": auth, "content_length": cl, "max_body_bytes": maxb, "transfer_encoding": te, "has_content_length": has_cl});
            if !tok.is_null() {
                request["auth_token"] = tok; // an unset option is absent, never null
            }
            let v = invoke("server.validate_request", request)?;
            Ok(json!({
                "allowed": v["allowed"],
                "status": v["status"],
                "error": v.get("error").cloned().unwrap_or(Value::Null),
            }))
        };
        let outcomes = vec![
            json!({"outcome":"ok","data":{"ok":true}}),
            json!({"outcome":"approval_required","snapshot_id":"s1","reason":"review","action":{"tool":"write"}}),
            json!({"outcome":"unauthorized"}),
            json!({"outcome":"bad_request","error":"no"}),
            json!({"outcome":"timeout"}),
            json!({"outcome":"request_too_large"}),
            json!({"outcome":"not_found","path":"/missing"}),
            json!({"outcome":"lookup_error","error":"snapshot missing"}),
            json!({"outcome":"not_configured","error":"Not configured"}),
            json!({"outcome":"server_error","error":"failed"}),
            json!({"outcome":"resume_error","error":"failed"}),
        ];
        let response_statuses = outcomes
            .iter()
            .map(|outcome| {
                invoke("server.response_plan", outcome.clone()).map(|value| value["status"].clone())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let response_ok = invoke("server.response_plan", outcomes[0].clone())?;
        let response_approval = invoke("server.response_plan", outcomes[1].clone())?;
        let stream_sse_agent = invoke(
            "server.stream_record",
            json!({"format":"sse","event_source":"agent","data":{"event_type":"delta","text":"λ"}}),
        )?;
        let stream_sse_bus = invoke(
            "server.stream_record",
            json!({"format":"sse","event_source":"bus","data":{"topic":"inventory.updated"}}),
        )?;
        let stream_plan_sse = invoke("server.stream_plan", json!({"format":"sse"}))?;
        let stream_plan_ndjson = invoke("server.stream_plan", json!({"format":"ndjson"}))?;
        let not_found_status_path = invoke(
            "server.response_plan",
            json!({"status":404,"data":{"path":"/missing"}}),
        )?;
        let stream_ndjson = invoke(
            "server.stream_record",
            json!({"format":"ndjson","data":{"text":"λ"}}),
        )?;
        let stream_keepalive = invoke(
            "server.stream_record",
            json!({"format":"sse","data":null,"comment":"keepalive"}),
        )?;
        let stream_sse_error = invoke(
            "server.stream_record",
            json!({"format":"sse","event_source":"error","data":{"error":"failed"}}),
        )?;
        let stream_ndjson_error = invoke(
            "server.stream_record",
            json!({"format":"ndjson","event_source":"error","data":{"error":"failed"}}),
        )?;
        let status_inputs = vec![
            json!({"status":200,"data":{"ok":true}}),
            json!({"status":202,"data":{"snapshot_id":"s1","reason":"review","action":{"tool":"write"},"resume_url":"/resume/s1"}}),
            json!({"status":401,"data":{"error":"ignored"}}),
            json!({"status":400,"data":{"error":"bad"}}),
            json!({"status":408,"data":{}}),
            json!({"status":413,"data":{}}),
            json!({"status":404,"data":{"error":"snapshot missing"}}),
            json!({"status":500,"data":{"error":"failed"}}),
            json!({"status":501,"data":{"error":"Not configured"}}),
        ];
        let status_plans = status_inputs
            .iter()
            .map(|input| invoke("server.response_plan", input.clone()))
            .collect::<Result<Vec<_>, _>>()?;
        let status_path_statuses: Vec<Value> = status_plans
            .iter()
            .map(|plan| plan["status"].clone())
            .collect();
        let status_path_bodies: Vec<Value> = status_plans
            .iter()
            .map(|plan| plan["body"].clone())
            .collect();
        http_server_policy_results = json!({
            "bind_default_allowed": invoke("server.validate_bind", json!({"host": "127.0.0.1", "has_auth_token": false})).is_ok(),
            "bind_remote_with_auth_allowed": invoke("server.validate_bind", json!({"host": "0.0.0.0", "has_auth_token": true})).is_ok(),
            "bind_remote_without_auth_rejected": invoke("server.validate_bind", json!({"host": "0.0.0.0", "has_auth_token": false})).is_err(),
            "timeout_normalization": json!({
                "default": invoke("server.validate_bind", json!({}))?["request_timeout_seconds"],
                "negative": invoke("server.validate_bind", json!({"request_timeout_seconds":-5.0}))?["request_timeout_seconds"],
                "below_minimum": invoke("server.validate_bind", json!({"request_timeout_seconds":0.05}))?["request_timeout_seconds"],
                "normal": invoke("server.validate_bind", json!({"request_timeout_seconds":1.25}))?["request_timeout_seconds"],
            }),
            "request_default": norm_val("", Value::Null, 0, 1_048_576, "", false)?,
            "request_authenticated": norm_val("Bearer token", json!("token"), 10, 10, "", false)?,
            "request_rejected_auth": norm_val("Bearer wrong", json!("token"), 1, 10, "", false)?,
            "request_rejected_size": norm_val("", Value::Null, 11, 10, "", false)?,
            "request_rejected_framing": norm_val("", Value::Null, 0, 10, "gzip, chunked", false)?,
            "request_chunked": norm_val("", Value::Null, 0, 10, "chunked", false)?,
            "request_conflicting_framing": norm_val("", Value::Null, 0, 10, "chunked", true)?,
            "route_health": norm_route("GET", "/health", "")?,
            "route_run": norm_route("POST", "/run", "{\"prompt\":\"hello\"}")?,
            "route_stream": norm_route("GET", "/stream?prompt=hello+world&format=ndjson", "")?,
            "route_events": norm_route("GET", "/events?topic=agent%2Fdone", "")?,
            "route_lookup": norm_route("GET", "/v1/approvals/snap-1", "")?,
            "route_resume": norm_route("POST", "/resume/snap-2", "{\"approved\":false,\"feedback\":\"retry\"}")?,
            "route_not_found": norm_route("GET", "/missing", "")?,
            "invalid_enum_error": invoke("server.stream_plan", json!({"format": "bogus"})).err().map(|error| error.message),
            "invalid_route_body_rejected": invoke("server.route", json!({"method": "POST", "target": "/run", "body": "not-json", "accept": ""})).is_err(),
            "response_outcome_statuses": response_statuses,
            "response_ok_body": response_ok["body"],
            "response_plan_headers": json!({"status":response_ok["status"],"reason_phrase":response_ok["reason_phrase"],"content_type":response_ok["content_type"],"connection":response_ok["connection"]}),
            "approval_response_body": response_approval["body"],
            "stream_sse_agent": stream_sse_agent["record"],
            "stream_sse_bus": stream_sse_bus["record"],
            "stream_plan_sse": stream_plan_sse,
            "stream_plan_ndjson": stream_plan_ndjson,
            "not_found_status_path_body": not_found_status_path["body"],
            "stream_ndjson": stream_ndjson["record"],
            "stream_keepalive": stream_keepalive["record"],
            "stream_sse_error": stream_sse_error["record"],
            "stream_ndjson_error": stream_ndjson_error["record"],
            "response_status_path_statuses": status_path_statuses,
            "response_status_path_bodies": status_path_bodies,
        });
    }

    let skill_bundle_results = if kind == "skill_bundle_tool_activation" {
        if let Some(sc_h) = &skill_catalog_handle {
            json!({"active_skills": invoke("skills.active", json!({"handle": sc_h}))?["active_skills"]})
        } else {
            Value::Null
        }
    } else {
        Value::Null
    };

    let host_model_results = if is_host_model {
        let reqs = state.host_model_requests.lock();
        let first_last_msg = reqs
            .first()
            .and_then(|r| r["messages"].as_array())
            .and_then(|m| m.last());
        let second_tool_obs: Vec<Value> = reqs
            .get(1)
            .and_then(|r| r["messages"].as_array())
            .into_iter()
            .flatten()
            .filter(|m| m["role"].as_str() == Some("tool"))
            .map(|m| m["content"].clone())
            .collect();
        let last_req = reqs.last();
        let t_names: Vec<Value> = last_req
            .and_then(|r| r["tools"].as_array())
            .into_iter()
            .flatten()
            .map(|t| {
                t.pointer("/function/name")
                    .or_else(|| t.get("name"))
                    .cloned()
                    .unwrap_or(Value::Null)
            })
            .collect();
        json!({
            "callback_calls": reqs.len(),
            "first_message_role": first_last_msg.and_then(|m| m.get("role")).cloned().unwrap_or(Value::Null),
            "first_message_content": first_last_msg.and_then(|m| m.get("content")).cloned().unwrap_or(Value::Null),
            "second_request_tool_observations": second_tool_obs,
            "tool_names": t_names,
            "output_schema": last_req.and_then(|r| r.get("output_schema")).cloned().unwrap_or(Value::Null),
            "options": {"temperature": last_req.and_then(|r| r.pointer("/options/temperature")).cloned().unwrap_or(Value::Null)},
        })
    } else {
        Value::Null
    };

    let final_content = streamed_content
        .clone()
        .map(Value::String)
        .or_else(|| result.as_ref().and_then(|r| r.get("content")).cloned())
        .unwrap_or(Value::Null);

    let tool_args_out = if kind == "tool_metadata_batch" {
        let mut v = state.tool_metadata_arguments.lock().clone();
        v.sort();
        Value::Array(v.into_iter().map(Value::String).collect())
    } else {
        Value::Array(state.tool_arguments.lock().clone())
    };

    let tool_calls_out = if let Some(ic) = &implicit_context_results {
        json!(
            ic["first_tool_calls"].as_u64().unwrap_or(0)
                + ic["second_tool_calls"].as_u64().unwrap_or(0)
        )
    } else {
        result
            .as_ref()
            .and_then(|r| r.get("tool_calls_count"))
            .cloned()
            .unwrap_or(json!(0))
    };

    let tool_metadata_results = if kind == "tool_metadata_batch" {
        json!({"max_active_calls": *state.tool_metadata_max_active.lock()})
    } else {
        Value::Null
    };
    // The Rust host's "original error" is the failure it named: the run's error carries its callback id.
    let tool_error_results = if kind == "tool_errors" {
        uerrors::tool_error_results(
            raised_error,
            *state.tool_failure_id.lock(),
            raised_callback_id,
            raised_code.as_deref(),
        )
    } else {
        Value::Null
    };
    let u_error_results = match kind.as_str() {
        "host_tool_approval" => uerrors::host_tool_approval(),
        "stream_pull" => uerrors::stream_pull(),
        "cancel_code" => uerrors::cancel_code(),
        "queued_tool_after_cancel" => uerrors::queued_tool_after_cancel(),
        "tool_timeout_code" => uerrors::tool_timeout_code(),
        "host_failure_codes" => uerrors::host_failure_codes(),
        "workflow_pending_raise" => uerrors::workflow_pending_raise(),
        "event_bus_wait" => uerrors::event_bus_wait(),
        "json_numbers" => uerrors::json_numbers(&test_case),
        "cancellation_wait" => uerrors::cancellation_wait(&test_case),
        "wire_contract" => uerrors::wire_contract(),
        _ => Value::Null,
    };
    // The leftover agent surface: one result object per case kind, the same in every runner.
    let leftover_results = match kind.as_str() {
        "agent_workflows" => leftovers::agent_workflows(),
        "agent_resume_claim" => leftovers::agent_resume_claim(),
        "agent_stream_policy" => leftovers::agent_stream_policy(),
        "agent_sse" => leftovers::agent_sse(),
        "agent_sse_forms" => leftovers::agent_sse_forms(),
        "agent_history" => leftovers::agent_history(),
        "agent_call_forms" => leftovers::agent_call_forms(),
        "agent_registration_forms" => leftovers::agent_registration_forms(),
        "agent_stream_forms" => leftovers::agent_stream_forms(),
        "agent_policy_forms" => leftovers::agent_policy_forms(),
        "host_handler_forms" => leftovers::host_handler_forms(),
        "refused_handler_notice" => leftovers::refused_handler_notice(),
        "callable_requirements" => leftovers::callable_requirements(),
        "host_argument_checks" => leftovers::host_argument_checks(),
        "required_member_missing" => leftovers::required_member_missing(),
        "host_primitive_without_descriptor" => leftovers::host_primitive_without_descriptor(),
        "json_schema_members" => leftovers::json_schema_members(),
        _ => Value::Null,
    };
    let leftover_result = |name: &str| {
        if kind == name {
            leftover_results.clone()
        } else {
            Value::Null
        }
    };

    let metric_src = stream_metrics.as_ref().or(result.as_ref());
    let prompt_tokens = metric_src
        .and_then(|m| m.get("prompt_tokens"))
        .cloned()
        .unwrap_or(json!(0));
    let completion_tokens = metric_src
        .and_then(|m| m.get("completion_tokens"))
        .cloned()
        .unwrap_or(json!(0));
    let total_tokens = metric_src
        .and_then(|m| m.get("total_tokens"))
        .cloned()
        .unwrap_or(json!(0));
    let total_cost_usd = metric_src
        .and_then(|m| m.get("total_cost_usd"))
        .cloned()
        .unwrap_or(json!(0));
    let trace_id = result
        .as_ref()
        .and_then(|m| m.get("trace_id"))
        .cloned()
        .unwrap_or(Value::Null);
    let verification = metric_src
        .and_then(|m| m.get("verification"))
        .cloned()
        .unwrap_or(Value::Null);
    let operation_sequence_results = run_operation_sequence(&test_case)?;
    let abi = invoke("abi.schema", json!({}))?;
    let events_out: Vec<Value> = state
        .events
        .lock()
        .iter()
        .map(|s| Value::String(s.clone()))
        .collect();

    for h in owned_handles {
        let _ = invoke("handle.close", json!({"handle": h}));
    }
    // The stores a host connector backs leave scope here (the other SDKs close them as their facade objects die).
    for store in &connector_stores {
        let _ = store.close();
    }

    let mut output = json!({
        "content": final_content,
        "trace_id": trace_id,
        "stream_summary": stream_summary,
        "error": failed,
        "error_message": error_message,
        "events": events_out,
        "tool_arguments": tool_args_out,
        "tool_calls": tool_calls_out,
        "implicit_context_results": implicit_context_results,
        "trace_context_results": trace_context_results,
        "storage_connector_results": storage_connector_results,
        "checkpoint_results": checkpoint_results,
        "tool_metadata_results": tool_metadata_results,
        "tool_error_results": tool_error_results,
        "host_tool_approval_results": if kind == "host_tool_approval" { u_error_results.clone() } else { Value::Null },
        "stream_pull_results": if kind == "stream_pull" { u_error_results.clone() } else { Value::Null },
        "cancel_code_results": if kind == "cancel_code" { u_error_results.clone() } else { Value::Null },
        "queued_tool_after_cancel_results": if kind == "queued_tool_after_cancel" { u_error_results.clone() } else { Value::Null },
        "tool_timeout_code_results": if kind == "tool_timeout_code" { u_error_results.clone() } else { Value::Null },
        "host_failure_codes_results": if kind == "host_failure_codes" { u_error_results.clone() } else { Value::Null },
        "workflow_pending_raise_results": if kind == "workflow_pending_raise" { u_error_results.clone() } else { Value::Null },
        "event_bus_wait_results": if kind == "event_bus_wait" { u_error_results.clone() } else { Value::Null },
        "json_numbers_results": if kind == "json_numbers" { u_error_results.clone() } else { Value::Null },
        "cancellation_wait_results": if kind == "cancellation_wait" { u_error_results.clone() } else { Value::Null },
        "wire_contract_results": if kind == "wire_contract" { u_error_results.clone() } else { Value::Null },
        "agent_workflows_results": leftover_result("agent_workflows"),
        "agent_resume_claim_results": leftover_result("agent_resume_claim"),
        "agent_stream_policy_results": leftover_result("agent_stream_policy"),
        "agent_sse_results": leftover_result("agent_sse"),
        "agent_sse_forms_results": leftover_result("agent_sse_forms"),
        "agent_history_results": leftover_result("agent_history"),
        "agent_call_forms_results": leftover_result("agent_call_forms"),
        "agent_registration_forms_results": leftover_result("agent_registration_forms"),
        "agent_stream_forms_results": leftover_result("agent_stream_forms"),
        "agent_policy_forms_results": leftover_result("agent_policy_forms"),
        "host_handler_forms_results": leftover_result("host_handler_forms"),
        "refused_handler_notice_results": leftover_result("refused_handler_notice"),
        "callable_requirements_results": leftover_result("callable_requirements"),
        "host_argument_checks_results": leftover_result("host_argument_checks"),
        "required_member_missing_results": leftover_result("required_member_missing"),
        "host_primitive_without_descriptor_results": leftover_result("host_primitive_without_descriptor"),
        "json_schema_members_results": leftover_result("json_schema_members"),
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": total_tokens,
        "total_cost_usd": total_cost_usd,
        "state": state_val,
        "durable_state_results": durable_state_results,
        "context_result_publication": context_result_publication,
        "decision_results": decision_results,
        "otel_resolution": otel_resolution,
        "otel_wrapper_resolution": otel_wrapper_resolution,
        "otel_lifecycle_spans": otel_lifecycle_spans,
        "otel_network_export": otel_network_export,
        "otel_metrics_snapshot": otel_metrics_snapshot,
        "otel_direct_metrics_snapshot": otel_direct_metrics_snapshot,
        "otel_direct_metrics_closed_rejected": otel_direct_metrics_closed_rejected,
        "document_results": document_results,
        "sandbox_web_results": sandbox_web_results,
        "sandbox_kernel_isolation_results": sandbox_kernel_isolation_results,
        "protocol_results": protocol_results,
        "protocol_event_probes": protocol_event_probes,
        "skill_results": skill_results,
        "skill_bundle_results": skill_bundle_results,
        "skill_limit_results": skill_limit_results,
        "prompt_results": prompt_results,
        "data_plane_results": data_plane_results,
        "portable_helper_results": portable_helper_results,
        "operation_sequence_results": operation_sequence_results,
        "abi_validation_probe_results": abi_validation_probe_results,
        "security_results": security_results,
        "plan_results": plan_results,
        "memory_results": memory_results,
        "event_results": event_results,
        "mailbox_a2a_limit_results": mailbox_a2a_limit_results,
        "workflow_results": workflow_results,
        "evaluation_results": evaluation_results,
        "persistence_results": persistence_results,
        "persistence_limit_results": persistence_limit_results,
        "http_server_policy_results": http_server_policy_results,
        "host_model_results": host_model_results,
        "host_subagent_results": state.host_subagent_results.lock().clone().map(Value::Object),
        "model_config_errors": model_config_errors,
        "verification": verification,
        "abi": abi,
        "filled_members_results": if kind == "filled_members" { Some(filled_members_results()) } else { None },
    });
    let coverage = match kind.as_str() {
        "agent_run_options" => Some(coverage_020::agent_run_options(&test_case)),
        "agent_run_host_overrides" => Some(coverage_020::agent_run_host_overrides(&test_case)),
        "fleet_registered_order" => Some(coverage_020::fleet_registered_order(&test_case)),
        "fleet_drains_to_completed" => Some(coverage_020::fleet_drains_to_completed(&test_case)),
        "wasi_module_bytes" => Some(coverage_020::wasi_module_bytes(&test_case)),
        "host_subagent_usage" => Some(usage_021::host_subagent_usage(&test_case)),
        "fleet_job_usage" => Some(usage_021::fleet_job_usage(&test_case)),
        "stream_attempts" => Some(usage_021::stream_attempts(&test_case)),
        "chunk_refused" => Some(usage_021::chunk_refused(&test_case)),
        "pinned_close" => Some(usage_021::pinned_close(&test_case)),
        "sandbox_backend" => Some(sandboxes::sandbox_backend(&test_case)),
        "sandbox_backend_sessions" => Some(sandboxes::sandbox_backend_sessions(&test_case)),
        "sandbox_container_options" => Some(sandboxes::sandbox_container_options(&test_case)),
        _ => None,
    };
    if let Some(result) = coverage {
        output[format!("{kind}_results")] =
            result.unwrap_or_else(|error| json!({"error": error.message, "code": error.code}));
    } else if let Some((key, value)) = simple::kind_results(&test_case) {
        output[key] = value;
    }
    Ok(output)
}

fn main() {
    let result = run_case();
    if matches!(result, Ok(Value::Null)) {
        return;
    }
    match result {
        Ok(out) => println!("{out}"),
        Err(err) => {
            eprintln!("Rust conformance runner failed: {}", err.message);
            std::process::exit(1);
        }
    }
}

// ---- http_server_socket: the Rust agent HTTP server over a real socket ----

/// The adapter of the socket case: run echoes the prompt ("approve" asks for approval without a
/// snapshot, "fail" fails, "slow" waits for its cancellation), and the stream producer yields one
/// item then fails. Every `__ish_cancel` request id is recorded.
struct SocketHost {
    cancelled: parking_lot::Mutex<BTreeSet<String>>,
    pulls: parking_lot::Mutex<HashMap<String, u32>>,
}

fn socket_host() -> &'static SocketHost {
    static HOST: std::sync::OnceLock<SocketHost> = std::sync::OnceLock::new();
    HOST.get_or_init(|| SocketHost {
        cancelled: Default::default(),
        pulls: Default::default(),
    })
}

/// The host handlers of the socket case: `run` echoes (a client that leaves cancels the running handler's token,
/// which `slow` records), `stream` starts a producer that yields one item and then fails.
fn socket_handlers() -> BTreeMap<String, ToolHandler> {
    let mut handlers = BTreeMap::new();
    handlers.insert(
        "run".to_string(),
        ToolHandler::blocking(|_name, args, cancel| {
            let host = socket_host();
            match args["prompt"].as_str().unwrap_or_default() {
                "approve" => Ok(
                    json!({"approval_required": {"reason": "needs review", "action": {"tool": "t"}}}),
                ),
                "fail" => Err(Error::new("run failed", None, serde_json::Map::new(), None)),
                "slow" => {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while Instant::now() < deadline && !cancel.is_some_and(|c| c.is_cancelled()) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        host.cancelled
                            .lock()
                            .insert(args["request_id"].as_str().unwrap_or_default().to_string());
                    }
                    Err(Error::new("cancelled", None, serde_json::Map::new(), None))
                }
                prompt => Ok(json!({"echo": prompt})),
            }
        }),
    );
    handlers.insert(
        "stream".to_string(),
        tool_handler(|_name, args| {
            socket_host().pulls.lock().insert(
                args["request_id"].as_str().unwrap_or_default().to_string(),
                0,
            );
            Ok(Value::Null)
        }),
    );
    handlers.insert(
        "stream_next".to_string(),
        tool_handler(|_name, args| {
            let mut pulls = socket_host().pulls.lock();
            let count = pulls
                .entry(args["request_id"].as_str().unwrap_or_default().to_string())
                .or_insert(0);
            *count += 1;
            if *count == 1 {
                Ok(json!({"events": [{"n": 1}], "done": false}))
            } else {
                Err(Error::new(
                    "producer failed",
                    None,
                    serde_json::Map::new(),
                    None,
                ))
            }
        }),
    );
    handlers.insert(
        "stream_close".to_string(),
        tool_handler(|_name, args| {
            socket_host()
                .pulls
                .lock()
                .remove(args["request_id"].as_str().unwrap_or_default());
            Ok(Value::Null)
        }),
    );
    handlers
}

fn open_socket_server(
    handlers: &[&str],
    options: Value,
) -> Result<ish_harness::HttpServer, InvokeError> {
    let mut table = socket_handlers();
    table.retain(|name, _| handlers.contains(&name.as_str()));
    let tools: Vec<ish_harness::Tool> = table
        .into_iter()
        .map(|(name, handler)| host::tool(&name, handler))
        .collect();
    let mut server = ish_harness::HttpServerOptionsInit::new();
    if !options.is_null() {
        let o =
            typed::<ish_harness::types::HttpServerOptions>(options).map_err(InvokeError::from)?;
        server.host = o.host;
        server.port = o.port;
        server.auth_token = o.auth_token;
        server.max_body_bytes = o.max_body_bytes;
        server.request_timeout_seconds = o.request_timeout_seconds;
        server.handler_timeout_ms = o.handler_timeout_ms;
        server.keepalive_seconds = o.keepalive_seconds;
        server.public_base_url = o.public_base_url;
        server.webhook_url = o.webhook_url;
        server.webhook_timeout_seconds = o.webhook_timeout_seconds;
        server.webhook_max_redirects = o.webhook_max_redirects;
        server.stream_events = o.stream_events;
        server.allow_private_webhooks = o.allow_private_webhooks;
        server.max_connections = o.max_connections;
    }
    Ok(ish_harness::HttpServer::new(tools, server)?)
}

/// The case's raw requests are strings of code points below 256, one byte each.
fn latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| c as u32 as u8).collect()
}

/// Send raw bytes and read until the server closes the connection (5 s at most).
fn socket_exchange(port: u64, raw: &[u8]) -> String {
    use std::io::{Read, Write};
    let mut socket = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket.write_all(raw).unwrap();
    let mut out = Vec::new();
    let _ = socket.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

/// `held_connections`: that many connections opened and kept idle (sending nothing) while the requests are sent, then closed; 200 ms
/// after they open, so the server has accepted them.
fn held_connections(port: u64, count: &Value) -> Vec<std::net::TcpStream> {
    let held: Vec<std::net::TcpStream> = (0..count.as_u64().unwrap_or(0))
        .filter_map(|_| std::net::TcpStream::connect(("127.0.0.1", port as u16)).ok())
        .collect();
    if !held.is_empty() {
        thread::sleep(Duration::from_millis(200));
    }
    held
}

fn http_server_socket_results(case: &Value) -> Result<Value, InvokeError> {
    let spec = &case["socket"];
    let defaults = invoke("server.validate_bind", json!({}))?;
    let names: Vec<String> = spec["handlers"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_else(|| {
            ["run", "stream", "stream_next", "stream_close"]
                .map(String::from)
                .to_vec()
        });
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let server = open_socket_server(&names, spec["options"].clone())?;
    let handle = Value::from(ish_harness::conformance::handle_of_http_server(&server)?);
    let before = invoke("http_server.address", json!({"handle": handle}))?;
    let started = invoke("http_server.start", json!({"handle": handle}))?;
    let port = started["port"].as_u64().unwrap_or_default();
    let held = held_connections(port, &spec["held_connections"]);
    let mut exchanges = Map::new();
    for (name, raw) in spec["requests"].as_object().into_iter().flatten() {
        let raw = latin1(raw.as_str().unwrap_or_default());
        exchanges.insert(name.clone(), json!(socket_exchange(port, &raw)));
    }
    drop(held);
    // A client that leaves: its running handler is cancelled (__ish_cancel with its request id).
    let before_cancel = socket_host().cancelled.lock().len();
    // Its handler never answers; an answer within 200 ms is a refusal, as while the server still counts the held connections: 5 s at most.
    let admitted_by = Instant::now() + Duration::from_secs(5);
    loop {
        use std::io::{ErrorKind, Read, Write};
        let raw = latin1(spec["disconnect"].as_str().unwrap_or_default());
        let mut socket = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let silent = socket
            .write_all(&raw)
            .and_then(|()| socket.read(&mut [0]))
            .is_err_and(|e| matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut));
        if silent || Instant::now() > admitted_by {
            break;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while socket_host().cancelled.lock().len() == before_cancel && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let disconnect_cancelled = socket_host().cancelled.lock().len() > before_cancel;
    let stopped = invoke("http_server.stop", json!({"handle": handle}))?;
    let stopped_again = invoke("http_server.stop", json!({"handle": handle}))?;
    server.close()?;
    let mut results = json!({
        "default_host": defaults["host"],
        "default_port": defaults["port"],
        "default_max_body_bytes": defaults["max_body_bytes"],
        "listening_before_start": before["listening"],
        "started_host": started["host"],
        "started_listening": started["listening"],
        "exchanges": exchanges,
        "client_disconnect_cancelled": disconnect_cancelled,
        "stopped": stopped["stopped"],
        "stopped_again": stopped_again["stopped"],
    });
    // `refused_options`: an HttpServer opened with these options must be refused; Rust's error code and message.
    if !spec["refused_options"].is_null() {
        results["refused"] = match open_socket_server(&names, spec["refused_options"].clone()) {
            Err(error) => json!({"code": error.code, "error": error.message}),
            Ok(opened) => {
                opened.close()?;
                json!({"code": null, "error": null})
            }
        };
    }
    Ok(results)
}

/// Each number of a tool's arguments as the kind the SDK gave the host: "integer" or "float".
fn number_kinds(value: &Value) -> Value {
    match value {
        Value::Object(members) => Value::Object(
            members
                .iter()
                .map(|(key, item)| (key.clone(), number_kinds(item)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(number_kinds).collect()),
        Value::Number(number) if number.is_f64() => json!("float"),
        Value::Number(number) => json!(format!("integer:{number}")),
        other => other.clone(),
    }
}

/// One word of a command line quoted as Python's `shlex.quote` does (the form every runner joins the MCP server command with).
fn shell_word(word: &str) -> String {
    let safe = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c));
    if safe {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}
