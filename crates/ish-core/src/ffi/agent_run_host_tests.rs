//! Completion-mode `agent.run` extras: staged host tools (handlers bit 8), a host speculative
//! draft model (bit 16) and the typed error details of the run error envelope.

use super::c_api::*;
use super::completion::*;
use super::{agent_run_error_envelope, ish_ffi_free, IshCancellationToken};
use crate::runner::{
    ApprovalRequiredDetails, BudgetExceededDetails, CoreRunnerError, GuardrailViolationDetails,
    HostHandleAccessError, ModelUsageError, RunnerCheckpointError, SourceRegisterResolutionError,
    ToolDispatchError,
};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};

/// Scripted host: records every request and answers it from a fresh thread.
#[derive(Default)]
struct Host {
    log: Mutex<Vec<(String, Value)>>,
    /// `(stage, error text)`: that stage is failed with `ish_ffi_callback_fail`.
    fail_stage: Option<(&'static str, &'static str)>,
    /// `(stage, text)`: that stage is completed with this text.
    stage_reply: Option<(&'static str, &'static str)>,
    /// Token count the scripted model reports (budget tests).
    model_tokens: u64,
    /// The session history `get_session_history` returns (host persistence tests).
    persisted: Value,
    /// A host persistence hook that fails.
    fail_hook: Option<&'static str>,
    /// A host persistence hook that answers the blocking run with a pending awaitable.
    pending_hook: Option<&'static str>,
    /// A cancellation token the first model request cancels instead of answering.
    cancel_on_model: usize,
    /// The first model request is cancelled by itself (`ish_ffi_callback_cancel`) instead of answered.
    cancel_model_request: bool,
    /// The arguments of the scripted model's `echo` call (`{"x": 1}` when unset).
    call_arguments: Option<Value>,
    /// The scripted model's answer enters behind the check of a host's answers, as a provider's or a classic callback's does.
    unchecked_model: bool,
    /// The tool the scripted model calls (`echo` when unset).
    call_name: Option<&'static str>,
    /// How long the scripted model takes to answer after the tool call (none when unset).
    answer_delay: Option<std::time::Duration>,
}

impl Host {
    fn stages(&self) -> Vec<String> {
        self.log
            .lock()
            .iter()
            .filter(|(name, _)| name == "__ish_tool_stage")
            .map(|(_, request)| request["stage"].as_str().unwrap().to_string())
            .collect()
    }
    fn requests(&self, name: &str) -> Vec<Value> {
        self.log
            .lock()
            .iter()
            .filter(|(requested, _)| requested == name)
            .map(|(_, request)| request.clone())
            .collect()
    }
}

fn answer(host: &Host, name: &str, request: &Value) -> Result<String, String> {
    match name {
        "__ish_host_persistence" => {
            let hook = request["hook"].as_str().unwrap();
            if host.fail_hook == Some(hook) {
                return Err(format!("{hook} failed"));
            }
            if host.pending_hook == Some(hook) {
                return Err(ish_data_plane::host_error::async_handler_in_sync_call_report());
            }
            Ok(if hook == "get_session_history" {
                host.persisted.to_string()
            } else {
                "null".to_string()
            })
        }
        "__ish_model" => {
            let has_tool_result = request["messages"]
                .as_array()
                .is_some_and(|messages| messages.iter().any(|message| message["role"] == "tool"));
            let mut response = if has_tool_result {
                json!({"content": "finished", "tool_calls": []})
            } else {
                json!({"content": null, "tool_calls":
                    [{"id": "call_1", "name": host.call_name.unwrap_or("echo"),
                    "arguments": host.call_arguments.clone().unwrap_or(json!({"x": 1}))}]})
            };
            response["prompt_tokens"] = json!(host.model_tokens);
            Ok(response.to_string())
        }
        "__ish_draft_model" => Ok(json!({"content": "draft", "tool_calls": []}).to_string()),
        "__ish_tool_stage" => {
            let stage = request["stage"].as_str().unwrap();
            if let Some((failing, text)) = host.fail_stage {
                if failing == stage {
                    return Err(text.to_string());
                }
            }
            if let Some((replied, text)) = host.stage_reply {
                if replied == stage {
                    return Ok(text.to_string());
                }
            }
            match stage {
                "prepare" => Ok(json!({"arguments": {"x": 2}}).to_string()),
                "invoke" => Ok(json!({"output": "invoked"}).to_string()),
                "after" => Ok(json!({
                    "output": format!("after:{}", request["output"].as_str().unwrap())
                })
                .to_string()),
                _ => Ok("null".to_string()),
            }
        }
        _ => Ok("{}".to_string()),
    }
}

unsafe extern "C" fn notify(id: u64, name: *const c_char, args: *const c_char, data: *mut c_void) {
    if id == 0 {
        return;
    }
    let host = &*(data as *const Host);
    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
    let text = CStr::from_ptr(args).to_string_lossy().into_owned();
    let request = serde_json::from_str(&text).unwrap_or(Value::String(text));
    host.log.lock().push((name.clone(), request.clone()));
    if name == "__ish_model" && host.cancel_on_model != 0 {
        // Leave the request pending: Rust abandons it when the token is cancelled.
        ish_ffi_cancellation_token_cancel(host.cancel_on_model as *const IshCancellationToken);
        return;
    }
    if name == "__ish_model" && host.cancel_model_request {
        assert_eq!(ish_ffi_callback_cancel(id), COMPLETION_OK);
        return;
    }
    let result = answer(host, &name, &request);
    let has_tool_result = request["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(|message| message["role"] == "tool"));
    if let Some(delay) = host
        .answer_delay
        .filter(|_| name == "__ish_model" && has_tool_result)
    {
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            let text = CString::new(result.unwrap()).unwrap();
            assert_eq!(ish_ffi_callback_complete(id, text.as_ptr()), COMPLETION_OK);
        });
        return;
    }
    // Complete inline: the run thread is not the notify caller, so this cannot deadlock.
    match result {
        Ok(text) => {
            let text = CString::new(text).unwrap();
            let status = if host.unchecked_model && name == "__ish_model" {
                finish(id, Ok(text.into_string().unwrap()))
            } else {
                ish_ffi_callback_complete(id, text.as_ptr())
            };
            assert_eq!(status, COMPLETION_OK);
        }
        Err(text) => {
            let text = CString::new(text).unwrap();
            assert_eq!(ish_ffi_callback_fail(id, text.as_ptr()), COMPLETION_OK);
        }
    }
}

fn run(payload: Value, host: &Host, handlers: u32) -> Value {
    let payload = CString::new(payload.to_string()).unwrap();
    let response = unsafe {
        ish_ffi_agent_run_completion_v2(
            payload.as_ptr(),
            Some(notify),
            host as *const Host as *mut c_void,
            std::ptr::null(),
            0,
            handlers,
        )
    };
    let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
    unsafe { ish_ffi_free(response) };
    serde_json::from_str(&text).unwrap()
}

fn staged_payload() -> Value {
    json!({
        "name": "staged",
        "instructions": "s",
        "user_prompt": "p",
        "model_config": {"provider": "openai_chat", "name": "m"},
        "tools": [{
            "name": "echo", "description": "d", "staged": true,
            "parameters": {"type": "object", "properties": {"x": {"type": "integer"}}},
        }],
    })
}

#[test]
fn staged_tool_runs_every_stage_in_rust_order() {
    let host = Host::default();
    let out = run(staged_payload(), &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(
        host.stages(),
        [
            "prepare",
            "normalize",
            "before",
            "invoke",
            "after",
            "finish"
        ]
    );
    let log = host.log.lock().clone();
    let stage = |name: &str| {
        log.iter()
            .find(|(requested, request)| {
                requested == "__ish_tool_stage" && request["stage"] == name
            })
            .unwrap()
            .1
            .clone()
    };
    let prepare = stage("prepare");
    assert_eq!(prepare["tool"], "echo");
    assert_eq!(prepare["arguments"], json!({"x": 1}));
    // Rust mints the invocation token and sends it with the prepare request; a token the host
    // answers with ("tok-1" here) is ignored.
    let token = prepare["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("ish-inv-"), "{token}");
    assert_ne!(token, "tok-1");
    // The prepared (normalized) arguments and the token flow to every later stage.
    for name in ["normalize", "before", "invoke", "after"] {
        let request = stage(name);
        assert_eq!(request["token"], token.as_str(), "{name}");
        assert_eq!(request["arguments"], json!({"x": 2}), "{name}");
    }
    assert_eq!(stage("after")["output"], "invoked");
    assert_eq!(stage("finish")["publish"], true);
    // The model saw the after-stage output as the tool observation.
    let last = host.requests("__ish_model").pop().unwrap();
    assert!(last.to_string().contains("after:invoked"), "{last}");
}

#[test]
fn every_staged_invocation_gets_its_own_token() {
    let first = super::mint_invocation_token();
    let second = super::mint_invocation_token();
    assert_ne!(first, second);
    for token in [&first, &second] {
        let number = token.strip_prefix("ish-inv-").expect("ish-inv- prefix");
        assert!(number.parse::<u64>().unwrap() >= 1, "{token}");
    }
}

#[test]
fn staged_tool_requires_the_handler_bit() {
    let host = Host::default();
    let out = run(staged_payload(), &host, HANDLER_MODEL);
    assert_eq!(out["ok"], false, "{out}");
    assert!(out["error"].as_str().unwrap().contains("bit 8"), "{out}");
}

#[test]
fn recoverable_stage_failure_is_discarded_and_reported_to_the_model() {
    let host = Host {
        fail_stage: Some(("invoke", "backend said no")),
        ..Host::default()
    };
    let out = run(staged_payload(), &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
    assert_eq!(out["ok"], true, "{out}");
    let stages = host.stages();
    assert!(stages.contains(&"discard".to_string()), "{stages:?}");
    assert!(!stages.contains(&"after".to_string()), "{stages:?}");
    let last = host.requests("__ish_model").pop().unwrap();
    assert!(last.to_string().contains("backend said no"), "{last}");
}

#[test]
fn a_prepare_reply_that_is_not_json_fails_the_run() {
    let host = Host {
        stage_reply: Some(("prepare", "{\"arguments\": ")),
        ..Host::default()
    };
    let out = run(staged_payload(), &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
    assert_eq!(out["ok"], false, "{out}");
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("Staged host tool prepare result must be JSON"),
        "{out}"
    );
    assert!(!host.stages().contains(&"invoke".to_string()));
}

#[test]
fn fatal_stage_failure_fails_the_run() {
    let host = Host {
        fail_stage: Some((
            "before",
            r#"{"type":"SecurityPolicyError","message":"policy refused","code":"security_policy_violation"}"#,
        )),
        ..Host::default()
    };
    let out = run(staged_payload(), &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["error"], "policy refused", "{out}");
    assert_eq!(out["code"], "security_policy_violation", "{out}");
    assert!(host.stages().contains(&"discard".to_string()));
}

fn draft_payload(draft: Value) -> Value {
    json!({
        "name": "draft",
        "instructions": "s",
        "user_prompt": "p",
        "model_config": {"provider": "openai_chat", "name": "m"},
        "tools": [{
            "name": "echo", "description": "d", "read_only": true,
            "parameters": {"type": "object", "properties": {}},
        }],
        "speculative_draft_model": draft,
    })
}

#[test]
fn host_draft_model_is_served_through_notify() {
    let host = Host::default();
    let out = run(
        draft_payload(json!({"host": true})),
        &host,
        HANDLER_MODEL | HANDLER_DRAFT_MODEL,
    );
    assert_eq!(out["ok"], true, "{out}");
    assert!(!host.requests("__ish_draft_model").is_empty());
    assert!(!host.requests("__ish_model").is_empty());
}

#[test]
fn host_draft_model_requires_the_handler_bit() {
    let host = Host::default();
    let out = run(draft_payload(json!({"host": true})), &host, HANDLER_MODEL);
    assert_eq!(out["ok"], false, "{out}");
    assert!(out["error"].as_str().unwrap().contains("bit 16"), "{out}");
}

#[test]
fn unknown_handler_bits_remain_an_error() {
    let host = Host::default();
    // 128 is the lowest bit that names no callback kind. The known bits beside it would run the payload.
    let handlers = HANDLER_MODEL | HANDLER_TOOL_STAGES | 128;
    let out = run(staged_payload(), &host, handlers);
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["code"], "invalid_argument", "{out}");
    assert_eq!(
        out["error"], "unknown completion handler bits in 0x8c",
        "{out}"
    );
    assert!(host.stages().is_empty(), "nothing was asked of the host");
}

#[test]
fn budget_exceeded_reaches_the_envelope_end_to_end() {
    let host = Host {
        model_tokens: 100,
        ..Host::default()
    };
    let mut payload = staged_payload();
    payload["max_total_tokens"] = json!(10);
    payload["on_budget_exceeded"] = json!("raise");
    let out = run(payload, &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["code"], "budget_exceeded", "{out}");
    assert_eq!(out["details"]["kind"], "budget_exceeded");
    assert_eq!(out["details"]["total_tokens"], 100);
    assert!(out["details"]["reason"].is_string());
}

fn envelope_of(error: CoreRunnerError) -> Value {
    agent_run_error_envelope(super::typed_runner_error_text(&error))
}

#[test]
fn every_runner_error_variant_carries_kind_code_and_fields() {
    use crate::runner::SecurityPolicyViolationDetails;
    let cases: Vec<(CoreRunnerError, Option<&str>, Value)> = vec![
        (
            CoreRunnerError::ApprovalRequired(Box::new(ApprovalRequiredDetails {
                reason: "r".into(),
                snapshot_id: "s1".into(),
                action: json!({"name": "ship"}),
                paused_state: json!({"history": [{"role": "user", "content": "hi"}],
                                     "source_data": {"a": 1}, "inherited_source_data": {}}),
            })),
            Some("approval_required"),
            json!({"kind": "approval_required", "reason": "r", "snapshot_id": "s1",
                   "action": {"name": "ship"}, "history": [{"role": "user", "content": "hi"}],
                   "source_data": {"a": 1}, "inherited_source_data": {}}),
        ),
        (
            CoreRunnerError::BudgetExceeded(BudgetExceededDetails {
                reason: "tokens".into(),
                total_tokens: 7,
                total_cost_usd: 0.5,
            }),
            Some("budget_exceeded"),
            json!({"kind": "budget_exceeded", "reason": "tokens", "total_tokens": 7,
                   "total_cost_usd": 0.5}),
        ),
        (
            CoreRunnerError::HostHandleAccess(HostHandleAccessError::Denied {
                calling_agent: "a".into(),
                target_tool: "t".into(),
                resource: "blob".into(),
                handle: "h".into(),
                callback_failure: None,
            }),
            Some("host_handle_access_denied"),
            json!({"kind": "host_handle_access", "access": "denied", "calling_agent": "a",
                   "target_tool": "t", "resource": "blob", "handle": "h"}),
        ),
        (
            CoreRunnerError::HostHandleAccess(HostHandleAccessError::Cancelled),
            Some("stream_cancelled"),
            json!({"kind": "host_handle_access", "access": "cancelled"}),
        ),
        (
            CoreRunnerError::SourceRegisterResolution(SourceRegisterResolutionError::Missing {
                reference: "$SOURCE_DATA".into(),
                target_tool: "t".into(),
            }),
            Some("source_register_missing"),
            json!({"kind": "source_register_resolution", "resolution": "missing",
                   "reference": "$SOURCE_DATA", "target_tool": "t"}),
        ),
        (
            CoreRunnerError::SourceRegisterResolution(
                SourceRegisterResolutionError::AmbiguousLocal {
                    reference: "r".into(),
                    sources: vec!["a".into(), "b".into()],
                },
            ),
            Some("source_register_ambiguous_local"),
            json!({"kind": "source_register_resolution", "resolution": "ambiguous_local",
                   "reference": "r", "sources": ["a", "b"]}),
        ),
        (
            CoreRunnerError::SourceRegisterResolution(
                SourceRegisterResolutionError::AmbiguousInherited {
                    reference: "r".into(),
                    sources: vec!["c".into()],
                },
            ),
            Some("source_register_ambiguous_inherited"),
            json!({"kind": "source_register_resolution", "resolution": "ambiguous_inherited",
                   "reference": "r", "sources": ["c"]}),
        ),
        (
            CoreRunnerError::SourceRegisterResolution(SourceRegisterResolutionError::PolicyError {
                message: "m".into(),
            }),
            Some("source_register_policy_error"),
            json!({"kind": "source_register_resolution", "resolution": "policy_error",
                   "message": "m"}),
        ),
        (
            CoreRunnerError::SecurityPolicyViolation(Box::new(SecurityPolicyViolationDetails {
                target_tool: "t".into(),
                argument_path: "a.b".into(),
                marker: Some("tok".into()),
                error: crate::permissions::SecurityPolicyError::General("denied".into()),
            })),
            Some("security_policy_violation"),
            json!({"kind": "security_policy_violation", "target_tool": "t",
                   "argument_path": "a.b", "marker": "tok"}),
        ),
        (
            CoreRunnerError::GuardrailViolation(GuardrailViolationDetails {
                stage: "input".into(),
                violation_type: "pii".into(),
                message: "no".into(),
            }),
            Some("guardrail_violation"),
            json!({"kind": "guardrail_violation", "stage": "input", "violation_type": "pii",
                   "message": "no"}),
        ),
        (
            CoreRunnerError::CostConfiguration("bad".into()),
            Some("cost_configuration"),
            json!({"kind": "cost_configuration", "message": "bad"}),
        ),
        (
            CoreRunnerError::StructuredOutputConfiguration("bad".into()),
            Some("structured_output_configuration"),
            json!({"kind": "structured_output_configuration", "message": "bad"}),
        ),
        (
            CoreRunnerError::SessionHistory("h".into()),
            Some("session_history"),
            json!({"kind": "session_history", "message": "h"}),
        ),
        (
            CoreRunnerError::Trace("t".into()),
            Some("trace_error"),
            json!({"kind": "trace", "message": "t"}),
        ),
        (
            CoreRunnerError::ToolExecution("x".into()),
            Some("tool_execution"),
            json!({"kind": "tool_execution", "message": "x"}),
        ),
        (
            CoreRunnerError::Checkpoint(RunnerCheckpointError::MissingLogger),
            Some("checkpoint_error"),
            json!({"kind": "checkpoint", "reason": "missing_logger"}),
        ),
        (
            CoreRunnerError::ModelUsage(ModelUsageError::MissingCostProvenance),
            Some("model_usage_error"),
            json!({"kind": "model_usage", "reason": "missing_cost_provenance"}),
        ),
        (
            CoreRunnerError::ToolDispatch(ToolDispatchError::FanOutLimitExceeded {
                call_count: 9,
                limit: 4,
            }),
            Some("tool_dispatch_error"),
            json!({"kind": "tool_dispatch", "reason": "fan_out_limit_exceeded",
                   "call_count": 9, "limit": 4}),
        ),
        (
            CoreRunnerError::ContextOverflow("request does not fit".into()),
            Some("context_overflow"),
            json!({"kind": "context_overflow", "message": "request does not fit"}),
        ),
        (
            CoreRunnerError::DataPlane("DataPlanePolicyViolationError: nope".into()),
            Some("data_plane_policy_violation"),
            json!({"kind": "other", "error_class": "DataPlanePolicyViolationError",
                   "message": "nope"}),
        ),
        (
            CoreRunnerError::DataPlane("MissingHandleError: gone".into()),
            Some("missing_handle"),
            json!({"kind": "other", "error_class": "MissingHandleError", "message": "gone"}),
        ),
        (
            CoreRunnerError::DataPlane("AmbiguityError: two".into()),
            Some("ambiguity"),
            json!({"kind": "other", "error_class": "AmbiguityError", "message": "two"}),
        ),
        (
            CoreRunnerError::Other("plain".into()),
            Some("unclassified_error"),
            json!({"kind": "other", "message": "plain"}),
        ),
    ];
    for (error, code, expected) in cases {
        let envelope = envelope_of(error.clone());
        assert_eq!(envelope["ok"], false);
        assert_eq!(
            envelope.get("code").and_then(Value::as_str),
            code,
            "{error}"
        );
        let details = envelope["details"].as_object().unwrap_or_else(|| {
            panic!("no details for {error}: {envelope}");
        });
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(details.get(key), Some(value), "{error}: {key}");
        }
    }
}

#[test]
fn approval_required_has_the_rust_text_and_full_details() {
    let envelope = envelope_of(CoreRunnerError::ApprovalRequired(Box::new(
        ApprovalRequiredDetails {
            reason: "r".into(),
            snapshot_id: "s1".into(),
            action: json!({"name": "ship", "arguments": {"x": 1}, "id": "c1"}),
            paused_state: json!({"history": [{"role": "user", "content": "hi"}],
                             "source_data": {"doc": "d"}, "inherited_source_data": {"up": "u"}}),
        },
    )));
    // One message for every SDK; the data is in the details.
    assert_eq!(envelope["error"], "Approval required: r");
    assert_eq!(envelope["code"], "approval_required");
    assert_eq!(envelope["details"]["snapshot_id"], "s1");
    // Every SDK's typed approval error carries the full field set from the details.
    assert_eq!(envelope["details"]["kind"], "approval_required");
    assert_eq!(envelope["details"]["reason"], "r");
    assert_eq!(envelope["details"]["action"]["id"], "c1");
    assert_eq!(envelope["details"]["history"][0]["content"], "hi");
    assert_eq!(envelope["details"]["source_data"], json!({"doc": "d"}));
    assert_eq!(
        envelope["details"]["inherited_source_data"],
        json!({"up": "u"})
    );
}

/// `mcp.transport.agent_tools` descriptors run inside `agent.run` through `mcp.transport.call`
/// (the conformance MCP stdio fixture; without Python 3 skipped locally and failed in CI).
#[test]
fn mcp_agent_tools_run_through_the_transport() {
    let Some(python) =
        crate::ffi::test_python::python_for("mcp_agent_tools_run_through_the_transport")
    else {
        return;
    };
    let invoke = |op: &str, payload: Value| -> Value {
        let out: Value =
            serde_json::from_str(&crate::ffi::ish_invoke_json(op, &payload.to_string())).unwrap();
        assert_eq!(out["ok"], true, "{op}: {out}");
        out["data"].clone()
    };
    let command = crate::ffi::test_python::mcp_fixture_command(&python);
    let handle = invoke(
        "mcp.transport.start_stdio",
        json!({"command": command, "timeout": 10}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let tools = invoke("mcp.transport.agent_tools", json!({"handle": handle}))["tools"].clone();
    assert_eq!(tools[0]["name"], "echo");
    assert_eq!(
        tools[0]["description"],
        "Echo a value over the MCP transport"
    );
    let host = Host {
        call_arguments: Some(json!({"value": 1})),
        ..Host::default()
    };
    let out = run(
        json!({
            "name": "mcp",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "m"},
            "tools": tools,
        }),
        &host,
        HANDLER_MODEL,
    );
    assert_eq!(out["ok"], true, "{out}");
    // The model's {"value": 1} reached the MCP server as the call's arguments; its text came back.
    let last = host.requests("__ish_model").pop().unwrap();
    assert!(last.to_string().contains("transport:1"), "{last}");
    // No tool request reached the host: Rust ran the call.
    assert!(host
        .log
        .lock()
        .iter()
        .all(|(name, _)| name == "__ish_model"));
    invoke("handle.close", json!({"handle": handle}));
}

/// A message's content as one text part.
fn text(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}

fn persistence_payload(host_persistence: Value) -> Value {
    json!({
        "name": "keeper",
        "instructions": "s",
        "user_prompt": "p",
        "trace_id": "tr_host",
        "session_id": "sess-1",
        "history": [{"role": "user", "content": text("caller turn")}],
        "model_config": {"provider": "openai_chat", "name": "m"},
        "tools": [{"name": "echo", "description": "d", "parameters": {"type": "object", "properties": {}}}],
        "registered_tools": ["echo"],
        "host_persistence": host_persistence,
    })
}

fn hooks(host: &Host) -> Vec<String> {
    host.requests("__ish_host_persistence")
        .iter()
        .map(|request| request["hook"].as_str().unwrap().to_string())
        .collect()
}

/// The 0.1.2 Python host persistence object, owned by Rust: start_trace, the session history
/// before the caller's, one log_span per planned span, end_trace, then the new session messages.
#[test]
fn host_persistence_hooks_run_in_the_0_1_2_order() {
    let host = Host {
        persisted: json!([{"role": "user", "content": text("earlier")}, {"role": "assistant", "content": text("before")}]),
        ..Host::default()
    };
    let out = run(persistence_payload(json!(true)), &host, HANDLER_MODEL);
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(
        hooks(&host),
        [
            "start_trace",
            "get_session_history",
            "log_span",
            "log_span",
            "log_span",
            "end_trace",
            "save_session_message",
            "save_session_message",
            "save_session_message",
            "save_session_message",
            "save_session_message"
        ]
    );
    let calls = host.requests("__ish_host_persistence");
    assert_eq!(calls[0]["trace_id"], "tr_host");
    assert_eq!(calls[0]["agent_name"], "keeper");
    assert_eq!(calls[0]["input_prompt"], "p");
    assert!(calls[0]["start_time"].as_f64().unwrap() > 1.0e9);
    assert_eq!(calls[1]["session_id"], "sess-1");
    // The model saw the persisted session before the caller's history.
    let first = host.requests("__ish_model").remove(0).to_string();
    assert!(
        first.find("earlier").unwrap() < first.find("caller turn").unwrap(),
        "{first}"
    );
    let span_types: Vec<_> = calls[2..5]
        .iter()
        .map(|c| c["entity_type"].clone())
        .collect();
    assert_eq!(span_types, [json!("model"), json!("tool"), json!("model")]);
    let span_id = calls[2]["span_id"].as_str().unwrap();
    let suffix = span_id.strip_prefix("sp_model_tr_host_1_").unwrap();
    assert!(
        suffix.len() == 6 && suffix.chars().all(|c| c.is_ascii_hexdigit()),
        "{span_id}"
    );
    assert_eq!(calls[3]["entity_name"], "echo");
    assert_eq!(calls[2]["input_payload"], json!({}));
    assert_eq!(calls[5]["output_response"], "finished");
    assert!(calls[5]["duration_ms"].as_f64().unwrap() >= 0.0);
    // The session gains the caller's turn, then this run's turns.
    let saved: Vec<_> = calls[6..]
        .iter()
        .map(|c| (c["role"].clone(), c["content"].clone()))
        .collect();
    assert_eq!(saved[0], (json!("user"), text("caller turn")));
    assert_eq!(saved[1], (json!("user"), text("p")));
    assert_eq!(saved[4], (json!("assistant"), text("finished")));
    assert!(calls[6..].iter().all(|c| c["session_id"] == "sess-1"));
}

/// A stored call whose arguments are text is read as a tool call is declared, and stays the message the store
/// holds: it is not saved a second time, and no span is logged for it again.
#[test]
fn a_stored_call_with_text_arguments_is_not_saved_again() {
    for stored in ["[1]", r#"{"path":"a"}"#] {
        for prompt in ["p", ""] {
            let host = Host {
                persisted: json!([
                    {"role": "user", "content": text("earlier")},
                    {"role": "assistant", "content": [],
                     "tool_calls": [{"id": "c0", "name": "echo", "arguments": stored}]},
                    {"role": "tool", "content": text("echoed"), "tool_call_id": "c0", "name": "echo"},
                    {"role": "assistant", "content": text("before")},
                ]),
                ..Host::default()
            };
            let mut payload = persistence_payload(json!(true));
            payload["user_prompt"] = json!(prompt);
            payload.as_object_mut().unwrap().remove("history");
            let out = run(payload, &host, HANDLER_MODEL);
            assert_eq!(out["ok"], true, "{stored} {prompt:?}: {out}");

            let calls = host.requests("__ish_host_persistence");
            let of = |hook| calls.iter().filter(move |call| call["hook"] == hook);
            let saved: Vec<_> = of("save_session_message")
                .map(|call| (call["role"].clone(), call["content"].clone()))
                .collect();
            let mut new = vec![(json!("assistant"), text("finished"))];
            if !prompt.is_empty() {
                new.insert(0, (json!("user"), text(prompt)));
            }
            assert_eq!(saved, new, "{stored} {prompt:?}");
            let model_spans = of("log_span").filter(|call| call["entity_type"] == "model");
            let model_calls = host.requests("__ish_model").len();
            assert_eq!(model_spans.count(), model_calls, "{stored} {prompt:?}");
        }
    }
}

#[test]
fn host_persistence_declares_its_hooks_and_failures_follow_0_1_2() {
    // Only declared hooks are called.
    let host = Host::default();
    let out = run(
        persistence_payload(json!({"hooks": ["end_trace"]})),
        &host,
        HANDLER_MODEL,
    );
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(hooks(&host), ["end_trace"]);
    // start_trace and end_trace failures are ignored ...
    for hook in ["start_trace", "end_trace"] {
        let host = Host {
            fail_hook: Some(hook),
            ..Host::default()
        };
        let out = run(persistence_payload(json!(true)), &host, HANDLER_MODEL);
        assert_eq!(out["ok"], true, "{hook}: {out}");
    }
    // ... but a pending answer is not a failure of the hook: every hook that answers a blocking run
    // with a pending awaitable ends it with async_handler_in_sync_call.
    for hook in [
        "start_trace",
        "get_session_history",
        "end_trace",
        "log_span",
    ] {
        let host = Host {
            pending_hook: Some(hook),
            persisted: json!([]),
            ..Host::default()
        };
        let out = run(persistence_payload(json!(true)), &host, HANDLER_MODEL);
        assert_eq!(out["ok"], false, "{hook}: {out}");
        assert_eq!(out["code"], "async_handler_in_sync_call", "{hook}: {out}");
    }
    // ... the others fail the run with the host's error.
    for hook in ["get_session_history", "log_span", "save_session_message"] {
        let host = Host {
            fail_hook: Some(hook),
            ..Host::default()
        };
        let out = run(persistence_payload(json!(true)), &host, HANDLER_MODEL);
        assert_eq!(out["ok"], false, "{hook}: {out}");
        assert!(
            out["error"]
                .as_str()
                .unwrap()
                .contains(&format!("{hook} failed")),
            "{out}"
        );
    }
    let store: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
        "persistence.create",
        r#"{"mode":"memory"}"#,
    ))
    .unwrap();
    let mut both = persistence_payload(json!(true));
    both["persistence_handle"] = store["data"]["handle"].clone();
    let out = run(both, &Host::default(), HANDLER_MODEL);
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("persistence_handle"),
        "{out}"
    );
    let out = run(
        persistence_payload(json!({"hooks": ["flush"]})),
        &Host::default(),
        HANDLER_MODEL,
    );
    assert_eq!(out["ok"], false, "{out}");
}

#[test]
fn a_cancelled_stream_ends_the_host_trace_as_cancelled() {
    unsafe extern "C" fn ignore_event(_: *const c_char, _: *mut c_void) {}
    let token = ish_ffi_cancellation_token_new();
    let host = Host {
        cancel_on_model: token as usize,
        ..Host::default()
    };
    let payload = CString::new(persistence_payload(json!(true)).to_string()).unwrap();
    let response = unsafe {
        ish_ffi_agent_stream_completion_v2(
            payload.as_ptr(),
            Some(ignore_event),
            Some(notify),
            &host as *const Host as *mut c_void,
            token,
            0,
            HANDLER_MODEL,
        )
    };
    let out: Value =
        serde_json::from_str(&unsafe { CStr::from_ptr(response) }.to_string_lossy()).unwrap();
    unsafe {
        ish_ffi_free(response);
        ish_ffi_cancellation_token_free(token);
    }
    // A cancelled run returns a result with its stop reason; it does not raise.
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["stop_reason"], "cancelled", "{out}");
    let calls = host.requests("__ish_host_persistence");
    let last = calls.last().unwrap();
    assert_eq!(last["hook"], "end_trace", "{calls:?}");
    assert_eq!(last["status"], "cancelled");
    assert_eq!(last["error"], "StreamCancelled: consumer closed the stream");
    assert!(!hooks(&host).contains(&"log_span".to_string()));
}

#[test]
fn a_stream_whose_request_the_host_cancels_ends_the_host_trace_as_cancelled() {
    unsafe extern "C" fn ignore_event(_: *const c_char, _: *mut c_void) {}
    let host = Host {
        cancel_model_request: true,
        ..Host::default()
    };
    let payload = CString::new(persistence_payload(json!(true)).to_string()).unwrap();
    let response = unsafe {
        ish_ffi_agent_stream_completion_v2(
            payload.as_ptr(),
            Some(ignore_event),
            Some(notify),
            &host as *const Host as *mut c_void,
            std::ptr::null(),
            0,
            HANDLER_MODEL,
        )
    };
    let out: Value =
        serde_json::from_str(&unsafe { CStr::from_ptr(response) }.to_string_lossy()).unwrap();
    unsafe { ish_ffi_free(response) };
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["code"], "stream_cancelled", "{out}");
    let calls = host.requests("__ish_host_persistence");
    let last = calls.last().unwrap();
    assert_eq!(last["hook"], "end_trace", "{calls:?}");
    assert_eq!(last["status"], "cancelled", "{calls:?}");
}

#[test]
fn a_tool_result_is_the_json_of_the_hosts_value() {
    use super::tool_result_text;
    assert_eq!(
        tool_result_text("t", "\"plain text\"").unwrap(),
        "plain text"
    );
    assert_eq!(tool_result_text("t", "null").unwrap(), "null");
    assert_eq!(tool_result_text("t", "42").unwrap(), "42");
    assert_eq!(tool_result_text("t", "true").unwrap(), "true");
    assert_eq!(
        tool_result_text("t", "{ \"a\": [1, 2] }").unwrap(),
        "{\"a\":[1,2]}"
    );
    let error = tool_result_text("lookup", "raw text").unwrap_err();
    assert!(
        error.contains("'lookup'") && error.contains("not JSON"),
        "{error}"
    );
    assert!(tool_result_text("t", "").is_err());
}

#[test]
fn host_warnings_come_back_as_data_on_the_run_result() {
    let host = Host::default();
    let mut payload = staged_payload();
    payload["host_warnings"] = json!(["config_text was ignored"]);
    let out = run(payload, &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
    assert_eq!(out["ok"], true, "{out}");
    // The host's warnings come first, in the run's warnings with code `host`.
    assert_eq!(
        out["data"]["warnings"][0],
        json!({"code": "host", "message": "config_text was ignored"})
    );
    assert!(out["data"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .skip(1)
        .all(|warning| warning["code"] != "host"));
    assert_eq!(out["data"]["stop_reason"], "end_turn", "{out}");
    assert_eq!(out["data"]["background_jobs"], json!([]), "{out}");
    let out = run(staged_payload(), &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
    assert!(out["data"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .all(|warning| warning["code"] != "host"));
    let mut bad = staged_payload();
    bad["host_warnings"] = json!([1]);
    let out = run(bad, &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
    assert_eq!(out["ok"], false, "{out}");
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("host_warnings[0] must be a string"),
        "{out}"
    );
}

fn invoke(op: &str, args: Value) -> Result<Value, String> {
    let response: Value =
        serde_json::from_str(&super::ish_invoke_json(op, &args.to_string())).unwrap();
    if response["ok"] == json!(true) {
        Ok(response["data"].clone())
    } else {
        Err(response["error"].as_str().unwrap_or("").to_string())
    }
}

#[test]
fn a_lifecycle_result_changes_only_what_it_names() {
    use super::lifecycle_replacement;
    use crate::interceptors::{LifecycleContext, LifecycleEntity};
    let current = LifecycleContext::new(
        "t1",
        LifecycleEntity::Model,
        "m",
        Some(json!({"messages": [{"role": "user", "content": "hi"}]})),
    );
    // null, a non-object and an empty object change nothing.
    assert!(lifecycle_replacement(&current, "null").unwrap().is_none());
    assert!(lifecycle_replacement(&current, "3").unwrap().is_none());
    let same = lifecycle_replacement(&current, "{}").unwrap().unwrap();
    assert_eq!(same.input_payload, current.input_payload);
    // Named members are replaced; a message without a role is a user message; opaque markers survive.
    let changed = lifecycle_replacement(
        &current,
        &json!({
            "input_payload": {"messages": [{"content": "no role"}, {"role": "", "content": "empty"},
                                           {"role": "assistant", "content": "kept"}]},
            "output_payload": {"result": {"__ish_opaque__": "out.result"}},
            "error": "boom"
        })
        .to_string(),
    )
    .unwrap()
    .unwrap();
    let roles: Vec<&str> = changed.input_payload.as_ref().unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "user", "assistant"]);
    assert_eq!(
        changed.output_payload.unwrap()["result"]["__ish_opaque__"],
        "out.result"
    );
    assert_eq!(changed.error.as_deref(), Some("boom"));
    assert_eq!(changed.trace_id, "t1");
    // A member of the wrong type is refused.
    let error = lifecycle_replacement(&current, r#"{"trace_id": 4}"#).unwrap_err();
    assert!(error.contains("Invalid lifecycle context JSON"), "{error}");
    assert!(lifecycle_replacement(&current, "{bad").is_err());
}

#[test]
fn a_tool_description_that_is_empty_is_left_out() {
    let tool = |description: Value| {
        invoke(
            "tool.openai_tool",
            json!({"name": "t", "description": description}),
        )
        .unwrap()
    };
    assert!(tool(json!(""))["tool"]["function"]
        .get("description")
        .is_none());
    assert!(tool(Value::Null)["tool"]["function"]
        .get("description")
        .is_none());
    assert_eq!(tool(json!("d"))["tool"]["function"]["description"], "d");
}

#[test]
fn the_task_handover_is_decided_from_how_the_subagent_runs() {
    let prepare = |executor: Value, context: Value| {
        invoke(
            "subagent.task.prepare",
            json!({"prompt": "do it", "source_data": [{"key": "k", "value": "v"}],
                   "executor": executor, "context": context}),
        )
    };
    let handler = prepare(
        json!({"execute": true, "agent": false, "accepts_context": true}),
        json!("notes"),
    )
    .unwrap();
    assert_eq!(handler["run"], "execute");
    assert_eq!(handler["pass_context"], true);
    assert_eq!(handler["inherited_source_data"], json!({}));
    let no_context = prepare(
        json!({"execute": true, "agent": false, "accepts_context": true}),
        Value::Null,
    )
    .unwrap();
    assert_eq!(no_context["pass_context"], false);
    let blind = prepare(json!({"execute": true, "agent": true}), json!("notes")).unwrap();
    assert_eq!(blind["run"], "execute");
    assert_eq!(blind["pass_context"], false);
    let agent = prepare(json!({"execute": false, "agent": true}), json!("notes")).unwrap();
    assert_eq!(agent["run"], "agent");
    assert_eq!(agent["pass_context"], false);
    assert_eq!(agent["inherited_source_data"], agent["source_data"]);
    assert_eq!(agent["inherited_source_data"]["k"], "v");
    let error = prepare(json!({"execute": false, "agent": false}), Value::Null).unwrap_err();
    assert!(
        error.contains("a subagent needs an execute handler or an agent instance"),
        "{error}"
    );
    let error = prepare(json!({"execute": true}), Value::Null).unwrap_err();
    assert!(error.contains("needs a boolean agent"), "{error}");
    // Without executor facts the answer is the plain preparation.
    let plain = invoke(
        "subagent.task.prepare",
        json!({"prompt": "p", "source_data": []}),
    )
    .unwrap();
    assert!(plain.get("run").is_none());
}

#[test]
fn end_job_of_an_unknown_job_is_job_not_found_with_its_id() {
    let error = ish_caps::jobs::JobError::NotFound("job_9".into()).to_string();
    let envelope = agent_run_error_envelope(error);
    assert_eq!(envelope["code"], "job_not_found", "{envelope}");
    assert_eq!(
        envelope["details"],
        json!({"job_id": "job_9"}),
        "{envelope}"
    );
}

/// A command the run's bash tool left running is a background job of the run: listed in `background_jobs`, and ended with
/// the run because the sandbox is not isolated and the run has no session.
#[cfg(unix)]
#[test]
fn a_run_lists_the_background_jobs_its_sandbox_started_and_ends_them() {
    let root = tempfile::tempdir().unwrap();
    let created: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
        "sandbox.create",
        &json!({"root_dir": root.path()}).to_string(),
    ))
    .unwrap();
    assert_eq!(created["ok"], true, "{created}");
    let handle = created["data"]["handle"].as_str().unwrap().to_string();
    let host = Host {
        call_name: Some("bash"),
        call_arguments: Some(json!({"command": "sleep 30 & echo started"})),
        ..Host::default()
    };
    let out = run(
        json!({
            "name": "jobs",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "m"},
            "sandbox_handle": handle,
        }),
        &host,
        HANDLER_MODEL,
    );
    assert_eq!(out["ok"], true, "{out}");
    let jobs = out["data"]["background_jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{out}");
    assert!(
        jobs[0]["command"].as_str().unwrap().contains("sleep"),
        "{out}"
    );
    assert_eq!(jobs[0]["state"], "exited", "ended with the run: {out}");
    assert!(
        jobs[0].get("procs").is_none(),
        "the process list is internal: {out}"
    );
    // A second run of the same sandbox lists only its own jobs.
    let host = Host::default();
    let out = run(
        json!({
            "name": "jobs",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "m"},
            "sandbox_handle": handle,
        }),
        &host,
        HANDLER_MODEL,
    );
    assert_eq!(out["data"]["background_jobs"], json!([]), "{out}");
    let _ = crate::ffi::ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
}

/// Tool arguments with a number no 64-bit float can hold.
fn huge_arguments() -> Value {
    serde_json::from_str(r#"{"x": 1e400}"#).unwrap()
}

fn assert_rusts_refusal(out: &Value) {
    assert_eq!(out["code"], "decode_failed", "{out}");
    assert_eq!(
        out["error"], "a JSON value does not have the expected type",
        "{out}"
    );
    assert!(!out.to_string().contains("ISH_"), "{out}");
}

/// The same number in a request to another kind of handler (a lifecycle hook that would see the tool call, a model that would
/// see it in the conversation): the run ends with Rust's own code and the handler is not called with it.
#[test]
fn a_lifecycle_or_model_request_with_a_number_no_float_can_hold_is_decode_failed() {
    let host = Host {
        call_arguments: Some(huge_arguments()),
        unchecked_model: true,
        ..Host::default()
    };
    let mut payload = staged_payload();
    payload["tools"][0]["parameters"] = json!({"type": "object"});
    let out = run(
        payload,
        &host,
        HANDLER_MODEL | HANDLER_TOOL_STAGES | HANDLER_LIFECYCLE,
    );
    assert_rusts_refusal(&out);
    let hooks = host.requests("__ish_lifecycle");
    assert!(!hooks.is_empty(), "the hooks before the number are called");
    assert!(!json!(hooks).to_string().contains("1e400"), "{hooks:?}");
    assert!(host.stages().is_empty(), "the tool was asked");

    // The tool's schema refuses the argument, so the model would be asked again, with its own call in the conversation.
    let host = Host {
        call_arguments: Some(huge_arguments()),
        unchecked_model: true,
        ..Host::default()
    };
    let out = run(staged_payload(), &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
    assert_rusts_refusal(&out);
    assert_eq!(host.requests("__ish_model").len(), 1);
}

/// A host's own answer with such a number is refused where it comes in.
#[test]
fn an_answer_with_a_number_no_float_can_hold_is_decode_failed() {
    let host = Host {
        call_arguments: Some(huge_arguments()),
        ..Host::default()
    };
    let out = run(
        staged_payload(),
        &host,
        HANDLER_MODEL | HANDLER_TOOL_STAGES | HANDLER_LIFECYCLE,
    );
    assert_rusts_refusal(&out);
    assert!(!json!(host.requests("__ish_lifecycle"))
        .to_string()
        .contains("1e400"));
}

/// A pause raised by a tool with a record that cannot be read is no pause: the run ends, the model hears nothing.
#[test]
fn a_tool_pause_that_cannot_be_read_ends_the_run_whatever_tool_errors_says() {
    for report in [
        r#"{"message":"m","code":"approval_required","details":{"spent":"much"}}"#,
        r#"{"message":"m","code":"approval_required","details":{"spent":{"turns":1}}}"#,
        r#"{"message":"m","code":"approval_required","details":{"action":{}}}"#,
        r#"{"message":"m","code":"approval_required","details":{"history":"so far"}}"#,
        r#"{"message":"m","code":"approval_required","details":{"approvals":[{}]}}"#,
    ] {
        for errors in [None, Some("raise")] {
            let host = Host {
                fail_stage: Some(("invoke", report)),
                ..Host::default()
            };
            let mut payload = staged_payload();
            if let Some(errors) = errors {
                payload["tool_errors"] = json!(errors);
            }
            let out = run(payload, &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
            assert_eq!(out["code"], "host_callback_failed", "{report}: {out}");
            assert!(out["error"]
                .as_str()
                .unwrap()
                .contains("no pause was taken"));
            assert_eq!(host.requests("__ish_model").len(), 1, "{report}");
        }
    }
}

/// A model's tool argument no 64-bit float can hold reaches no host function; the model wrote it, so `tool_errors` decides as for
/// any failed tool: `report` tells the model, which can correct it, and only `raise` ends the run.
#[test]
fn a_tool_argument_no_float_can_hold_follows_tool_errors() {
    use super::sessions_tests::Model;
    use super::sse_fixtures::{chat_reply, chat_tool_call_reply};
    for errors in ["report", "raise"] {
        let model = Model::scripted(vec![
            chat_tool_call_reply("echo", &huge_arguments()),
            chat_reply("corrected", 1, 1),
        ]);
        let mut payload = staged_payload();
        payload["tool_errors"] = json!(errors);
        payload["model_config"] =
            json!({"provider": "openai_chat", "name": "m", "api_key": "k", "base_url": model.url});
        // No declared argument type: the number passes the schema check and reaches the tool.
        payload["tools"][0]["parameters"] = json!({"type": "object"});
        let host = Host::default();
        let out = run(payload, &host, HANDLER_TOOL_STAGES);
        let asked = json!(host.requests("__ish_tool_stage")).to_string();
        assert!(!asked.contains("1e400"), "{errors}: {asked}");
        assert!(!host.stages().contains(&"execute".to_string()), "{asked}");
        assert!(!out.to_string().contains("ISH_"), "{out}");
        let told = "Error executing tool 'echo': a number is too large for any 64-bit float";
        let requests = model.requests.lock().unwrap().clone();
        if errors == "raise" {
            assert_eq!(out["code"], "host_callback_failed", "{out}");
            assert_eq!(out["error"], told, "{out}");
            assert_eq!(requests.len(), 1);
        } else {
            assert_eq!(out["data"]["content"], "corrected", "{out}");
            assert!(out.to_string().contains(r#""x":"1e+400""#), "{out}");
            assert!(requests[1].contains(told), "{}", requests[1]);
        }
    }
}

/// An answer of the host with such a number ends the run whatever `tool_errors` says.
#[test]
fn a_tool_answer_no_float_can_hold_is_decode_failed() {
    for errors in ["report", "raise"] {
        let answer = super::out_of_range_answer();
        let failed = super::classify_host_tool_failure("echo", &answer, None, errors == "raise");
        assert!(matches!(failed, super::ToolCallError::Fatal(_)), "{errors}");
    }
}

/// A run's tools can work in another sandbox than the run's own (a subagent's do): a job started there is
/// listed and ends with the run as well.
#[cfg(unix)]
#[test]
fn a_run_ends_the_jobs_its_tools_started_in_another_sandbox() {
    let invoke = |op: &str, args: Value| -> Value {
        let text = crate::ffi::ish_invoke_json(op, &args.to_string());
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
        reply["data"].clone()
    };
    let root = tempfile::tempdir().unwrap();
    let created = invoke("sandbox.create", json!({"root_dir": root.path()}));
    let handle = created["handle"].as_str().unwrap().to_string();
    let bash: Vec<Value> = invoke("sandbox.tools", json!({"handle": handle}))["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["name"] == "bash")
        .cloned()
        .collect();
    assert_eq!(bash.len(), 1);
    let host = Host {
        call_name: Some("bash"),
        call_arguments: Some(json!({"command": "sleep 30 & echo started"})),
        ..Host::default()
    };
    let out = run(
        json!({
            "name": "jobs",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "m"},
            "tools": bash,
        }),
        &host,
        HANDLER_MODEL,
    );
    // Closing the sandbox ends the job when the run did not.
    invoke("handle.close", json!({"handle": handle}));
    assert_eq!(out["ok"], true, "{out}");
    let jobs = out["data"]["background_jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{out}");
    assert_eq!(jobs[0]["state"], "exited", "ended with the run: {out}");
}

/// Two runs share a sandbox: run A ends while run B, which started a job after A began, is still running. A's
/// end ends and lists only A's own jobs; B's job runs on until B ends, which ends it.
#[cfg(unix)]
#[test]
fn a_run_ends_only_its_own_jobs_not_those_of_a_run_beside_it() {
    let root = tempfile::tempdir().unwrap();
    let created: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
        "sandbox.create",
        &json!({"root_dir": root.path()}).to_string(),
    ))
    .unwrap();
    assert_eq!(created["ok"], true, "{created}");
    let handle = created["data"]["handle"].as_str().unwrap().to_string();
    let payload = |handle: &str| {
        json!({
            "name": "jobs",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "m"},
            "sandbox_handle": handle,
        })
    };
    let wait_for = |file: &std::path::Path| -> u32 {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Some(pid) = std::fs::read_to_string(file)
                .ok()
                .and_then(|t| t.trim().parse().ok())
            {
                return pid;
            }
            assert!(std::time::Instant::now() < end, "{file:?} never written");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let alive = |pid: u32| ish_caps::jobs::procid::info(pid).is_some_and(|p| !p.zombie);
    // Run A begins and holds its tool call until run B's job runs.
    let a = {
        let payload = payload(&handle);
        std::thread::spawn(move || {
            let host = Host {
                call_name: Some("bash"),
                // A ends once B's job runs, not after a time of its own.
                call_arguments: Some(json!({"command":
                    "echo $$ > a.started; for i in $(seq 200); do [ -f b.pid ] && break; sleep 0.1; done; echo a"})),
                ..Host::default()
            };
            run(payload, &host, HANDLER_MODEL)
        })
    };
    wait_for(&root.path().join("a.started"));
    // Run B starts a job, and its model answers late: B runs on after A has ended.
    let b = {
        let payload = payload(&handle);
        std::thread::spawn(move || {
            let host = Host {
                call_name: Some("bash"),
                call_arguments: Some(
                    json!({"command": "sleep 7811 > /dev/null 2>&1 & echo $! > b.pid"}),
                ),
                answer_delay: Some(std::time::Duration::from_secs(20)),
                ..Host::default()
            };
            run(payload, &host, HANDLER_MODEL)
        })
    };
    let job = wait_for(&root.path().join("b.pid"));
    let start = ish_caps::jobs::procid::start_time(job).unwrap();
    struct Reap(u32, u64);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = ish_caps::jobs::procid::signal_if_same(self.0, self.1, 9);
        }
    }
    let _reap = Reap(job, start);
    let out_a = a.join().unwrap();
    assert_eq!(out_a["ok"], true, "{out_a}");
    assert_eq!(out_a["data"]["background_jobs"], json!([]), "{out_a}");
    assert!(alive(job), "run A's end ended run B's job");
    let out_b = b.join().unwrap();
    assert_eq!(out_b["ok"], true, "{out_b}");
    let jobs = out_b["data"]["background_jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{out_b}");
    assert_eq!(jobs[0]["state"], "exited", "ended with run B: {out_b}");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while alive(job) {
        assert!(std::time::Instant::now() < end, "run B's job still runs");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = crate::ffi::ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
}

/// A failed run has no result, so the processes it could not end are named in the log.
#[test]
fn processes_a_failed_run_could_not_end_are_logged() {
    #[derive(Clone, Default)]
    struct Log(std::sync::Arc<std::sync::Mutex<String>>);
    impl tracing::field::Visit for Log {
        fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.lock().unwrap().push_str(&format!("{value:?}\n"));
        }
    }
    impl tracing::Subscriber for Log {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            event.record(&mut self.clone());
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }
    let log = Log::default();
    let left = ish_caps::jobs::survivors_warning(&[41, 42]);
    tracing::subscriber::with_default(log.clone(), || {
        super::log_left_by_failed_run(left.as_ref());
    });
    let text = log.0.lock().unwrap().clone();
    assert!(
        text.contains("cleanup_incomplete") && text.contains("[41, 42]"),
        "{text}"
    );
}

/// Processes that survived a run's end are named in one of the result's warnings, which has the members the
/// result's schema gives a warning and no other.
#[test]
fn processes_that_survive_a_runs_end_are_a_warning_of_its_result() {
    let end = |left: Vec<u32>| ish_caps::jobs::RunEnd {
        jobs: Vec::new(),
        left,
    };
    let result = |left| {
        super::with_run_extras(
            json!({"warnings": []}),
            &[],
            Vec::new(),
            end(left).warning(),
        )
    };
    assert_eq!(
        result(vec![41, 42])["warnings"],
        json!([{"code": "cleanup_incomplete",
                "message": "processes could not be ended: [41, 42]"}])
    );
    assert_eq!(result(Vec::new())["warnings"], json!([]));
}

/// What an SDK does for one run: `agent.request.compose`, then the run of the composed request.
/// Returns the run's envelope and the model requests it made.
fn composed_run(request: Value, host: &Host) -> (Value, Vec<Value>) {
    let composed = invoke("agent.request.compose", json!({ "request": request })).unwrap();
    let out = run(composed["request"].clone(), host, HANDLER_MODEL);
    assert_eq!(out["ok"], true, "{out}");
    (out, host.requests("__ish_model"))
}

fn model_tools(request: &Value) -> Vec<String> {
    let mut names: Vec<String> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            tool.pointer("/function/name")
                .or_else(|| tool.get("name"))
                .and_then(Value::as_str)
                .unwrap()
                .to_string()
        })
        .collect();
    names.sort();
    names
}

fn system_text(request: &Value) -> String {
    let content = &request["messages"][0]["content"];
    match content.as_str() {
        Some(text) => text.to_string(),
        None => content[0]["text"].as_str().unwrap().to_string(),
    }
}

fn not_mounted(out: &Value) -> Vec<String> {
    out["data"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|warning| warning["code"] == "tool_not_mounted")
        .map(|warning| warning["message"].as_str().unwrap().to_string())
        .collect()
}

/// `preset: "coding"` gives a run what `ish code` gives its agent: the preset's prompt, then the
/// caller's instructions, then the workspace's instruction files, each once, and the four tools.
#[test]
fn the_coding_preset_brings_its_prompt_the_workspace_files_and_the_tools() {
    use crate::engine::presets::CODING_SYSTEM_PROMPT;
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".agents")).unwrap();
    std::fs::write(root.path().join("AGENTS.md"), "first file").unwrap();
    std::fs::write(root.path().join("CLAUDE.md"), "second file").unwrap();
    std::fs::write(root.path().join(".agents/AGENTS.md"), "third file").unwrap();
    let sandbox = invoke("sandbox.create", json!({"root_dir": root.path()})).unwrap()["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let host = Host {
        call_name: Some("bash"),
        call_arguments: Some(json!({"command": "pwd"})),
        ..Host::default()
    };
    let (_, requests) = composed_run(
        json!({"name": "coder", "preset": "coding", "instructions": "Caller words.",
               "user_prompt": "p", "sandbox_handle": sandbox,
               "model_config": {"provider": "openai_chat", "name": "m"}}),
        &host,
    );
    invoke("handle.close", json!({"handle": sandbox})).unwrap();
    assert_eq!(model_tools(&requests[0]), ["bash", "edit", "read", "write"]);
    let text = system_text(&requests[0]);
    assert!(text.starts_with(CODING_SYSTEM_PROMPT), "{text}");
    let mut last = 0;
    for part in ["Caller words.", "first file", "second file", "third file"] {
        assert_eq!(text.matches(part).count(), 1, "{part}: {text}");
        let at = text.find(part).unwrap();
        assert!(at > last, "{part} is out of order: {text}");
        last = at;
    }
    assert_eq!(text.matches(CODING_SYSTEM_PROMPT).count(), 1);
    assert!(!text.contains(crate::engine::DEFAULT_AGENT_SYSTEM_PROMPT));
}

/// An instruction file that is left out is said in the run's warnings, also when the prompt was composed
/// before the run, as an SDK does it.
#[test]
fn a_run_warns_of_an_instruction_file_that_is_left_out() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("AGENTS.md")).unwrap();
    std::fs::write(root.path().join("CLAUDE.md"), "second file").unwrap();
    let sandbox = invoke("sandbox.create", json!({"root_dir": root.path()})).unwrap()["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let request = json!({"name": "coder", "preset": "coding", "user_prompt": "p", "sandbox_handle": sandbox,
                         "model_config": {"provider": "openai_chat", "name": "m"}});
    let (composed, requests) = composed_run(request.clone(), &Host::default());
    assert!(system_text(&requests[0]).contains("second file"));
    let plain = run(request, &Host::default(), HANDLER_MODEL);
    invoke("handle.close", json!({"handle": sandbox})).unwrap();
    for out in [composed, plain] {
        let warnings = out["data"]["warnings"].as_array().unwrap();
        let said: Vec<_> = warnings
            .iter()
            .filter(|warning| warning["code"] == "instructions_not_loaded")
            .map(|warning| warning["message"].as_str().unwrap())
            .collect();
        assert_eq!(
            said,
            ["instruction file 'AGENTS.md' is not loaded: it is not a regular file"],
            "{out}"
        );
    }
}

/// Without a sandbox the preset works in the current folder, and what it made for the run is
/// released with it.
#[test]
fn the_coding_preset_without_a_sandbox_works_in_the_current_folder() {
    let host = Host {
        call_name: Some("bash"),
        call_arguments: Some(json!({"command": "pwd"})),
        ..Host::default()
    };
    let (_, requests) = composed_run(
        json!({"name": "coder", "preset": "coding", "user_prompt": "p",
               "model_config": {"provider": "openai_chat", "name": "m"}}),
        &host,
    );
    assert_eq!(model_tools(&requests[0]), ["bash", "edit", "read", "write"]);
    #[cfg(unix)]
    {
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        let last = requests.last().unwrap().to_string();
        assert!(last.contains(&*here.to_string_lossy()), "{last}");
    }
    let mut request = json!({"preset": "coding"});
    let resources = super::agent_definition::RunResources::acquire(&mut request).unwrap();
    let handle = request["sandbox_handle"].as_str().unwrap().to_string();
    assert!(super::global_registry().sandboxes.contains_key(&handle));
    drop(resources);
    assert!(!super::global_registry().sandboxes.contains_key(&handle));
}

#[test]
fn a_preset_ish_does_not_have_is_refused() {
    let out = run(
        json!({"name": "a", "preset": "codign", "user_prompt": "p",
               "model_config": {"provider": "openai_chat", "name": "m"}}),
        &Host::default(),
        HANDLER_MODEL,
    );
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["code"], "invalid_argument", "{out}");
    assert!(out["error"].as_str().unwrap().contains("codign"), "{out}");
    let early = invoke(
        "agent.options.validate",
        json!({"options": {"preset": "codign"}}),
    )
    .unwrap_err();
    assert!(early.to_string().contains("codign"), "{early}");
}

/// An MCP client of a stdio server that lists `tools`; `None` without Python 3 (never in CI).
fn mcp_client_listing(dir: &std::path::Path, tools: Value, test: &str) -> Option<String> {
    let python = crate::ffi::test_python::python_for(test)?;
    let server = dir.join(format!("{}.py", uuid::Uuid::new_v4()));
    std::fs::write(
        &server,
        r#"
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    answer = {"jsonrpc": "2.0", "id": message["id"]}
    if message.get("method") == "initialize":
        answer["result"] = {"protocolVersion": message["params"]["protocolVersion"],
                            "capabilities": {"tools": {}}, "serverInfo": {"name": "listing", "version": "1"}}
    elif message.get("method") == "tools/list":
        answer["result"] = {"tools": json.loads(sys.argv[1])}
    else:
        answer["error"] = {"code": -32601, "message": "Method not found"}
    print(json.dumps(answer), flush=True)
"#,
    )
    .unwrap();
    let command: Vec<String> = python
        .into_iter()
        .chain([server.to_string_lossy().into_owned(), tools.to_string()])
        .collect();
    let started = invoke(
        "mcp.transport.start_stdio",
        json!({"command": command, "timeout": 10}),
    )
    .unwrap();
    Some(started["handle"].as_str().unwrap().to_string())
}

fn new_handle(op: &str, args: Value) -> String {
    invoke(op, args).unwrap()["handle"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Beside a read-only sandbox only tools declared read-only are mounted, whoever serves them, and
/// the run names what it left out.
#[test]
fn a_read_only_sandbox_mounts_only_tools_declared_read_only() {
    let root = tempfile::tempdir().unwrap();
    let servers = tempfile::tempdir().unwrap();
    let test = "a_read_only_sandbox_mounts_only_tools_declared_read_only";
    let Some(mcp) = mcp_client_listing(
        servers.path(),
        json!([{"name": "mcp_look", "annotations": {"readOnlyHint": true}},
               {"name": "mcp_wipe", "annotations": {"readOnlyHint": true, "destructiveHint": true}},
               {"name": "mcp_change"}]),
        test,
    ) else {
        return;
    };
    // Nothing of this client is mounted, so neither is the reader of its stored results.
    let unhinted =
        mcp_client_listing(servers.path(), json!([{"name": "mcp_other"}]), test).unwrap();
    let sandbox = new_handle(
        "sandbox.create",
        json!({"root_dir": root.path(), "read_only": true}),
    );
    let plan = new_handle("plan.create", json!({}));
    let host = Host {
        call_name: Some("save"),
        ..Host::default()
    };
    let (out, requests) = composed_run(
        json!({"name": "a", "user_prompt": "p", "sandbox_handle": sandbox, "plan_handle": plan,
               "mcp_client_handles": [mcp, unhinted],
               "tools": [{"name": "lookup", "description": "d", "read_only": true},
                         {"name": "save", "description": "d"},
                         {"name": "shy", "description": "d", "mutates": false},
                         {"name": "torn", "description": "d", "read_only": true, "mutates": true}],
               "host_subagents": [{"name": "helper", "description": "d"}],
               "tool_toggles": {"delete": true, "skills": true, "context": true,
                                "subagents": true, "planner": true, "grep": true},
               "model_config": {"provider": "openai_chat", "name": "m"}}),
        &host,
    );
    for handle in [sandbox, plan, mcp, unhinted] {
        invoke("handle.close", json!({"handle": handle})).unwrap();
    }
    assert_eq!(
        model_tools(&requests[0]),
        [
            "glob",
            "grep",
            "lookup",
            "mcp_look",
            "read",
            "read_mcp_output"
        ]
    );
    // The model called `save` all the same: the host was never asked.
    assert!(host.requests("save").is_empty());
    let told = not_mounted(&out).join("\n");
    for name in [
        "save",
        "shy",
        "torn",
        "mcp_change",
        "mcp_wipe",
        "mcp_other",
        "update_plan",
        "helper",
        "delete",
        "skills",
        "context",
        "subagents",
        "planner",
    ] {
        assert!(told.contains(&format!("'{name}'")), "{name}: {told}");
    }
    for name in ["lookup", "mcp_look", "grep"] {
        assert!(!told.contains(&format!("'{name}'")), "{name}: {told}");
    }
}

/// An agent that takes the tools of a read-only sandbox and not the sandbox itself works in that
/// sandbox all the same, so its run is in read-only mode. The sandbox it takes itself comes first.
#[test]
fn the_tools_of_a_read_only_sandbox_make_the_run_read_only() {
    let root = tempfile::tempdir().unwrap();
    let read_only = new_handle(
        "sandbox.create",
        json!({"root_dir": root.path(), "read_only": true}),
    );
    let writable = new_handle("sandbox.create", json!({"root_dir": root.path()}));
    let mut tools = invoke("sandbox.tools", json!({"handle": read_only})).unwrap()["tools"]
        .as_array()
        .unwrap()
        .clone();
    tools.push(json!({"name": "save", "description": "d"}));
    let mut request = json!({"name": "a", "user_prompt": "p", "tools": tools,
        "host_subagents": [{"name": "helper", "description": "d"}],
        "tool_toggles": {"planner": true, "context": true, "subagents": true},
        "model_config": {"provider": "openai_chat", "name": "m"}});
    // Rust runs the sandbox's tools itself, or (what composing without the host's facts says) the
    // host serves every tool it sent.
    for host_served in [false, true] {
        let host = Host {
            call_name: Some("save"),
            ..Host::default()
        };
        let (out, requests) = if host_served {
            composed_run(request.clone(), &host)
        } else {
            let out = run(request.clone(), &host, HANDLER_MODEL);
            assert_eq!(out["ok"], true, "{out}");
            (out, host.requests("__ish_model"))
        };
        assert_eq!(
            model_tools(&requests[0]),
            ["glob", "grep", "read"],
            "host served: {host_served}"
        );
        assert!(host.requests("save").is_empty());
        let told = not_mounted(&out).join("\n");
        for name in ["save", "helper", "planner", "context", "subagents"] {
            assert!(told.contains(&format!("'{name}'")), "{name}: {told}");
        }
    }

    request["sandbox_handle"] = json!(writable);
    request["tool_toggles"]["subagents"] = json!(false);
    let host = Host {
        call_name: Some("save"),
        ..Host::default()
    };
    let (out, requests) = composed_run(request.clone(), &host);
    let names = model_tools(&requests[0]);
    for name in ["bash", "save", "task", "update_plan", "write_context"] {
        assert!(names.iter().any(|n| n == name), "{name}: {names:?}");
    }
    assert_eq!(host.requests("save").len(), 1);
    assert!(not_mounted(&out).is_empty(), "{out}");
    // `agent.configuration` says what the run goes by.
    let resolved = |request: &Value| {
        invoke("agent.configuration", json!({"agent": request})).unwrap()["read_only"].clone()
    };
    request.as_object_mut().unwrap().remove("user_prompt");
    assert_eq!(resolved(&request), false);
    request.as_object_mut().unwrap().remove("sandbox_handle");
    assert_eq!(resolved(&request), true);
    for handle in [read_only, writable] {
        invoke("handle.close", json!({"handle": handle})).unwrap();
    }
}

/// `planner`, `subagents`, `skills` and `context` mount their tools without an object of the
/// caller's; the toggled children read the workspace with tools the run itself does not mount.
#[test]
fn the_tool_group_toggles_mount_their_tools() {
    let root = tempfile::tempdir().unwrap();
    let skill = root.path().join(".agents/skills/tidy");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: tidy\ndescription: Tidies the folder.\n---\nTidy it.\n",
    )
    .unwrap();
    let sandbox = invoke("sandbox.create", json!({"root_dir": root.path()})).unwrap()["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let host = Host {
        call_name: Some("task"),
        call_arguments: Some(json!({"subagent_name": "explorer", "task": "look"})),
        ..Host::default()
    };
    let request = |toggles: Value| {
        json!({"name": "a", "user_prompt": "p", "sandbox_handle": sandbox, "max_turns": 3,
               "tool_toggles": toggles,
               "model_config": {"provider": "openai_chat", "name": "m"}})
    };
    let (_, requests) = composed_run(
        request(json!({"planner": true, "subagents": true, "skills": true, "context": true})),
        &host,
    );
    let names = model_tools(&requests[0]);
    for name in [
        "bash",
        "update_plan",
        "task",
        "activate_skill",
        "write_context",
    ] {
        assert!(names.iter().any(|n| n == name), "{name}: {names:?}");
    }
    assert!(!names.iter().any(|n| n == "grep"), "{names:?}");
    let text = system_text(&requests[0]);
    assert!(
        text.contains("tidy") && text.contains("`explorer`"),
        "{text}"
    );
    let child = requests
        .iter()
        .find(|request| system_text(request).contains("read-only explorer subagent"))
        .expect("the explorer ran");
    assert_eq!(model_tools(child), ["glob", "grep", "read"]);
    let plain = Host::default();
    let (_, requests) = composed_run(request(json!({"planner": false})), &plain);
    assert_eq!(model_tools(&requests[0]), ["bash", "edit", "read", "write"]);
    invoke("handle.close", json!({"handle": sandbox})).unwrap();
    // A toggle whose tool needs a workspace the agent does not have is named.
    let (out, _) = composed_run(
        json!({"name": "a", "user_prompt": "p", "tool_toggles": {"grep": true, "subagents": true},
               "model_config": {"provider": "openai_chat", "name": "m"}}),
        &Host::default(),
    );
    assert_eq!(not_mounted(&out).len(), 2, "{out}");
}

/// An operation through the JSON entry point, its `data`.
fn operation(name: &str, payload: Value) -> Value {
    let envelope: Value =
        serde_json::from_str(&super::ish_invoke_json(name, &payload.to_string())).unwrap();
    assert_eq!(envelope["ok"], true, "{name}: {envelope}");
    envelope["data"].clone()
}

/// A skill catalog that holds `deploy`, active when `active`.
fn deploy_catalog(active: bool) -> String {
    let catalog = operation("skills.create", json!({}))["handle"].clone();
    operation(
        "skills.register",
        json!({"handle": catalog, "name": "deploy", "description": "d", "content": "c"}),
    );
    if active {
        operation(
            "skills.activate",
            json!({"handle": catalog, "name": "deploy"}),
        );
    }
    catalog.as_str().unwrap().to_string()
}

fn gated_payload(agent_catalog: &str, tool_catalog: &str) -> Value {
    json!({
        "name": "gated",
        "instructions": "s",
        "user_prompt": "p",
        "model_config": {"provider": "openai_chat", "name": "m"},
        "skill_catalog_handle": agent_catalog,
        "tools": [{
            "name": "echo", "description": "d", "staged": true,
            "requires_skill": "deploy", "skill_catalog_handle": tool_catalog,
            "parameters": {"type": "object", "properties": {"x": {"type": "integer"}}},
        }],
    })
}

fn offers_echo(host: &Host) -> bool {
    host.requests("__ish_model")[0]["tools"]
        .as_array()
        .is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool.to_string().contains("\"echo\""))
        })
}

#[test]
fn a_tool_is_gated_by_the_skill_catalog_it_names() {
    let agent = operation("skills.create", json!({}))["handle"].clone();
    let agent = agent.as_str().unwrap();
    for active in [true, false] {
        let own = deploy_catalog(active);
        let host = Host::default();
        let out = run(
            gated_payload(agent, &own),
            &host,
            HANDLER_MODEL | HANDLER_TOOL_STAGES,
        );
        // The scripted model calls `echo` either way; only an offered tool makes the run count.
        assert!(!active || out["ok"] == true, "{out}");
        assert_eq!(offers_echo(&host), active, "{out}");
    }
}

#[test]
fn a_tool_skill_catalog_of_another_kind_is_refused() {
    let agent = deploy_catalog(true);
    let store = operation("persistence.create", json!({}))["handle"].clone();
    let out = run(
        gated_payload(&agent, store.as_str().unwrap()),
        &Host::default(),
        HANDLER_MODEL | HANDLER_TOOL_STAGES,
    );
    assert_eq!(out["ok"], false, "{out}");
    let error = out["error"].as_str().unwrap();
    assert!(error.contains("Invalid skill catalog handle"), "{out}");
}

#[test]
fn a_closed_tool_skill_catalog_is_refused() {
    let agent = deploy_catalog(true);
    let own = deploy_catalog(true);
    operation("handle.close", json!({"handle": own}));
    let out = run(
        gated_payload(&agent, &own),
        &Host::default(),
        HANDLER_MODEL | HANDLER_TOOL_STAGES,
    );
    assert_eq!(out["ok"], false, "{out}");
    let error = out["error"].as_str().unwrap();
    assert!(error.contains("Invalid skill catalog handle"), "{out}");
}

#[test]
fn a_tool_skill_catalog_that_is_not_text_is_refused_and_named() {
    let agent = deploy_catalog(true);
    for given in [json!(5), json!(true), json!({})] {
        let mut payload = gated_payload(&agent, &agent);
        payload["tools"][0]["skill_catalog_handle"] = given;
        let host = Host::default();
        let out = run(payload, &host, HANDLER_MODEL | HANDLER_TOOL_STAGES);
        assert_eq!(out["code"], "invalid_type", "{out}");
        let error = out["error"].as_str().unwrap();
        assert!(error.contains("tools[0].skill_catalog_handle"), "{out}");
        assert!(host.requests("__ish_model").is_empty(), "{out}");
    }
}
