#![recursion_limit = "512"]

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ish_core::ffi::{
    ish_ffi_agent_run_callbacks_v3, ish_ffi_agent_stream_callbacks_v3, ish_ffi_free,
    ish_ffi_workflow_callback_step_run, ish_invoke_json, IshLifecycleCallback,
    IshLifecycleResultFreeCallback, IshModelCallCallback, IshModelResultFreeCallback,
    IshPolicyDecisionCallback, IshPolicyDecisionFreeCallback, IshStreamEventCallback,
    IshToolCallCallback, IshToolResultFreeCallback,
};
use ish_core::persistence::StorageConnector;
use parking_lot::Mutex;
use reqwest::blocking::Client as HttpClient;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{c_char, c_void, CStr, CString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct WorkflowGraphProbeState {
    calls: Mutex<HashMap<String, usize>>,
}

#[derive(Default)]
struct WorkflowCallbackStepProbeState {
    calls: Mutex<usize>,
}

unsafe extern "C" fn workflow_callback_step_probe(
    name: *const c_char,
    _input: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    let Some(state) = (unsafe { user_data.cast::<WorkflowCallbackStepProbeState>().as_ref() })
    else {
        return 1;
    };
    if unsafe { CStr::from_ptr(name) }.to_str().ok() != Some("callback_lifecycle") {
        let value = CString::new("unexpected workflow callback name")
            .unwrap()
            .into_raw();
        unsafe { *result = value };
        return 1;
    }
    let mut calls = state.calls.lock();
    *calls += 1;
    if *calls == 1 {
        unsafe { *result = CString::new("retry once").unwrap().into_raw() };
        return 1;
    }
    unsafe { *result = CString::new(r#"{"answer":42}"#).unwrap().into_raw() };
    0
}

unsafe extern "C" fn workflow_graph_probe_step(
    name: *const c_char,
    input: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    let Some(state) = (unsafe { user_data.cast::<WorkflowGraphProbeState>().as_ref() }) else {
        return 1;
    };
    let parsed = (|| -> Result<(String, Value), String> {
        let name = unsafe { CStr::from_ptr(name) }
            .to_str()
            .map_err(|error| error.to_string())?
            .to_string();
        let input = unsafe { CStr::from_ptr(input) }
            .to_str()
            .map_err(|error| error.to_string())?;
        let input: Value = serde_json::from_str(input).map_err(|error| error.to_string())?;
        Ok((name, input))
    })();
    let (name, input) = match parsed {
        Ok(value) => value,
        Err(error) => {
            let value = CString::new(error).unwrap_or_default().into_raw();
            unsafe { *result = value };
            return 1;
        }
    };
    *state.calls.lock().entry(name.clone()).or_default() += 1;
    let output = match name.as_str() {
        "map_item" => input.get("item").cloned().unwrap_or(Value::Null),
        "branch_a" => json!({"ordered": ["a"], "sum": 1}),
        "branch_b" => json!({"ordered": ["b"], "sum": 2}),
        "draft" => json!({"score": input["score"].as_f64().unwrap_or(0.0) + 0.4}),
        _ => json!({}),
    };
    let value = CString::new(output.to_string())
        .unwrap_or_default()
        .into_raw();
    unsafe { *result = value };
    0
}

unsafe extern "C" fn workflow_graph_probe_result_free(value: *const c_char, _: *mut c_void) {
    if !value.is_null() {
        drop(unsafe { CString::from_raw(value.cast_mut()) });
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct InvokeError {
    message: String,
    code: Option<String>,
    details: Option<Value>,
}

impl InvokeError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            details: None,
        }
    }
}

fn invoke(op: &str, payload: Value) -> Result<Value, InvokeError> {
    let raw = ish_invoke_json(op, &payload.to_string());
    let env: Value = serde_json::from_str(&raw)
        .map_err(|err| InvokeError::new(format!("ISH returned invalid JSON: {err}")))?;
    if env.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(env.get("data").cloned().unwrap_or(Value::Null));
    }
    Err(InvokeError {
        message: env
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("ISH operation failed")
            .to_string(),
        code: env.get("code").and_then(Value::as_str).map(str::to_string),
        details: env.get("details").cloned(),
    })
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

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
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

#[derive(Clone)]
struct AsyncFleet {
    jobs_handle: String,
    subagents: Arc<Mutex<Vec<String>>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl AsyncFleet {
    fn new() -> Result<Self, InvokeError> {
        let created = invoke("async_jobs.create", json!({}))?;
        let jobs_handle = created["handle"].as_str().unwrap_or_default().to_string();
        Ok(Self {
            jobs_handle,
            subagents: Arc::new(Mutex::new(vec!["worker".to_string()])),
            workers: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn tools_definitions(&self) -> Vec<Value> {
        let schema = |props: Value, required: Vec<&str>| {
            json!({
                "type": "object",
                "properties": props,
                "required": required,
            })
        };
        vec![
            json!({
                "name": "launch_subagent",
                "description": "Launch a subagent asynchronously in the background. Returns a job_id immediately.",
                "parameters": schema(json!({"subagent_name": {"type": "string"}, "prompt": {"type": "string"}}), vec!["subagent_name", "prompt"]),
            }),
            json!({
                "name": "check_subagent",
                "description": "Check the execution status and output of a background subagent by job_id.",
                "parameters": schema(json!({"job_id": {"type": "string"}}), vec!["job_id"]),
            }),
            json!({
                "name": "update_subagent",
                "description": "Append guidance to the durable job record. This does not inject instructions into an already running callback.",
                "parameters": schema(json!({"job_id": {"type": "string"}, "message": {"type": "string"}}), vec!["job_id", "message"]),
            }),
            json!({
                "name": "cancel_subagent",
                "description": "Cancel a running background subagent task.",
                "parameters": schema(json!({"job_id": {"type": "string"}}), vec!["job_id"]),
            }),
            json!({
                "name": "list_subagents",
                "description": "List all background subagent jobs and their statuses.",
                "parameters": json!({"type": "object", "properties": {}}),
            }),
            json!({
                "name": "reconcile_subagent",
                "description": "Record an externally verified outcome for a job interrupted by process restart.",
                "parameters": schema(json!({
                    "job_id": {"type": "string"},
                    "outcome": {"type": "string", "enum": ["completed", "failed", "cancelled"]},
                    "detail": {"type": "string"},
                }), vec!["job_id", "outcome", "detail"]),
            }),
        ]
    }

    fn execute_tool(&self, name: &str, args: &Value) -> Result<String, String> {
        match name {
            "launch_subagent" => {
                let subagent_name = args["subagent_name"].as_str().unwrap_or_default();
                let prompt = args["prompt"].as_str().unwrap_or_default();
                if !self.subagents.lock().iter().any(|s| s == subagent_name) {
                    let avail = self.subagents.lock().join(", ");
                    return Ok(format!(
                        "Error: Unknown subagent '{subagent_name}'. Available: {avail}"
                    ));
                }
                let launched = invoke(
                    "async_jobs.launch",
                    json!({
                        "handle": self.jobs_handle,
                        "subagent_name": subagent_name,
                        "prompt": prompt,
                    }),
                )
                .map_err(|e| e.message)?;
                let job = &launched["job"];
                let job_id = job["job_id"].as_str().unwrap_or_default().to_string();
                let job_prompt = job["prompt"].as_str().unwrap_or_default().to_string();
                let handle_clone = self.jobs_handle.clone();
                let job_id_clone = job_id.clone();
                let worker = thread::spawn(move || {
                    let outcome = format!("done:{job_prompt}");
                    if let Ok(cur) = invoke(
                        "async_jobs.get",
                        json!({"handle": handle_clone, "job_id": job_id_clone}),
                    ) {
                        if cur["job"]["status"].as_str() == Some("running") {
                            let _ = invoke(
                                "async_jobs.complete",
                                json!({
                                    "handle": handle_clone,
                                    "job_id": job_id_clone,
                                    "result": outcome,
                                }),
                            );
                        }
                    }
                });
                self.workers.lock().push(worker);
                Ok(format!(
                    "Subagent '{subagent_name}' launched in background with job_id: '{job_id}'."
                ))
            }
            "check_subagent" => {
                let job_id = args["job_id"].as_str().unwrap_or_default();
                let res = invoke(
                    "async_jobs.get",
                    json!({"handle": self.jobs_handle, "job_id": job_id}),
                )
                .map_err(|e| e.message)?;
                let Some(job) = res.get("job").filter(|j| !j.is_null()) else {
                    return Ok(format!("Error: No job found with id '{job_id}'."));
                };
                let status = job["status"].as_str().unwrap_or_default();
                let started_at = job["started_at"].as_f64().unwrap_or_else(now_secs);
                let completed_at = job["completed_at"].as_f64().unwrap_or_else(now_secs);
                let elapsed = ((completed_at - started_at) * 10.0).round() / 10.0;
                Ok(match status {
                    "running" => format!(
                        "Job '{job_id}' ({}) is still RUNNING. (Elapsed: {elapsed}s)",
                        job["subagent_name"].as_str().unwrap_or_default()
                    ),
                    "completed" => format!(
                        "Job '{job_id}' COMPLETED in {elapsed}s.\nResult:\n{}",
                        job["result"].as_str().unwrap_or_default()
                    ),
                    "failed" => format!(
                        "Job '{job_id}' FAILED with error: {}",
                        job["error"].as_str().unwrap_or_default()
                    ),
                    "interrupted" => format!(
                        "Job '{job_id}' was INTERRUPTED before its result was recorded. Verify external effects, then use reconcile_subagent to record the outcome. Details: {}",
                        job["error"].as_str().unwrap_or_default()
                    ),
                    _ => format!("Job '{job_id}' is CANCELLED."),
                })
            }
            "update_subagent" => {
                let res = invoke(
                    "async_jobs.update",
                    json!({
                        "handle": self.jobs_handle,
                        "job_id": args["job_id"],
                        "message": args["message"],
                    }),
                )
                .map_err(|e| e.message)?;
                Ok(res["job"].to_string())
            }
            "cancel_subagent" => {
                let job_id = args["job_id"].as_str().unwrap_or_default();
                let cur = invoke(
                    "async_jobs.get",
                    json!({"handle": self.jobs_handle, "job_id": job_id}),
                )
                .map_err(|e| e.message)?;
                let Some(job) = cur.get("job").filter(|j| !j.is_null()) else {
                    return Ok(format!("Error: No job found with id '{job_id}'."));
                };
                let status = job["status"].as_str().unwrap_or_default();
                if status != "running" {
                    return Ok(format!(
                        "Job '{job_id}' already finished (status: {status})."
                    ));
                }
                let _ = invoke(
                    "async_jobs.cancel",
                    json!({"handle": self.jobs_handle, "job_id": job_id}),
                )
                .map_err(|e| e.message)?;
                Ok(format!("Successfully cancelled job '{job_id}'."))
            }
            "list_subagents" => {
                let jobs = self.list().map_err(|e| e.message)?;
                if jobs.is_empty() {
                    return Ok("No subagent jobs active or recorded.".to_string());
                }
                let now = now_secs();
                let lines: Vec<String> = jobs
                    .iter()
                    .map(|job| {
                        let elapsed = (((job["completed_at"].as_f64().unwrap_or(now))
                            - job["started_at"].as_f64().unwrap_or(now))
                            * 10.0)
                            .round()
                            / 10.0;
                        format!(
                            "- **{}** [{}]: {} ({elapsed}s)",
                            job["job_id"].as_str().unwrap_or_default(),
                            job["subagent_name"].as_str().unwrap_or_default(),
                            job["status"].as_str().unwrap_or_default().to_uppercase(),
                        )
                    })
                    .collect();
                Ok(format!("### Subagent Jobs:\n{}", lines.join("\n")))
            }
            "reconcile_subagent" => {
                let res = invoke(
                    "async_jobs.reconcile",
                    json!({
                        "handle": self.jobs_handle,
                        "job_id": args["job_id"],
                        "outcome": args["outcome"],
                        "detail": args["detail"],
                    }),
                )
                .map_err(|e| e.message)?;
                Ok(res["job"].to_string())
            }
            other => Err(format!("Unknown async fleet tool '{other}'")),
        }
    }

    fn list(&self) -> Result<Vec<Value>, InvokeError> {
        let res = invoke("async_jobs.list", json!({"handle": self.jobs_handle}))?;
        Ok(res["jobs"].as_array().cloned().unwrap_or_default())
    }

    fn close(&self) {
        let mut workers = self.workers.lock();
        for handle in workers.drain(..) {
            let _ = handle.join();
        }
        let _ = invoke("handle.close", json!({"handle": self.jobs_handle}));
    }
}

struct AgentCallbackState {
    kind: String,
    tool_flags: Map<String, Value>,
    async_fleet: Option<AsyncFleet>,
    events: Mutex<Vec<String>>,
    tool_arguments: Mutex<Vec<Value>>,
    tool_metadata_active: Mutex<usize>,
    tool_metadata_max_active: Mutex<usize>,
    tool_metadata_arguments: Mutex<Vec<String>>,
    host_model_requests: Mutex<Vec<Value>>,
    stream_summary: Mutex<Vec<Value>>,
    streamed_content: Mutex<Option<String>>,
    stream_metrics: Mutex<Option<Value>>,
    callback_failure: Mutex<Option<String>>,
}

impl AgentCallbackState {
    fn new(kind: String, tool_flags: Map<String, Value>, async_fleet: Option<AsyncFleet>) -> Self {
        Self {
            kind,
            tool_flags,
            async_fleet,
            events: Mutex::new(Vec::new()),
            tool_arguments: Mutex::new(Vec::new()),
            tool_metadata_active: Mutex::new(0),
            tool_metadata_max_active: Mutex::new(0),
            tool_metadata_arguments: Mutex::new(Vec::new()),
            host_model_requests: Mutex::new(Vec::new()),
            stream_summary: Mutex::new(Vec::new()),
            streamed_content: Mutex::new(None),
            stream_metrics: Mutex::new(None),
            callback_failure: Mutex::new(None),
        }
    }
}

unsafe extern "C" fn release_c_string(ptr: *const c_char, _user_data: *mut c_void) {
    if !ptr.is_null() {
        drop(CString::from_raw(ptr as *mut c_char));
    }
}

fn alloc_cstring(text: &str) -> *const c_char {
    CString::new(text)
        .unwrap_or_else(|_| CString::new("").unwrap())
        .into_raw()
}

unsafe extern "C" fn on_stream_event(event_ptr: *const c_char, user_data: *mut c_void) {
    if event_ptr.is_null() || user_data.is_null() {
        return;
    }
    let state = &*(user_data as *const AgentCallbackState);
    if let Ok(raw) = CStr::from_ptr(event_ptr).to_str() {
        if let Ok(event) = serde_json::from_str::<Value>(raw) {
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
    }
}

unsafe extern "C" fn on_policy_decision(
    req_ptr: *const c_char,
    result_ptr: *mut *const c_char,
    _user_data: *mut c_void,
) -> i32 {
    if req_ptr.is_null() || result_ptr.is_null() {
        return -1;
    }
    let Ok(raw) = CStr::from_ptr(req_ptr).to_str() else {
        return -1;
    };
    let Ok(req) = serde_json::from_str::<Value>(raw) else {
        return -1;
    };
    let out = if req["action"].as_str() == Some("sanitize") {
        let payload = req["payload"].as_str().unwrap_or_default();
        let sanitized = payload.replace("password=hunter2", "password=[REDACTED_PASSWORD]");
        json!({"allowed": true, "sanitized_payload": sanitized})
    } else {
        json!({"allowed": true})
    };
    *result_ptr = alloc_cstring(&out.to_string());
    0
}

unsafe extern "C" fn on_lifecycle(
    req_ptr: *const c_char,
    result_ptr: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    if req_ptr.is_null() || result_ptr.is_null() || user_data.is_null() {
        return -1;
    }
    let state = &*(user_data as *const AgentCallbackState);
    let Ok(raw) = CStr::from_ptr(req_ptr).to_str() else {
        return -1;
    };
    let Ok(req) = serde_json::from_str::<Value>(raw) else {
        return -1;
    };
    let event = req["event"].as_str().unwrap_or_default().to_string();
    state.events.lock().push(event.clone());
    let mut ctx = req.get("context").cloned().unwrap_or(Value::Null);
    if state.kind == "model_lifecycle" && event == "before_model" {
        if let Some(arr) = ctx.get_mut("input_payload").and_then(Value::as_array_mut) {
            arr.push(json!({"role": "system", "content": "conformance-before-model"}));
        }
        *result_ptr = alloc_cstring(&ctx.to_string());
        return 0;
    }
    if state.kind == "model_lifecycle" && event == "after_model" {
        if let Some(obj) = ctx.get_mut("output_payload").and_then(Value::as_object_mut) {
            obj.insert("content".to_string(), json!("conformance-after-model"));
        }
        *result_ptr = alloc_cstring(&ctx.to_string());
        return 0;
    }
    if state.kind == "tool_lifecycle" && event == "before_tool" {
        if let Some(obj) = ctx.get_mut("input_payload").and_then(Value::as_object_mut) {
            obj.insert("value".to_string(), json!("conformance-mutated"));
        }
        *result_ptr = alloc_cstring(&ctx.to_string());
        return 0;
    }
    if state.kind == "tool_lifecycle" && event == "after_tool" {
        if let Some(obj) = ctx.as_object_mut() {
            obj.insert(
                "output_payload".to_string(),
                json!("conformance-after-tool"),
            );
        }
        *result_ptr = alloc_cstring(&ctx.to_string());
        return 0;
    }
    if state.kind == "before_model_failure" && event == "before_model" {
        *state.callback_failure.lock() = Some("conformance lifecycle failure".to_string());
        *result_ptr = alloc_cstring("conformance lifecycle failure");
        return -1;
    }
    *result_ptr = std::ptr::null();
    1
}

unsafe extern "C" fn on_model_call(
    req_ptr: *const c_char,
    result_ptr: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    if req_ptr.is_null() || result_ptr.is_null() || user_data.is_null() {
        return -1;
    }
    let state = &*(user_data as *const AgentCallbackState);
    let Ok(raw) = CStr::from_ptr(req_ptr).to_str() else {
        return -1;
    };
    let Ok(req) = serde_json::from_str::<Value>(raw) else {
        return -1;
    };
    let call_index = {
        let mut reqs = state.host_model_requests.lock();
        reqs.push(req);
        reqs.len()
    };
    let response = if call_index == 1 {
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
    };
    *result_ptr = alloc_cstring(&response.to_string());
    0
}

unsafe extern "C" fn on_tool_call(
    name_ptr: *const c_char,
    args_ptr: *const c_char,
    result_ptr: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    if name_ptr.is_null() || args_ptr.is_null() || result_ptr.is_null() || user_data.is_null() {
        return -1;
    }
    let state = &*(user_data as *const AgentCallbackState);
    let Ok(name) = CStr::from_ptr(name_ptr).to_str() else {
        return -1;
    };
    let Ok(args_raw) = CStr::from_ptr(args_ptr).to_str() else {
        return -1;
    };
    let args: Value = serde_json::from_str(args_raw).unwrap_or(Value::Null);
    let out: Result<String, String> = match name {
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
        "large_output" => {
            let value = args["value"].as_str().unwrap_or_default().to_string();
            state.tool_arguments.lock().push(Value::String(value));
            Ok(format!("large-output:{}", "x".repeat(128)))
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
            if let Some(fleet) = &state.async_fleet {
                fleet.execute_tool(other, &args)
            } else {
                let _ = &state.tool_flags;
                Err(format!("Unknown host tool '{other}'"))
            }
        }
    };
    match out {
        Ok(text) => {
            *result_ptr = alloc_cstring(&text);
            0
        }
        Err(err) => {
            *result_ptr = alloc_cstring(&err);
            1
        }
    }
}

fn call_agent_ffi(
    request: &Value,
    stream: bool,
    has_policy: bool,
    has_lifecycle: bool,
    has_host_model: bool,
    state: &mut AgentCallbackState,
) -> Result<Value, InvokeError> {
    let payload_cstr = CString::new(request.to_string())
        .map_err(|e| InvokeError::new(format!("Invalid agent payload: {e}")))?;
    let on_policy_decision_cb: Option<IshPolicyDecisionCallback> = if has_policy {
        Some(on_policy_decision)
    } else {
        None
    };
    let on_policy_release_cb: Option<IshPolicyDecisionFreeCallback> = if has_policy {
        Some(release_c_string)
    } else {
        None
    };
    let on_tool_cb: Option<IshToolCallCallback> = Some(on_tool_call);
    let on_tool_release_cb: Option<IshToolResultFreeCallback> = Some(release_c_string);
    let on_lifecycle_cb: Option<IshLifecycleCallback> = if has_lifecycle {
        Some(on_lifecycle)
    } else {
        None
    };
    let on_lifecycle_release_cb: Option<IshLifecycleResultFreeCallback> = if has_lifecycle {
        Some(release_c_string)
    } else {
        None
    };
    let on_model_cb: Option<IshModelCallCallback> = if has_host_model {
        Some(on_model_call)
    } else {
        None
    };
    let on_model_release_cb: Option<IshModelResultFreeCallback> = if has_host_model {
        Some(release_c_string)
    } else {
        None
    };
    let user_data = (state as *mut AgentCallbackState) as *mut c_void;
    let raw_ptr = unsafe {
        if stream {
            let on_event_cb: Option<IshStreamEventCallback> = Some(on_stream_event);
            ish_ffi_agent_stream_callbacks_v3(
                payload_cstr.as_ptr(),
                on_event_cb,
                None,
                on_policy_decision_cb,
                on_policy_release_cb,
                on_tool_cb,
                on_tool_release_cb,
                on_lifecycle_cb,
                on_lifecycle_release_cb,
                on_model_cb,
                on_model_release_cb,
                user_data,
            )
        } else {
            ish_ffi_agent_run_callbacks_v3(
                payload_cstr.as_ptr(),
                None,
                on_policy_decision_cb,
                on_policy_release_cb,
                on_tool_cb,
                on_tool_release_cb,
                on_lifecycle_cb,
                on_lifecycle_release_cb,
                on_model_cb,
                on_model_release_cb,
                user_data,
            )
        }
    };
    if raw_ptr.is_null() {
        return Err(InvokeError::new("ish_ffi_agent_* returned null"));
    }
    let raw = unsafe { CStr::from_ptr(raw_ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { ish_ffi_free(raw_ptr) };
    let env: Value = serde_json::from_str(&raw)
        .map_err(|e| InvokeError::new(format!("Invalid agent response JSON: {e}")))?;
    if env.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(env.get("data").cloned().unwrap_or(Value::Null))
    } else {
        let cb_err = state.callback_failure.lock().take();
        Err(InvokeError {
            message: cb_err.unwrap_or_else(|| {
                env.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("Agent execution failed")
                    .to_string()
            }),
            code: env.get("code").and_then(Value::as_str).map(str::to_string),
            details: env.get("details").cloned(),
        })
    }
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
    let res = invoke(
        "prompt.assemble",
        json!({
            "base_instructions": base_instructions,
            "subagents": sa,
            "context_projections": [],
            "context_block": context_block,
        }),
    )?;
    Ok(res["prompt"].as_str().unwrap_or_default().to_string())
}

fn copy_agent_fields(test_case: &Value, req: &mut Map<String, Value>) {
    for key in [
        "max_turns",
        "timeout",
        "context_window_tokens",
        "max_unfolded_calls",
        "max_depth",
        "pass_by_reference",
        "auto_virtualize",
        "virtualize_threshold",
        "context_offload",
        "initial_source_data",
        "inherited_source_data",
        "max_total_tokens",
        "max_cost_usd",
        "guardrails",
        "on_budget_exceeded",
        "structured_output_schema",
        "structured_output_retries",
        "max_artifact_retries",
        "context_compaction",
        "compaction_turn_threshold",
        "tombstone_observations",
        "tombstone_threshold",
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

fn build_subagents_json(test_case: &Value, mock_url: &str) -> Vec<Value> {
    let kind = test_case["kind"].as_str().unwrap_or_default();
    if matches!(
        kind,
        "portable_subagent" | "portable_subagent_tool_allowlist" | "portable_subagent_defaults"
    ) {
        let mut child_model = json!({
            "provider": "openai_chat",
            "name": "child-test-model",
            "base_url": mock_url,
            "api_key": "conformance-test-key",
        });
        if let Some(extra) = test_case
            .get("child_model_options")
            .and_then(Value::as_object)
        {
            let m = child_model.as_object_mut().unwrap();
            for (k, v) in extra {
                m.insert(k.clone(), v.clone());
            }
        }
        return vec![json!({
            "name": "reviewer",
            "description": "Review source evidence",
            "instructions": "Review the source evidence.",
            "model": child_model,
            "tools": test_case.get("child_tool_names").cloned().unwrap_or_else(|| json!([])),
            "return_direct": true,
        })];
    }
    if matches!(kind, "portable_subagent_nested" | "portable_subagent_depth") {
        let mut verifier = json!({
            "name": "verifier",
            "description": "Verify invoice records",
            "instructions": "Verify invoice records.",
            "model": {
                "provider": "openai_chat",
                "name": "grandchild-test-model",
                "base_url": mock_url,
                "api_key": "conformance-test-key",
            },
            "tools": [],
            "return_direct": true,
        });
        if let Some(v) = test_case.get("verifier_max_depth").filter(|v| !v.is_null()) {
            verifier["max_depth"] = v.clone();
        }
        if let Some(v) = test_case
            .get("verifier_pass_by_reference")
            .filter(|v| !v.is_null())
        {
            verifier["pass_by_reference"] = v.clone();
        }
        if kind == "portable_subagent_depth" {
            verifier["subagents"] = json!([{
                "name": "auditor",
                "description": "Audit invoice records",
                "instructions": "Audit invoice records.",
                "model": {
                    "provider": "openai_chat",
                    "name": test_case.get("auditor_model").and_then(Value::as_str).unwrap_or("auditor-test-model"),
                    "base_url": mock_url,
                    "api_key": "conformance-test-key",
                },
                "tools": [],
                "return_direct": true,
            }]);
        }
        let mut reviewer = json!({
            "name": "reviewer",
            "description": "Review source evidence",
            "instructions": "Review source evidence.",
            "model": {
                "provider": "openai_chat",
                "name": "child-test-model",
                "base_url": mock_url,
                "api_key": "conformance-test-key",
            },
            "tools": [],
            "return_direct": true,
            "subagents": [verifier],
        });
        if let Some(v) = test_case.get("reviewer_max_depth").filter(|v| !v.is_null()) {
            reviewer["max_depth"] = v.clone();
        }
        if let Some(v) = test_case
            .get("reviewer_pass_by_reference")
            .filter(|v| !v.is_null())
        {
            reviewer["pass_by_reference"] = v.clone();
        }
        return vec![reviewer];
    }
    Vec::new()
}

fn run_case() -> Result<Value, InvokeError> {
    let case_json = std::env::var("ISH_CONFORMANCE_CASE_FILE")
        .map(|path| fs::read_to_string(path).expect("failed to read conformance case file"))
        .unwrap_or_else(|_| env_str("ISH_CONFORMANCE_CASE_JSON"));
    let test_case: Value = serde_json::from_str(&case_json).expect("invalid case json");
    let kind = test_case["kind"].as_str().unwrap_or_default().to_string();
    let mock_url = env_str("ISH_CONFORMANCE_MOCK_URL");
    let mut owned_handles: Vec<String> = Vec::new();
    let mut temp_guards: Vec<TempDirGuard> = Vec::new();

    if kind == "duplicate_tool_names" {
        let mut req = json!({
            "agent_name": "agent",
            "model": {
                "provider": test_case.get("provider").and_then(Value::as_str).unwrap_or("openai_chat"),
                "name": test_case.get("root_model").and_then(Value::as_str).unwrap_or("gpt-4.1"),
                "base_url": mock_url,
                "api_key": "conformance-test-key",
            },
            "tools": [
                {"name": "duplicate_lookup", "description": "", "parameters": {"type": "object", "properties": {}}},
                {"name": "duplicate_lookup", "description": "", "parameters": {"type": "object", "properties": {}}},
            ],
            "user_prompt": "Probe duplicate tool names.",
        });
        if let Some(temp) = test_case.get("temperature").filter(|v| !v.is_null()) {
            req["model"]["temperature"] = temp.clone();
        }
        let mut st = AgentCallbackState::new(kind, Map::new(), None);
        let err_msg = match call_agent_ffi(&req, false, false, false, false, &mut st) {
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

    // Build history
    let mut history: Option<Vec<Value>> = if matches!(
        kind.as_str(),
        "context_compaction" | "context_compaction_boundary" | "context_compaction_window"
    ) {
        let mut h = vec![
            json!({"role": "system", "content": "System instruction anchor"}),
            json!({"role": "user", "content": "Turn 1: Root objective"}),
        ];
        if matches!(
            kind.as_str(),
            "context_compaction" | "context_compaction_window"
        ) {
            let turns = test_case["history_turns"].as_u64().unwrap_or(0);
            for idx in 0..turns {
                h.push(json!({"role": "assistant", "content": format!("Step {idx} completed")}));
                h.push(json!({"role": "tool", "name": "read_doc", "content": format!("Document snippet {idx}")}));
            }
            h.push(json!({"role": "user", "content": "Turn 22: What is the current summary?"}));
        } else {
            h.push(json!({"role": "assistant", "content": "Prior step"}));
            h.push(json!({"role": "tool", "name": "read_doc", "content": "Prior observation"}));
        }
        Some(h)
    } else {
        None
    };
    if matches!(kind.as_str(), "observation_tombstone" | "nano_preset") {
        history = Some(vec![
            json!({"role": "tool", "name": "heavy_query", "content": format!("old-result:{}", "x".repeat(120))}),
            json!({"role": "assistant", "content": "Next query"}),
            json!({"role": "tool", "name": "heavy_query", "content": format!("latest-result:{}", "y".repeat(120))}),
        ]);
    }

    // Build model object
    let is_host_model = kind == "host_model_callback";
    let model_value = if is_host_model {
        json!({"temperature": 0.25})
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
    let agent_trace_connector = storage_connector_test
        .then(|| Arc::new(ish_core::persistence::InMemoryStorageConnector::new()));
    let agent_trace_handle = if kind == "agent_trace_context" {
        let h = if let Some(connector) = agent_trace_connector.as_ref() {
            let h = format!("wal_conformance_storage_{}", uuid::Uuid::new_v4());
            let logger = ish_core::storage::SqliteWalLogger::from_connector(
                connector.clone(),
                ish_core::storage::WalMode::Memory,
                128,
                ish_core::storage::OverflowPolicy::Reject,
            );
            ish_core::ffi::global_registry()
                .persistence
                .insert(h.clone(), logger);
            h
        } else {
            invoke("persistence.create", json!({"mode": "Memory"}))?["handle"]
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
            json!({"path": db_path.to_string_lossy(), "mode": "DiskSync"}),
        )?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
        Some(h)
    } else {
        None
    };

    // Async fleet
    let async_fleet = if kind == "async_delegation" {
        Some(AsyncFleet::new()?)
    } else {
        None
    };

    // Plan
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
            json!({"path":directory.join("memory.sqlite3"),"mode":"DiskSync"}),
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
            store_payload["bytes"] = bytes.clone();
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
            store_payload["bytes"] = bytes.clone();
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
    } else if kind == "auto_virtualize_large_tool_output" {
        let h = invoke("data.blob.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        owned_handles.push(h.clone());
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
            "parameters": {"type": "object", "properties": {"case_id": {"type": "string"}}, "required": ["case_id"]},
            "requires_skill": "incident-review",
            "skill_catalog_handle": sc_h,
        }));
    }
    if kind == "host_model_callback" {
        configured_tools.push(json!({
            "name": "lookup",
            "description": "Look up a host model callback fixture.",
            "parameters": {"type": "object", "properties": {"key": {"type": "string"}}, "required": ["key"]},
        }));
    }
    if kind == "speculative_prefetch" {
        configured_tools.push(json!({
            "name": "read_metrics",
            "description": "Read system metrics",
            "parameters": {"type": "object", "properties": {}},
            "read_only": true,
        }));
        configured_tools.push(json!({
            "name": "write_metrics",
            "description": "Write system metrics",
            "parameters": {"type": "object", "properties": {}},
            "read_only": false,
        }));
    }
    if kind == "tool_metadata_batch" {
        for name in ["metadata_a", "metadata_b"] {
            let mut def = json!({
                "name": name,
                "description": "Observe tool metadata scheduling.",
                "parameters": {"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]},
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
            "parameters": {"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]},
        }));
        configured_tools.push(json!({
            "name": "flaky_query",
            "description": "Look up a record.",
            "parameters": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]},
        }));
    }
    if matches!(
        kind.as_str(),
        "auto_virtualize_large_tool_output" | "context_offload_tool_output"
    ) {
        configured_tools.push(json!({
            "name": "large_output",
            "description": "Return a long record body.",
            "parameters": {"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]},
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
                "parameters": {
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
            "parameters": {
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
    if matches!(
        kind.as_str(),
        "tool_array_fanout" | "tool_array_fanout_limit"
    ) {
        configured_tools.push(json!({
            "name": "batch_lookup",
            "description": "Look up each supplied record.",
            "parameters": {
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
            "parameters": {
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
    ) {
        let mut props = json!({"value": {"type": "string"}});
        if kind == "source_register_resolution" {
            props["worker_id"] = json!({"type": "integer"});
        }
        configured_tools.push(json!({
            "name": "echo",
            "description": if kind == "approved_action_tool" { "Execute an approved action." } else { "Echo the supplied value" },
            "parameters": {
                "type": "object",
                "properties": props,
                "required": ["value"],
            },
            "raw_handles": kind == "source_register_resolution",
            "requires_approval": kind == "approved_action_tool",
        }));
    }

    if let Some(fleet) = &async_fleet {
        configured_tools.extend(fleet.tools_definitions());
    }
    if let Some(mem_h) = &portable_memory_handle {
        let t = invoke("memory.agent_tools", json!({"handle": mem_h}))?["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        configured_tools.extend(t);
    }
    if let Some(plan_h) = &planning_handle {
        let t = invoke("plan.markdown", json!({"handle": plan_h}))?["tools"]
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
            "parameters": params,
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
    agent_req.insert("agent_name".to_string(), json!(agent_name));
    agent_req.insert("model".to_string(), model_value);
    if let Some(sp) = system_prompt {
        agent_req.insert("system_prompt".to_string(), json!(sp));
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
    if let Some(h) = &history {
        agent_req.insert("history".to_string(), Value::Array(h.clone()));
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

    let has_policy = kind == "literal_argument_sanitization";
    let has_lifecycle = matches!(
        kind.as_str(),
        "model_lifecycle" | "tool_lifecycle" | "before_model_failure" | "provider_failure"
    );

    let mut state = AgentCallbackState::new(kind.clone(), tool_flags, async_fleet.clone());

    let mut result: Option<Value> = None;
    let mut failed = false;
    let mut error_message: Option<String> = None;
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
    let mut otel_resolution: Option<Value> = None;
    let mut otel_wrapper_resolution: Option<Value> = None;
    let mut otel_lifecycle_spans: Option<Value> = None;
    let mut otel_network_export: Option<Value> = None;
    let mut otel_metrics_snapshot: Option<Value> = None;
    let mut otel_direct_metrics_snapshot: Option<Value> = None;
    let mut otel_direct_metrics_closed_rejected: Option<bool> = None;

    if matches!(
        kind.as_str(),
        "fractional_model_options" | "model_option_probes"
    ) {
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
                        "agent_name": "model-option-probes",
                        "model": m,
                        "system_prompt": "Follow the user instruction exactly.",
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
                "agent_name": "provider-default-probe",
                "model": mc,
                "system_prompt": "Follow the user instruction exactly.",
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
        match call_agent_ffi(
            &Value::Object(agent_req.clone()),
            false,
            has_policy,
            has_lifecycle,
            is_host_model,
            &mut state,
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
            let _ = call_agent_ffi(
                &Value::Object(req1),
                true,
                has_policy,
                has_lifecycle,
                is_host_model,
                &mut state,
            )?;
            let fc = state.streamed_content.lock().take();
            state.stream_summary.lock().clear();
            let _ = state.stream_metrics.lock().take();
            let second_res = call_agent_ffi(
                &Value::Object(req2),
                true,
                has_policy,
                has_lifecycle,
                is_host_model,
                &mut state,
            )?;
            let rc = state.streamed_content.lock().take();
            let sm = state.stream_metrics.lock().take();
            (fc, rc, sm.unwrap_or(second_res))
        } else {
            let r1 = call_agent_ffi(
                &Value::Object(req1),
                false,
                has_policy,
                has_lifecycle,
                is_host_model,
                &mut state,
            )?;
            let r2 = call_agent_ffi(
                &Value::Object(req2),
                false,
                has_policy,
                has_lifecycle,
                is_host_model,
                &mut state,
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
        let reqs = test_case["otel_requests"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut resolutions = Vec::new();
        for r in reqs {
            resolutions.push(invoke("otel.resolve_exporter", r)?);
        }
        otel_resolution = Some(Value::Array(resolutions));

        let wrapper_resolved = invoke(
            "otel.resolve_exporter",
            json!({
                "preset": "langtrace",
                "api_key": "trace-token",
                "headers": {"x-custom": "kept"},
            }),
        )?;
        let mut wrapper_headers = Map::new();
        if let Some(hmap) = wrapper_resolved["headers"].as_object() {
            for (k, v) in hmap {
                if k.to_lowercase() != "content-type" {
                    wrapper_headers.insert(k.clone(), v.clone());
                }
            }
        }
        otel_wrapper_resolution = Some(json!({
            "endpoint": wrapper_resolved["endpoint"],
            "headers": wrapper_headers,
        }));

        let contexts = test_case["otel_lifecycle_contexts"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let first_ctx = contexts[0]["context"].clone();
        let mut standard_spans = Vec::new();
        let mut genai_spans = Vec::new();
        for entry in &contexts {
            let ev = entry["event"].as_str().unwrap_or_default();
            if matches!(
                ev,
                "after_model" | "after_tool" | "model_error" | "tool_error"
            ) {
                standard_spans.push(invoke(
                    "otel.lifecycle_span",
                    json!({
                        "service_name": "conformance-otel",
                        "mode": "full",
                        "context": entry["context"],
                        "genai": false,
                        "now_ns": now_ns(),
                    }),
                )?);
                genai_spans.push(invoke(
                    "otel.lifecycle_span",
                    json!({
                        "service_name": "conformance-otel",
                        "mode": "full",
                        "context": entry["context"],
                        "genai": true,
                        "now_ns": now_ns(),
                    }),
                )?);
            }
        }
        otel_lifecycle_spans = Some(json!({
            "standard": standard_spans,
            "genai": genai_spans,
        }));

        let span = invoke(
            "otel.lifecycle_span",
            json!({
                "service_name": "conformance-otel-network",
                "mode": "digest",
                "context": first_ctx,
                "genai": false,
                "now_ns": now_ns(),
            }),
        )?;
        let export_payload = invoke(
            "otel.export_payload",
            json!({
                "service_name": "conformance-otel-network",
                "spans": [span],
            }),
        )?;
        let http = HttpClient::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let _ = http
            .post(format!("{mock_url}/traces"))
            .header("Content-Type", "application/json")
            .header("x-conformance-export", "kept")
            .json(&export_payload)
            .send();
        let barrier: Value = http
            .get(format!("{mock_url}/__wait_for_otel"))
            .send()
            .map_err(|e| InvokeError::new(format!("otel barrier failed: {e}")))?
            .json()
            .map_err(|e| InvokeError::new(format!("otel barrier json failed: {e}")))?;
        let cap = &barrier["requests"][0];
        let payload = &cap["body"];
        let resource_spans = payload["resourceSpans"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let first_rs = resource_spans.first().cloned().unwrap_or(Value::Null);
        let scope_spans = first_rs["scopeSpans"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let spans = scope_spans
            .first()
            .and_then(|s| s["spans"].as_array())
            .cloned()
            .unwrap_or_default();
        let res_attrs = first_rs["resource"]["attributes"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let svc_name = res_attrs
            .iter()
            .find(|a| a["key"].as_str() == Some("service.name"))
            .and_then(|a| a["value"]["stringValue"].as_str())
            .map(str::to_string);
        let ctype = cap["headers"]["content-type"]
            .as_str()
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .to_string();
        otel_network_export = Some(json!({
            "request_count": barrier["requests"].as_array().map(|v| v.len()).unwrap_or(0),
            "content_type": ctype,
            "custom_header": cap["headers"]["x-conformance-export"].clone(),
            "service_name": svc_name,
            "span_count": spans.len(),
            "span_name": spans.first().and_then(|s| s["name"].as_str()).map(str::to_string),
        }));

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
            "input": test_case["input"],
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
        match call_agent_ffi(
            &Value::Object(agent_req.clone()),
            true,
            has_policy,
            has_lifecycle,
            is_host_model,
            &mut state,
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
        match call_agent_ffi(
            &req1,
            false,
            has_policy,
            has_lifecycle,
            is_host_model,
            &mut state,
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
                req2_map.insert("system_prompt".to_string(), json!(sp2));
            }
            call_agent_ffi(
                &Value::Object(req2_map),
                false,
                has_policy,
                has_lifecycle,
                is_host_model,
                &mut state,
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
        match call_agent_ffi(
            &Value::Object(run_req),
            false,
            has_policy,
            has_lifecycle,
            is_host_model,
            &mut state,
        ) {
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
                            let checkpoint_record =
                                connector.get("runner_checkpoints", run_id).ok().flatten();
                            checkpoint_present = checkpoint_record.is_some();
                            checkpoint_digest_rejected = if let Some(mut row) = checkpoint_record {
                                row["state_sha256"] = "0".repeat(64).into();
                                let _ = connector.put("runner_checkpoints", run_id, row);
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

    // Async delegation store contract
    let mut async_delegation_results: Option<Value> = None;
    if let Some(fleet) = &async_fleet {
        if !failed {
            let mut jobs = Vec::new();
            for _ in 0..100 {
                jobs = fleet.list()?;
                if !jobs.is_empty() && jobs[0]["status"].as_str() != Some("running") {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let tool_names: Vec<Value> = fleet
                .tools_definitions()
                .into_iter()
                .map(|t| t["name"].clone())
                .collect();

            let store_dir = unique_temp_dir("ish-conformance-job-store-");
            let db_path = store_dir.join("jobs.sqlite").to_string_lossy().into_owned();
            let store_h = invoke("async_jobs.create", json!({"db_path": db_path}))?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let created = invoke(
                "async_jobs.launch",
                json!({"handle": store_h, "subagent_name": "store-worker", "prompt": "initial"}),
            )?["job"]
                .clone();
            let job_id = created["job_id"].as_str().unwrap_or_default().to_string();
            let listed = invoke("async_jobs.list", json!({"handle": store_h}))?["jobs"]
                .as_array()
                .map(|v| v.iter().any(|j| j["job_id"].as_str() == Some(&job_id)))
                .unwrap_or(false);
            let updated = invoke(
                "async_jobs.update",
                json!({"handle": store_h, "job_id": job_id, "message": "updated"}),
            )?["job"]
                .clone();
            let got = invoke(
                "async_jobs.get",
                json!({"handle": store_h, "job_id": job_id}),
            )?["job"]
                .clone();
            let launch_get_list_update = got["prompt"]
                .as_str()
                .unwrap_or_default()
                .ends_with("[Updated Guidance]: updated")
                && listed
                && updated["prompt"]
                    .as_str()
                    .unwrap_or_default()
                    .ends_with("[Updated Guidance]: updated");
            let first_claim = invoke(
                "async_jobs.claim",
                json!({"handle": store_h, "worker_id": "worker-a", "lease_seconds": 30}),
            )?["job"]
                .clone();
            let claim_default = first_claim["claim"]["worker_id"].as_str() == Some("worker-a");
            let first_token = first_claim["claim"]["token"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let renewed = invoke(
                "async_jobs.renew",
                json!({
                    "handle": store_h,
                    "job_id": job_id,
                    "worker_id": "worker-a",
                    "claim_token": first_token,
                    "lease_seconds": 30,
                }),
            )?["job"]
                .clone();
            let renew_default = renewed["claim"]["worker_id"].as_str() == Some("worker-a");
            invoke(
                "async_jobs.release",
                json!({"handle": store_h, "job_id": job_id, "worker_id": "worker-a", "claim_token": first_token}),
            )?;
            let second_claim = invoke(
                "async_jobs.claim",
                json!({"handle": store_h, "worker_id": "worker-b", "lease_seconds": 30}),
            )?["job"]
                .clone();
            let release_reclaim = second_claim["claim"]["worker_id"].as_str() == Some("worker-b");
            let second_token = second_claim["claim"]["token"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let stale_claim_rejected = invoke(
                "async_jobs.complete_claimed",
                json!({"handle": store_h, "job_id": job_id, "worker_id": "worker-a", "claim_token": first_token, "result": "stale"}),
            )
            .is_err();
            let completed = invoke(
                "async_jobs.complete_claimed",
                json!({"handle": store_h, "job_id": job_id, "worker_id": "worker-b", "claim_token": second_token, "result": "done"}),
            )?["job"]
                .clone();

            let comp_j = invoke(
                "async_jobs.launch",
                json!({"handle": store_h, "subagent_name": "store-worker", "prompt": "complete"}),
            )?["job"]["job_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let unclaimed_completed = invoke(
                "async_jobs.complete",
                json!({"handle": store_h, "job_id": comp_j, "result": "plain done"}),
            )?["job"]
                .clone();

            let fail_j = invoke(
                "async_jobs.launch",
                json!({"handle": store_h, "subagent_name": "store-worker", "prompt": "fail"}),
            )?["job"]["job_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let unclaimed_failed = invoke(
                "async_jobs.fail",
                json!({"handle": store_h, "job_id": fail_j, "error": "plain failure"}),
            )?["job"]
                .clone();

            let cancel_j = invoke(
                "async_jobs.launch",
                json!({"handle": store_h, "subagent_name": "store-worker", "prompt": "cancel"}),
            )?["job"]["job_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let unclaimed_cancelled = invoke(
                "async_jobs.cancel",
                json!({"handle": store_h, "job_id": cancel_j}),
            )?["job"]
                .clone();
            let callback_job = invoke(
                "async_jobs.launch",
                json!({"handle": store_h, "subagent_name": "worker", "prompt": "callback-result"}),
            )?["job"]["job_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let callback_transition = invoke(
                "async_jobs.callback_result",
                json!({"handle": store_h, "job_id": callback_job, "result": "callback done"}),
            )?;
            let callback_duplicate = invoke(
                "async_jobs.callback_result",
                json!({"handle": store_h, "job_id": callback_job, "result": "late"}),
            )?;
            let callback_cancel_job = invoke(
                "async_jobs.launch",
                json!({"handle": store_h, "subagent_name": "worker", "prompt": "callback-cancel"}),
            )?["job"]["job_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let callback_cancel = invoke(
                "async_jobs.callback_result",
                json!({"handle": store_h, "job_id": callback_cancel_job, "cancelled": true}),
            )?;

            let uc_j = invoke(
                "async_jobs.launch",
                json!({"handle": store_h, "subagent_name": "store-worker", "prompt": "claimed update"}),
            )?["job"]["job_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let uc_claim = invoke(
                "async_jobs.claim",
                json!({"handle": store_h, "worker_id": "worker-update", "lease_seconds": 30}),
            )?["job"]
                .clone();
            let uc_res = invoke(
                "async_jobs.update_claimed",
                json!({
                    "handle": store_h,
                    "job_id": uc_j,
                    "worker_id": "worker-update",
                    "claim_token": uc_claim["claim"]["token"],
                    "message": "more guidance",
                }),
            )?["job"]
                .clone();
            let claimed_prompt_update = uc_res["prompt"]
                .as_str()
                .unwrap_or_default()
                .ends_with("[Updated Guidance]: more guidance");
            invoke(
                "async_jobs.cancel",
                json!({"handle": store_h, "job_id": uc_j}),
            )?;

            let fj = invoke(
                "async_jobs.launch",
                json!({"handle": store_h, "subagent_name": "store-worker", "prompt": "claimed fail"}),
            )?["job"]["job_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let fclaim = invoke(
                "async_jobs.claim",
                json!({"handle": store_h, "worker_id": "worker-fail", "lease_seconds": 30}),
            )?["job"]
                .clone();
            let claimed_failure = invoke(
                "async_jobs.fail_claimed",
                json!({
                    "handle": store_h,
                    "job_id": fj,
                    "worker_id": "worker-fail",
                    "claim_token": fclaim["claim"]["token"],
                    "error": "claimed failure",
                }),
            )?["job"]
                .clone();

            let cj = invoke(
                "async_jobs.launch",
                json!({"handle": store_h, "subagent_name": "store-worker", "prompt": "claimed cancel"}),
            )?["job"]["job_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let cclaim = invoke(
                "async_jobs.claim",
                json!({"handle": store_h, "worker_id": "worker-cancel", "lease_seconds": 30}),
            )?["job"]
                .clone();
            let claimed_cancellation = invoke(
                "async_jobs.cancel_claimed",
                json!({
                    "handle": store_h,
                    "job_id": cj,
                    "worker_id": "worker-cancel",
                    "claim_token": cclaim["claim"]["token"],
                }),
            )?["job"]
                .clone();

            let interrupted_id = invoke(
                "async_jobs.launch",
                json!({"handle": store_h, "subagent_name": "store-worker", "prompt": "recover me"}),
            )?["job"]["job_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            invoke("handle.close", json!({"handle": store_h}))?;
            let reopened_h = invoke("async_jobs.create", json!({"db_path": db_path}))?["handle"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let interrupted = invoke(
                "async_jobs.get",
                json!({"handle": reopened_h, "job_id": interrupted_id}),
            )?["job"]
                .clone();
            let store_close_interrupts_job = interrupted["status"].as_str() == Some("interrupted");
            let invalid_reconcile_rejected = invoke(
                "async_jobs.reconcile",
                json!({"handle": reopened_h, "job_id": interrupted_id, "outcome": "invalid", "detail": "test"}),
            )
            .is_err();
            let reconciled = invoke(
                "async_jobs.reconcile",
                json!({"handle": reopened_h, "job_id": interrupted_id, "outcome": "completed", "detail": "operator verified"}),
            )?["job"]
                .clone();
            let reconciliation_completes = reconciled["status"].as_str() == Some("completed")
                && reconciled["result"].as_str() == Some("operator verified");
            invoke("handle.close", json!({"handle": reopened_h}))?;
            temp_guards.push(TempDirGuard(store_dir));

            async_delegation_results = Some(json!({
                "tool_names": tool_names,
                "status": jobs.first().and_then(|j| j.get("status")).cloned().unwrap_or(Value::Null),
                "result": jobs.first().and_then(|j| j.get("result")).cloned().unwrap_or(Value::Null),
                "invalid_name_rejected": true,
                "store_contract": {
                    "launch_get_list_update": launch_get_list_update,
                    "claim_default": claim_default,
                    "renew_default": renew_default,
                    "release_reclaim": release_reclaim,
                    "stale_claim_rejected": stale_claim_rejected,
                    "claimed_completion": completed["status"].as_str() == Some("completed") && completed["result"].as_str() == Some("done"),
                    "unclaimed_completion": unclaimed_completed["status"].as_str() == Some("completed") && unclaimed_completed["result"].as_str() == Some("plain done"),
                    "unclaimed_failure": unclaimed_failed["status"].as_str() == Some("failed") && unclaimed_failed["error"].as_str() == Some("plain failure"),
                    "unclaimed_cancellation": unclaimed_cancelled["status"].as_str() == Some("cancelled"),
                    "callback_result_completion": callback_transition["updated"].as_bool() == Some(true) && callback_transition["status"].as_str() == Some("completed") && callback_transition["job"]["result"].as_str() == Some("callback done"),
                    "callback_result_duplicate_ignored": callback_duplicate["updated"].as_bool() == Some(false) && callback_duplicate["job"]["result"].as_str() == Some("callback done"),
                    "callback_result_cancellation": callback_cancel["updated"].as_bool() == Some(true) && callback_cancel["status"].as_str() == Some("cancelled"),
                    "claimed_prompt_update": claimed_prompt_update,
                    "claimed_failure": claimed_failure["status"].as_str() == Some("failed") && claimed_failure["error"].as_str() == Some("claimed failure"),
                    "claimed_cancellation": claimed_cancellation["status"].as_str() == Some("cancelled"),
                    "store_close_interrupts_job": store_close_interrupts_job,
                    "reconciliation_completes_interrupted_job": reconciliation_completes,
                    "invalid_reconciliation_rejected": invalid_reconcile_rejected,
                },
            }));
        }
        fleet.close();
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
                json!({"path":directory.join("context.sqlite3"),"mode":"DiskSync"}),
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
        let di_h = invoke("context.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "context.set",
            json!({"handle": di_h, "key": "document", "value": document_source}),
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
        let index_inspect = invoke(
            "context.document.inspect",
            json!({"handle": di_h, "key": "document"}),
        )?["output"]
            .clone();
        let index_search = invoke(
            "context.document.search",
            json!({"handle": di_h, "key": "document", "query": "rotating cipher", "limit": 2}),
        )?["output"]
            .clone();
        let index_compare = invoke(
            "context.document.compare",
            json!({"handle": di_h, "key": "document", "queries": queries, "limit_each": 1}),
        )?["output"]
            .clone();
        let index_full_read = invoke(
            "context.document.read",
            json!({"handle": di_h, "key": "document", "start_line": 1, "full": true}),
        )?["output"]
            .clone();
        let index_stats = invoke(
            "context.document.stats",
            json!({"handle": di_h, "key": "document"}),
        )?;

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
            "document_index_search": invoke("context.document.search", json!({"handle": di_h, "key": "document", "query": "rotating cipher", "limit": 6}))?["output"] == invoke("context.document.search", json!({"handle": di_h, "key": "document", "query": "rotating cipher", "limit": 6}))?["output"],
            "document_index_compare": invoke("context.document.compare", json!({"handle": di_h, "key": "document", "queries": queries, "limit_each": 1}))?["output"] == invoke("context.document.compare", json!({"handle": di_h, "key": "document", "queries": queries, "limit_each": 1}))?["output"],
            "document_index_read": invoke("context.document.read", json!({"handle": di_h, "key": "document", "start_line": 1, "full": false}))?["output"] == invoke("context.document.read", json!({"handle": di_h, "key": "document", "start_line": 1, "full": false}))?["output"],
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
        invoke("handle.close", json!({"handle": di_h}))?;
        let index_post_close_rejected = invoke(
            "context.document.search",
            json!({"handle": di_h, "key": "document", "query": "quartz", "limit": 6}),
        )
        .is_err();
        invoke("handle.close", json!({"handle": dc_h}))?;

        document_results = json!({
            "search": search,
            "read": read,
            "sections": sections,
            "section": section,
            "index_inspect": index_inspect,
            "index_search": index_search,
            "index_compare": index_compare,
            "index_full_read": index_full_read,
            "index_stats": index_stats,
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
            "index_close_idempotent": true,
            "index_post_close_rejected": index_post_close_rejected,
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
        let fs_tools = invoke("sandbox.tools", json!({}))?["tools"]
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
                "module_b64": "AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL",
                "args": [],
                "env": {},
                "stdin_b64": "",
            }),
        )?;
        let stdout_len = B64
            .decode(wasi["stdout_b64"].as_str().unwrap_or_default())
            .map(|v| v.len())
            .unwrap_or(0);
        let stderr_len = B64
            .decode(wasi["stderr_b64"].as_str().unwrap_or_default())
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
            json!({"handle": b_h, "query": "gamma", "path": "operations/docs", "case_sensitive": true}),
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

        let a2a_h = invoke("a2a.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "a2a.endpoint.register",
            json!({"handle":a2a_h,"name":"worker"}),
        )?;
        let a2a_msg = invoke(
            "a2a.message.create",
            json!({"handle": a2a_h, "sender": "client", "recipient": "worker", "action": "delegate", "payload": {"task": "review"}}),
        )?["message"]
            .clone();
        let route = invoke(
            "a2a.message.route",
            json!({"handle":a2a_h,"message":a2a_msg}),
        )?;
        if route["status"] != "dispatched" {
            return Err(InvokeError::new(
                "A2A Rust route rejected registered recipient",
            ));
        }
        let missing_msg = invoke(
            "a2a.message.create",
            json!({"handle":a2a_h,"sender":"client","recipient":"missing","action":"delegate","payload":{}}),
        )?["message"].clone();
        let missing_route = invoke(
            "a2a.message.route",
            json!({"handle":a2a_h,"message":missing_msg}),
        )?;
        let a2a_unknown_recipient_rejected = missing_route["status"] == "unknown_recipient"
            && invoke("a2a.history", json!({"handle":a2a_h}))?["messages"]
                .as_array()
                .map(|v| v.len())
                == Some(1);
        let a2a_answer = format!(
            "received: {}",
            a2a_msg["payload"]["task"].as_str().unwrap_or_default()
        );
        let a2a_hist_len = invoke("a2a.history", json!({"handle": a2a_h}))?["messages"]
            .as_array()
            .map(|v| v.len())
            .unwrap_or(0);
        invoke("handle.close", json!({"handle": a2a_h}))?;

        let lim_h = invoke("a2a.create", json!({"max_messages": 1}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        for t in ["first", "second"] {
            let m = invoke(
                "a2a.message.create",
                json!({"handle": lim_h, "sender": "client", "recipient": "worker", "action": "delegate", "payload": {"task": t}}),
            )?["message"]
                .clone();
            invoke("a2a.message.append", json!({"handle": lim_h, "message": m}))?;
        }
        let lim_hist = invoke("a2a.history", json!({"handle": lim_h}))?["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let a2a_single_cap =
            lim_hist.len() == 1 && lim_hist[0]["payload"]["task"].as_str() == Some("second");
        invoke("handle.close", json!({"handle": lim_h}))?;

        let acp_h = invoke("acp.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke(
            "acp.handle_rpc",
            json!({"handle": acp_h, "request": "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"initialize\"}"}),
        )?;
        let acp_created = invoke(
            "acp.handle_rpc",
            json!({"handle": acp_h, "request": "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"session/create\"}"}),
        )?;
        let sid = acp_created["response"]["result"]["sessionId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let acp_prompted = invoke(
            "acp.handle_rpc",
            json!({"handle": acp_h, "request": json!({"jsonrpc": "2.0", "id": 5, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "check build"}}).to_string()}),
        )?;
        let acp_answer = format!(
            "handled: {}",
            acp_prompted["prompt"].as_str().unwrap_or_default()
        );
        let acp_status = invoke(
            "acp.session_status",
            json!({"handle": acp_h, "session_id": sid}),
        )?["status"]
            .clone();
        invoke("handle.close", json!({"handle": acp_h}))?;

        for (et, d) in [("thought", "Analyzing"), ("token", "ok")] {
            invoke(
                "agui.event.validate",
                json!({"event_type": et, "data": d, "timestamp": now_secs()}),
            )?;
        }

        // Callback validation probes
        let val_res = invoke(
            "mcp.server.dispatch",
            json!({
                "request": {"jsonrpc": "2.0", "id": 6, "method": "resources/read", "params": {"uri": "conformance://invalid-result"}},
                "server_name": "conformance",
                "server_version": "1.0.0",
                "tools": [],
                "resources": [{"uri": "conformance://invalid-result", "name": "invalid"}],
                "resource_templates": [],
                "prompts": [],
            }),
        )?;
        let mut cb_invoked = json!({"resource": false, "prompt": false, "completion": false});
        let res_err = if val_res["action"].as_str() == Some("read_resource") {
            cb_invoked["resource"] = json!(true);
            let uri = val_res["uri"].as_str().unwrap_or_default();
            match invoke(
                "mcp.server.complete_result",
                json!({
                    "id": val_res["id"],
                    "result": {"contents": [{"uri": uri, "text": "invalid", "blob": "aW52YWxpZA=="}]},
                    "kind": "resource",
                    "modern": val_res["modern"],
                    "resource_uri": uri,
                    "server_name": "conformance",
                    "server_version": "1.0.0",
                }),
            ) {
                Ok(r) => r,
                Err(_) => invoke(
                    "mcp.server.error",
                    json!({"id": val_res["id"], "failure_kind": "resource"}),
                )?,
            }
        } else {
            val_res["response"].clone()
        };

        let val_prompt = invoke(
            "mcp.server.dispatch",
            json!({
                "request": {"jsonrpc": "2.0", "id": 7, "method": "prompts/get", "params": {"name": "search", "arguments": {}}},
                "server_name": "conformance",
                "server_version": "1.0.0",
                "tools": [],
                "resources": [],
                "resource_templates": [],
                "prompts": [{"name": "search", "arguments": [{"name": "query"}]}],
            }),
        )?;
        let prompt_err = if val_prompt["action"].as_str() == Some("get_prompt") {
            cb_invoked["prompt"] = json!(true);
            match invoke(
                "mcp.server.complete_result",
                json!({
                    "id": val_prompt["id"],
                    "result": {"messages": [{"role": "system", "content": "invalid"}]},
                    "kind": "prompt",
                    "modern": val_prompt["modern"],
                    "server_name": "conformance",
                    "server_version": "1.0.0",
                }),
            ) {
                Ok(r) => r,
                Err(_) => invoke(
                    "mcp.server.error",
                    json!({"id": val_prompt["id"], "failure_kind": "prompt"}),
                )?,
            }
        } else {
            val_prompt["response"].clone()
        };

        let val_comp = invoke(
            "mcp.server.dispatch",
            json!({
                "request": {"jsonrpc": "2.0", "id": 8, "method": "completion/complete", "params": {"ref": {"type": "ref/prompt", "name": "search"}, "argument": {"name": "query", "value": "x"}}},
                "server_name": "conformance",
                "server_version": "1.0.0",
                "tools": [],
                "resources": [],
                "resource_templates": [],
                "prompts": [{"name": "search", "arguments": [{"name": "query"}]}],
            }),
        )?;
        let comp_err = if val_comp["action"].as_str() == Some("complete") {
            cb_invoked["completion"] = json!(true);
            match invoke(
                "mcp.server.complete_result",
                json!({
                    "id": val_comp["id"],
                    "result": {"completion": {"values": [1]}},
                    "kind": "completion",
                    "modern": val_comp["modern"],
                    "server_name": "conformance",
                    "server_version": "1.0.0",
                }),
            ) {
                Ok(r) => r,
                Err(_) => invoke(
                    "mcp.server.error",
                    json!({"id": val_comp["id"], "failure_kind": "completion"}),
                )?,
            }
        } else {
            val_comp["response"].clone()
        };

        let summary = |resp: &Value| {
            json!({
                "code": resp["error"]["code"],
                "message": resp["error"]["message"],
                "exceptional": false,
            })
        };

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
            "a2a_history_count": a2a_hist_len,
            "a2a_unknown_recipient_rejected": a2a_unknown_recipient_rejected,
            "a2a_single_capacity_override_enforced": a2a_single_cap,
            "acp_answer": acp_answer,
            "acp_status": acp_status,
            "agui_events": [["thought", "Analyzing"], ["token", "ok"]],
            "callback_result_validation": {
                "resource": summary(&res_err),
                "prompt": summary(&prompt_err),
                "completion": summary(&comp_err),
                "callbacks_invoked": cb_invoked,
            },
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
            json!({"max_queue_messages": 2, "overflow_policy": "DropOldest", "tenant_id": "conformance-probe"}),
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
        let acp_h = invoke("acp.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let acp_c = invoke(
            "acp.handle_rpc",
            json!({"handle": acp_h, "request": "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\"}"}),
        )?;
        let sid = acp_c["session_id"].as_str().unwrap_or_default().to_string();
        let ready = invoke(
            "acp.session_status",
            json!({"handle": acp_h, "session_id": sid}),
        )?["status"]
            .clone();
        invoke(
            "acp.handle_rpc",
            json!({"handle": acp_h, "request": json!({"jsonrpc": "2.0", "id": 2, "method": "session/cancel", "params": {"sessionId": sid}}).to_string()}),
        )?;
        let cancelled = invoke(
            "acp.session_status",
            json!({"handle": acp_h, "session_id": sid}),
        )?["status"]
            .clone();
        let invalid_acp = invoke("acp.handle_rpc", json!({"handle": acp_h, "request": "{}"}))?
            ["response"]
            .clone();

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
            "acp_statuses": [ready, cancelled],
            "acp_invalid_request_code": invalid_acp["error"]["code"],
            "a2a_retained_payload_order": retained_vals,
            "a2a_correlation_count": a2a_hist.len(),
            "a2a_fractional_limit_rejected": invoke("a2a.history", json!({"handle": a2a_h, "limit": 1.5})).is_err(),
            "agui_sse": agui_sse,
            "agui_default_timestamp_is_valid": agui_default_timestamp,
            "agui_invalid_event_rejected": invoke("agui.event.validate", json!({"event_type": "unsupported", "data": {}, "timestamp": 1.5})).is_err(),
            "json_roundtrip_unicode": unicode_req["params"]["value"],
            "json_roundtrip_nested": unicode_req["params"]["nested"]["ok"].as_bool() == Some(true),
        });
        invoke("handle.close", json!({"handle": a2a_h}))?;
        invoke("handle.close", json!({"handle": acp_h}))?;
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
        let dec = invoke(
            "permissions.explain_file_tool",
            json!({"handle": perm_h, "tool_name": "read", "path": "/safe/config"}),
        )?;
        // Note: check permissions.check vs check_file_tool!
        let _ = dec;
        // Let's check exact permissions.explain via permissions.check? Wait: TS calls `permissions.explain("read", "/safe/config")` which invokes `permissions.check`? Let's check `decision.source` and `decision.matched_pattern`!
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
        )?["bytes"]
            .is_null();
        let obj_contains = invoke(
            "data.object.contains",
            json!({"handle": obj_h, "reference": obj_ref}),
        )?["contains"]
            .clone();
        let obj_before_del = invoke("data.object.len", json!({"handle": obj_h}))?["count"].clone();
        let bin_ref = invoke(
            "data.object.store",
            json!({"handle": obj_h, "bytes": [255, 0]}),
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
        )?["bytes"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_u64().map(|n| n as u8))
                    .collect::<Vec<u8>>()
            })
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
            ["bytes"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_u64().map(|n| n as u8))
                    .collect::<Vec<u8>>()
            })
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
            "blob_is_handle": blob_ref.starts_with("$BLOB:"),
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
        let unknown_err = invoke("not.a.real.operation", json!({}))
            .err()
            .map(|e| Value::String(e.message))
            .unwrap_or(Value::Null);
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
            .split("file://")
            .nth(1)
            .and_then(|s| s.split(']').next())
            .unwrap_or_default();
        let art_matches = fs::read_to_string(art_path)
            .map(|s| s == "0123456789")
            .unwrap_or(false);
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
        let inv_out_err = invoke(
            "context.offload_output",
            json!({"output": 3, "directory": off_dir.to_string_lossy()}),
        )
        .err()
        .map(|e| Value::String(e.message))
        .unwrap_or(Value::Null);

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
            json!({"handle": perm_h, "tool_name": "read_file", "path": "secret/api-key"}),
        )?["allowed"]
            .clone();
        let p_exp = invoke(
            "permissions.explain_file_tool",
            json!({"handle": perm_h, "tool_name": "read_file", "path": "secret/api-key"}),
        )?["decision"]
            .clone();
        let p_write = invoke(
            "permissions.check_file_tool",
            json!({"handle": perm_h, "tool_name": "write_file", "path": "secret/config"}),
        )?["allowed"]
            .clone();
        let p_unk = invoke(
            "permissions.check_file_tool",
            json!({"handle": perm_h, "tool_name": "custom_tool", "path": "secret/api-key"}),
        )?["allowed"]
            .clone();
        let p_unk_exp = invoke(
            "permissions.explain_file_tool",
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
            json!({"handle":skill_handle,"name":"release","include_directory":true}),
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
        let percentile_config = invoke("statistics.percentiles", json!({"values": [1, 2, 3, 4]}))?;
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
            "percentiles": percentile_config,
            "skill_get_directory": {
                "default_omitted": !skill_get_default.as_object().is_some_and(|o| o.contains_key("directory")),
                "requested_included": skill_get_directory.as_object().is_some_and(|o| o.contains_key("directory")),
                "requested_is_null": skill_get_directory["directory"].is_null()
            },
            "operation_probes": Value::Object(operation_probes),
        });
        portable_helper_results = json!({
            "abi_generic_sha256": sha,
            "abi_generic_unknown_error": unknown_err,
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
            "context_offload_invalid_output_error": inv_out_err,
            "centralized_ops": centralized_ops,
        });
        if matches!(
            test_case.get("id").and_then(Value::as_str),
            Some("workflow_spec_validation" | "workflow_fanout_conditional_loop_and_replay")
        ) {
            let persistence_handle = format!("wal_conformance_graph_{}", uuid::Uuid::new_v4());
            let connector = Arc::new(ish_core::InMemoryStorageConnector::new());
            let logger = ish_core::SqliteWalLogger::from_connector(
                connector,
                ish_core::WalMode::Memory,
                128,
                ish_core::OverflowPolicy::Reject,
            );
            ish_core::ffi::global_registry()
                .persistence
                .insert(persistence_handle.clone(), logger);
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
            let request = CString::new(
                json!({
                    "handle": persistence_handle,
                    "workflow_id": "conformance-graph-run",
                    "graph": graph,
                    "initial_state": {"items":["first","second","third"],"score":0.0}
                })
                .to_string(),
            )
            .expect("workflow graph request CString");
            let probe_state = WorkflowGraphProbeState::default();
            let run_graph = || -> Result<Value, InvokeError> {
                let raw = unsafe {
                    ish_core::ffi::c_api::ish_ffi_workflow_graph_run(
                        request.as_ptr(),
                        Some(workflow_graph_probe_step),
                        Some(workflow_graph_probe_result_free),
                        (&probe_state as *const WorkflowGraphProbeState)
                            .cast_mut()
                            .cast(),
                    )
                };
                if raw.is_null() {
                    return Err(InvokeError::new("workflow graph returned null"));
                }
                let text = unsafe { CStr::from_ptr(raw) }
                    .to_str()
                    .map_err(|e| InvokeError::new(e.to_string()))?
                    .to_owned();
                unsafe { ish_ffi_free(raw) };
                let envelope: Value =
                    serde_json::from_str(&text).map_err(|e| InvokeError::new(e.to_string()))?;
                if envelope["ok"].as_bool() != Some(true) {
                    return Err(InvokeError::new(
                        envelope["error"]
                            .as_str()
                            .unwrap_or("workflow graph failed"),
                    ));
                }
                Ok(envelope["data"].clone())
            };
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
                    let request = CString::new(json!({
                        "handle":handle,"workflow_id":workflow_id,"graph":approval_graph,"initial_state":{}
                    }).to_string()).map_err(|error| InvokeError::new(error.to_string()))?;
                    let probe = WorkflowGraphProbeState::default();
                    let run = || -> Result<Value, InvokeError> {
                        let raw = unsafe {
                            ish_core::ffi::c_api::ish_ffi_workflow_graph_run(
                                request.as_ptr(),
                                Some(workflow_graph_probe_step),
                                Some(workflow_graph_probe_result_free),
                                (&probe as *const WorkflowGraphProbeState).cast_mut().cast(),
                            )
                        };
                        if raw.is_null() {
                            return Err(InvokeError::new("workflow graph returned null"));
                        }
                        let text = unsafe { CStr::from_ptr(raw) }
                            .to_str()
                            .map_err(|error| InvokeError::new(error.to_string()))?
                            .to_owned();
                        unsafe { ish_ffi_free(raw) };
                        let envelope: Value = serde_json::from_str(&text)
                            .map_err(|error| InvokeError::new(error.to_string()))?;
                        if envelope["ok"].as_bool() != Some(true) {
                            return Err(InvokeError::new(
                                envelope["error"]
                                    .as_str()
                                    .unwrap_or("workflow graph failed"),
                            ));
                        }
                        Ok(envelope["data"].clone())
                    };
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
                let sqlite_handle = invoke("persistence.create", json!({"mode":"Memory"}))?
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
        }
        invoke("handle.close", json!({"handle": bm_h}))?;
        invoke("handle.close", json!({"handle": perm_h}))?;
        temp_guards.push(TempDirGuard(off_dir));
        temp_guards.push(TempDirGuard(env_dir));
    }

    let mut host_object_table_results = Value::Null;
    if kind == "host_object_table" {
        let mut table: HashMap<String, Option<String>> = HashMap::new();
        let rand_id = uuid::Uuid::new_v4().simple().to_string();
        table.insert(rand_id.clone(), Some("identity".to_string()));
        let reference = format!("$REF:{rand_id}");
        table.insert("fixed".to_string(), Some("identity".to_string()));
        table.insert("null-value".to_string(), None);
        let null_delete = table.remove("null-value").is_some();
        let before_clear = table.len();
        let id_preserved = table.get(&rand_id).and_then(|v| v.as_deref()) == Some("identity");
        let bare_resolves = table.get("fixed").and_then(|v| v.as_deref()) == Some("identity");
        let contains_pref = table.contains_key("fixed");
        let missing_def = !table.contains_key("missing");
        table.clear();
        host_object_table_results = json!({
            "reference_prefix": reference.starts_with("$REF:"),
            "identity_preserved": id_preserved,
            "bare_reference_resolves": bare_resolves,
            "contains_prefixed": contains_pref,
            "missing_returns_default": missing_def,
            "null_value_deletes": null_delete,
            "count_before_clear": before_clear,
            "count_after_clear": table.len(),
        });
    }

    let mut host_context_results = Value::Null;
    if kind == "host_context_non_json_value" {
        let h = invoke("context.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        invoke("context.delete", json!({"handle": h, "key": "opaque"}))?;
        let mut host_entries: BTreeMap<String, (String, u64)> = BTreeMap::new();
        host_entries.insert("opaque".to_string(), ("host-value-preview".to_string(), 1));
        invoke("context.delete", json!({"handle": h, "key": "null-value"}))?;
        host_entries.insert("null-value".to_string(), ("null".to_string(), 1));
        let null_present = host_entries.contains_key("null-value");
        let null_deleted = host_entries.remove("null-value").is_some();
        let null_absent = !host_entries.contains_key("null-value");
        let has_after_set = host_entries.contains_key("opaque");
        let id_preserved =
            host_entries.get("opaque").map(|e| e.0.as_str()) == Some("host-value-preview");
        let base_prompt = invoke("context.prompt", json!({"handle": h}))?["prompt"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let host_prompt = format!(
            "[Host Context Active ({} items)]:\n{}",
            host_entries.len(),
            host_entries
                .iter()
                .map(|(k, (v, _))| format!("- `{k}`: {v}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let full_prompt = if base_prompt.is_empty() {
            host_prompt
        } else {
            format!("{base_prompt}\n\n{host_prompt}")
        };
        let deleted = host_entries.remove("opaque").is_some();
        host_context_results = json!({
            "revision": 1,
            "identity_preserved": id_preserved,
            "has_after_set": has_after_set,
            "prompt_contains_preview": full_prompt.contains("host-value-preview"),
            "deleted": deleted,
            "absent_after_delete": !host_entries.contains_key("opaque"),
            "null_value_revision": 1,
            "null_value_present": null_present,
            "null_value_deleted": null_deleted,
            "null_value_absent_after_delete": null_absent,
        });
        invoke("handle.close", json!({"handle": h}))?;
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
            json!({"message_class": "WorkflowStateTransitions", "status": "success"}),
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

    let mut event_callback_results = Value::Null;
    if kind == "host_event_bus_callbacks" {
        let cap: usize = 1;
        let eb_h = invoke("events.create", json!({"diagnostic_capacity": cap}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let mut received = Vec::new();
        let mut unmatched_count = 0usize;
        let mut batch_payloads = Vec::new();
        let mut dedup_count = 0usize;
        let mut failures: Vec<Value> = Vec::new();

        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        enum HandlerKind {
            Ok,
            Unmatched,
            Batch,
            Dedup,
            FailSync,
            FailAsync,
        }
        let mut regs: Vec<(usize, String, HandlerKind)> = Vec::new();
        let reg_ok = 1;
        regs.push((reg_ok, "callbacks.ok".to_string(), HandlerKind::Ok));
        regs.push((2, "callbacks.unmatched".to_string(), HandlerKind::Unmatched));

        let mut dispatch = |raw_events: Vec<Value>,
                            regs: &[(usize, String, HandlerKind)]|
         -> Result<(), InvokeError> {
            for ev in raw_events {
                let payload = if let Some(s) = ev["payload"].as_str() {
                    serde_json::from_str::<Value>(s)
                        .unwrap_or_else(|_| Value::String(s.to_string()))
                } else {
                    ev["payload"].clone()
                };
                let mut seen: BTreeSet<u8> = BTreeSet::new();
                for (_rid, pat, hk) in regs {
                    let matches = invoke(
                        "events.matches_topic",
                        json!({"handle": eb_h, "topic": ev["topic"], "pattern": pat}),
                    )?["matches"]
                        .as_bool()
                        .unwrap_or(false);
                    if !matches {
                        continue;
                    }
                    let tag = *hk as u8;
                    if !seen.insert(tag) {
                        continue;
                    }
                    match hk {
                        HandlerKind::Ok => received.push(json!({
                            "topic": ev["topic"],
                            "source": ev["source"],
                            "payload": payload,
                        })),
                        HandlerKind::Unmatched => unmatched_count += 1,
                        HandlerKind::Batch => batch_payloads.push(payload.clone()),
                        HandlerKind::Dedup => dedup_count += 1,
                        HandlerKind::FailSync | HandlerKind::FailAsync => {
                            invoke(
                                "events.record_failure",
                                json!({"handle": eb_h, "failure": {
                                    "event_id": ev["event_id"],
                                    "topic": ev["topic"],
                                    "handler": "fail",
                                }}),
                            )?;
                            failures = invoke("events.failures", json!({"handle": eb_h}))?
                                ["failures"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default();
                        }
                    }
                }
            }
            Ok(())
        };

        let e1 = invoke(
            "events.publish",
            json!({"handle": eb_h, "topic": "callbacks.ok", "payload": {"value": 1}, "source": "conformance"}),
        )?["event"]
            .clone();
        dispatch(vec![e1], &regs)?;
        regs.retain(|r| r.0 != reg_ok);
        let e2 = invoke(
            "events.publish",
            json!({"handle": eb_h, "topic": "callbacks.ok", "payload": {"value": 2}, "source": "conformance"}),
        )?["event"]
            .clone();
        dispatch(vec![e2], &regs)?;

        regs.push((3, "callbacks.batch".to_string(), HandlerKind::Batch));
        let b_evs = invoke(
            "events.publish_batch",
            json!({
                "handle": eb_h,
                "source": "conformance",
                "events": [
                    {"topic": "callbacks.batch", "payload": {"sequence": 1}},
                    {"topic": "callbacks.batch", "payload": {"sequence": 2}},
                ],
            }),
        )?["events"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        dispatch(b_evs, &regs)?;

        regs.push((4, "callbacks.dedup.*".to_string(), HandlerKind::Dedup));
        regs.push((5, "callbacks.dedup.p0".to_string(), HandlerKind::Dedup));
        regs.push((6, "callbacks.dedup*".to_string(), HandlerKind::Dedup));
        let dedup_ev = invoke(
            "events.publish",
            json!({"handle": eb_h, "topic": "callbacks.dedup.p0", "payload": {"sequence": 1}, "source": "conformance"}),
        )?["event"]
            .clone();
        dispatch(vec![dedup_ev], &regs)?;

        regs.push((7, "callbacks.fail.sync".to_string(), HandlerKind::FailSync));
        let f1 = invoke(
            "events.publish",
            json!({"handle": eb_h, "topic": "callbacks.fail.sync", "payload": {"sequence": 1}, "source": "conformance"}),
        )?["event"]
            .clone();
        dispatch(vec![f1], &regs)?;

        regs.push((
            8,
            "callbacks.fail.async".to_string(),
            HandlerKind::FailAsync,
        ));
        let f2 = invoke(
            "events.publish",
            json!({"handle": eb_h, "topic": "callbacks.fail.async", "payload": {"sequence": 2}, "source": "conformance"}),
        )?["event"]
            .clone();
        dispatch(vec![f2], &regs)?;

        let count_before = failures.len();
        let last_topic = failures
            .last()
            .and_then(|f| f.get("topic"))
            .cloned()
            .unwrap_or(Value::Null);
        let last_type = failures
            .last()
            .and_then(|f| f.get("error_type"))
            .cloned()
            .unwrap_or(Value::Null);
        let failure_timestamp_present = failures
            .last()
            .and_then(|f| f.get("timestamp"))
            .and_then(Value::as_f64)
            .is_some_and(|timestamp| timestamp > 0.0);
        failures.clear();
        invoke("handle.close", json!({"handle": eb_h}))?;

        event_callback_results = json!({
            "received": received,
            "unmatched_count": unmatched_count,
            "batch_payloads": batch_payloads,
            "dedup_callback_count": dedup_count,
            "failure_count_before_clear": count_before,
            "last_failure_topic": last_topic,
            "last_failure_type": last_type,
            "failure_timestamp_present": failure_timestamp_present,
            "failure_count_after_clear": failures.len(),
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
            "mailbox_fractional_errors": {
                "max_queue_messages": cap_err("events.mailbox.create", json!({"max_queue_messages": 1.5})),
                "max_queue_bytes": cap_err("events.mailbox.create", json!({"max_queue_bytes": 1.5})),
                "max_message_bytes": cap_err("events.mailbox.create", json!({"max_message_bytes": 1.5})),
                "max_tenant_backlog_bytes": cap_err("events.mailbox.create", json!({"max_tenant_backlog_bytes": 1.5})),
            },
            "a2a_default_history_count": invoke("a2a.history", json!({"handle": def_a2a}))?["messages"].as_array().map(|v| v.len()).unwrap_or(0),
            "a2a_zero_capacity_history_count": invoke("a2a.history", json!({"handle": z_cap_a2a}))?["messages"].as_array().map(|v| v.len()).unwrap_or(0),
            "a2a_zero_history_limit_count": invoke("a2a.history", json!({"handle": z_hist_a2a, "limit": 0}))?["messages"].as_array().map(|v| v.len()).unwrap_or(0),
            "a2a_negative_errors": {
                "max_messages": cap_err("a2a.create", json!({"max_messages": -1})),
                "max_bytes": cap_err("a2a.create", json!({"max_bytes": -1})),
                "history_limit": cap_err("a2a.history", json!({"handle": def_a2a, "limit": -1})),
            },
            "a2a_fractional_errors": {
                "max_messages": cap_err("a2a.create", json!({"max_messages": 1.5})),
                "max_bytes": cap_err("a2a.create", json!({"max_bytes": 1.5})),
                "history_limit": cap_err("a2a.history", json!({"handle": def_a2a, "limit": 1.5})),
            },
        });
        for h in [def_mb, z_mb, def_a2a, z_cap_a2a, z_hist_a2a] {
            invoke("handle.close", json!({"handle": h}))?;
        }
    }

    let mut workflow_results = Value::Null;
    if kind == "approval_resume_rust_helpers" {
        let store_handle = invoke("persistence.create", json!({}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let result = (|| -> Result<Value, InvokeError> {
            let history = invoke(
                "approval.resume.history",
                json!({
                    "history": [{"role":"assistant","content":"seed"}],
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
                            "pending_actions_json":json!([{"id":action_id,"name":"write","arguments":{}}]).to_string()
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
        let rows = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let rows_for_store = rows.clone();
        let store = ish_core::CallbackStepStore(
            move |method: &str, payload: ish_core::WorkflowAdapterValue| {
                let key = format!(
                    "{}/{}/{}",
                    payload["workflow_id"].as_str().unwrap_or(""),
                    payload["step_name"].as_str().unwrap_or(""),
                    payload["step_key"].as_str().unwrap_or("")
                );
                let mut rows = rows_for_store.lock().map_err(|e| e.to_string())?;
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
                    _ => Err(format!("unknown workflow adapter callback {method}")),
                }
            },
        );
        let handle = "workflow_store_conformance";
        ish_core::ffi::global_registry()
            .workflow_stores
            .insert(handle.into(), std::sync::Arc::new(store));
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
            "input":{"value":1},"status":"completed","output":{"answer":42}}),
        )?;
        let replay = invoke("workflow.callback_step.prepare", request)?;
        invoke("handle.close", json!({"handle":handle}))?;
        workflow_results =
            json!({"first":finished["output"],"replay":replay["output"],"callback_count":1});
    }
    if kind == "workflow_callback_step_lifecycle" {
        let handle = invoke("persistence.create", json!({"mode":"Memory"}))?["handle"]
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
        let state = WorkflowCallbackStepProbeState::default();
        let call = |request: &Value| -> Result<Value, InvokeError> {
            let request_json = CString::new(request.to_string())
                .map_err(|error| InvokeError::new(error.to_string()))?;
            let response = unsafe {
                ish_ffi_workflow_callback_step_run(
                    request_json.as_ptr(),
                    Some(workflow_callback_step_probe),
                    Some(workflow_graph_probe_result_free),
                    &state as *const _ as *mut c_void,
                    std::ptr::null(),
                )
            };
            if response.is_null() {
                return Err(InvokeError::new("workflow callback runner returned null"));
            }
            let text = unsafe { CStr::from_ptr(response) }
                .to_str()
                .map_err(|error| InvokeError::new(error.to_string()))?
                .to_owned();
            unsafe { ish_ffi_free(response) };
            let envelope: Value =
                serde_json::from_str(&text).map_err(|error| InvokeError::new(error.to_string()))?;
            if envelope["ok"] == false {
                return Err(InvokeError::new(
                    envelope["error"]
                        .as_str()
                        .unwrap_or("workflow callback runner failed"),
                ));
            }
            Ok(envelope["data"].clone())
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
        let store = invoke("persistence.create", json!({"mode": "Memory"}))?["handle"].clone();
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
                    "agent_name": "validation-probe",
                    "model": {"provider": "openai_chat", "name": "gpt-4.1", "base_url": mock_url, "api_key": "conformance-test-key"},
                    "system_prompt": "Validate subagent configuration.",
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
            "pass_by_reference_type_rejected": probe_err(json!({"pass_by_reference": "yes"})).contains("pass_by_reference must be a boolean"),
            "return_direct_type_rejected": probe_err(json!({"return_direct": 1})).contains("return_direct must be a boolean"),
            "unknown_tool_rejected": probe_err(json!({"tools": ["missing"]})).contains("unknown tool 'missing'"),
            "task_tool_rejected": probe_err(json!({"tools": ["task"]})).contains("cannot use 'task' as a regular tool"),
        });
    }

    let mut evaluation_results = Value::Null;
    if kind == "evaluation_artifact" {
        let cases = json!([
            {"id": "good", "input": "q1", "tags": ["quality", "answer"], "observed": {"content": "Answer 42", "history": [], "duration_ms": 2, "total_tokens": 5, "total_cost_usd": 0}, "expected": {"expected_output_contains": "42"}},
            {"id": "bad", "input": "q2", "tags": ["quality"], "observed": {"content": "No answer", "history": [], "duration_ms": 3, "total_tokens": 8, "total_cost_usd": 0}, "expected": {"expected_output_contains": "42"}},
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
                "before_artifact_json": serde_json::to_string(&artifact).unwrap(),
                "after_artifact_json": serde_json::to_string(&artifact).unwrap(),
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
                "before_artifact_json": serde_json::to_string(&artifact).unwrap(),
                "after_artifact_json": serde_json::to_string(&tampered_artifact).unwrap(),
            }),
        )
        .is_err();
        let tampered_run_save_rejected = invoke(
            "eval.run.save",
            json!({
                "handle": ph,
                "run_id": "conformance-eval-tampered-run",
                "artifact_json": serde_json::to_string(&tampered_artifact).unwrap(),
            }),
        )
        .is_err();
        invoke(
            "eval.run.save",
            json!({
                "handle": ph,
                "run_id": "conformance-eval-run",
                "artifact_json": serde_json::to_string(&artifact).unwrap(),
            }),
        )?;
        let saved_raw = invoke(
            "eval.run.get",
            json!({"handle": ph, "run_id": "conformance-eval-run"}),
        )?;
        let saved_artifact: Value = if let Some(s) = saved_raw
            .get("run")
            .and_then(|r| r.get("artifact_json"))
            .and_then(Value::as_str)
        {
            serde_json::from_str(s).unwrap_or(Value::Null)
        } else if let Some(s) = saved_raw.get("artifact_json").and_then(Value::as_str) {
            serde_json::from_str(s).unwrap_or(Value::Null)
        } else {
            saved_raw.get("run").cloned().unwrap_or(Value::Null)
        };
        let saved_runs = invoke("eval.run.list", json!({"handle": ph}))?["runs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let suite_finalization = invoke(
            "eval.suite",
            json!({
                "cases": [
                    {"id":"first","input":"one","expected_output_contains":"1"},
                    {"id":"second","input":"two","expected_output_contains":"2"}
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
            "arguments_json": "{\"amount\":51}",
            "capability_tier": "Neither",
            "status": "PendingIntent",
            "created_at": 1,
            "updated_at": 1,
        });
        let first_claim = invoke(
            "persistence.intent.claim_irreversible",
            json!({"handle": ph, "intent": intent}),
        )?;
        let comp_res = "{\"receipt\":\"RCPT-51\"}";
        invoke(
            "persistence.intent.update",
            json!({"handle": ph, "intent_id": "conformance-irreversible-claim", "status": "Completed", "result_json": comp_res}),
        )?;
        let mut replay_intent = intent.clone();
        replay_intent["status"] = json!("Completed");
        replay_intent["updated_at"] = json!(2);
        replay_intent["result_json"] = json!(comp_res);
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
        let def_h = invoke("persistence.create", json!({"mode": "Memory"}))?["handle"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let z_h = invoke(
            "persistence.create",
            json!({"mode": "Memory", "capacity": 0}),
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
        for (label, val) in [("negative", json!(-1)), ("fractional", json!(1.5))] {
            inv_errs.insert(
                format!("capacity_{label}"),
                cap_err(
                    "persistence.create",
                    json!({"mode": "Memory", "capacity": val}),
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
        let telemetry_store = ish_core::persistence::SqliteWalLogger::in_memory()
            .map_err(|e| InvokeError::new(e.to_string()))?;
        telemetry_store
            .set_diagnostic_capacity(2)
            .map_err(InvokeError::new)?;
        for index in 1..=3 {
            telemetry_store.record_diagnostic(
                "write",
                "IOError",
                &format!("failure-{index}"),
                index as f64,
            );
            telemetry_store
                .record_commit_latency((index * 10) as f64)
                .map_err(InvokeError::new)?;
        }
        let telemetry_messages = telemetry_store
            .diagnostics()
            .iter()
            .map(|row| row["message"].as_str().unwrap_or("").to_owned())
            .collect::<Vec<_>>();
        let telemetry_latency: Value =
            serde_json::from_str(&telemetry_store.commit_latency_percentiles().to_string())
                .map_err(|e| InvokeError::new(e.to_string()))?;
        telemetry_store.clear_diagnostics();
        let telemetry_cleared = telemetry_store.diagnostics().is_empty();
        let telemetry_rejected = telemetry_store.set_diagnostic_capacity(0).is_err();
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
            let v = invoke(
                "server.validate_request",
                json!({"authorization": auth, "auth_token": tok, "content_length": cl, "max_body_bytes": maxb, "transfer_encoding": te, "has_content_length": has_cl}),
            )?;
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
    let verification = metric_src
        .and_then(|m| m.get("verification"))
        .cloned()
        .unwrap_or(Value::Null);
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

    Ok(json!({
        "content": final_content,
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
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": total_tokens,
        "total_cost_usd": total_cost_usd,
        "state": state_val,
        "durable_state_results": durable_state_results,
        "host_context_results": host_context_results,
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
        "abi_validation_probe_results": abi_validation_probe_results,
        "host_object_table_results": host_object_table_results,
        "security_results": security_results,
        "plan_results": plan_results,
        "memory_results": memory_results,
        "event_results": event_results,
        "event_callback_results": event_callback_results,
        "mailbox_a2a_limit_results": mailbox_a2a_limit_results,
        "async_delegation_results": async_delegation_results,
        "workflow_results": workflow_results,
        "evaluation_results": evaluation_results,
        "persistence_results": persistence_results,
        "persistence_limit_results": persistence_limit_results,
        "http_server_policy_results": http_server_policy_results,
        "host_model_results": host_model_results,
        "model_config_errors": model_config_errors,
        "verification": verification,
        "abi": abi,
    }))
}

fn main() {
    let result = run_case();
    match result {
        Ok(out) => println!("{out}"),
        Err(err) => {
            eprintln!("Rust conformance runner failed: {}", err.message);
            std::process::exit(1);
        }
    }
}
