//! The `details` object of every error code of `error-codes.json` against what Rust writes: the typed run errors by value,
//! the failures that reach the C ABI through an operation, and every call site in the sources by its member names.

use super::{compare, load, sources};
use ish_core::ffi::ish_invoke_json;
use ish_engine::errors::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The published details of a code as a closed object schema.
fn details_schema(catalogue: &Value, code: &str) -> Value {
    let entry = &catalogue["codes"][code];
    assert!(entry.is_object(), "error-codes.json has no code {code}");
    json!({
        "type": "object",
        "properties": entry["details"],
        "required": entry.get("required").cloned().unwrap_or_else(|| json!([])),
    })
}

fn mismatches(catalogue: &Value, code: &str, details: &Value, what: &str) -> Vec<String> {
    let schema = details_schema(catalogue, code);
    let mut errors = Vec::new();
    compare(
        details,
        &schema,
        &schema,
        &format!("{what}: {code}.details"),
        false,
        &mut errors,
    );
    errors
}

/// The place of a variant in the list below. A new variant does not compile until it has one.
fn place(error: &CoreRunnerError) -> usize {
    match error {
        CoreRunnerError::ApprovalRequired(_) => 0,
        CoreRunnerError::SourceRegisterResolution(_) => 1,
        CoreRunnerError::ToolDispatch(_) => 2,
        CoreRunnerError::BudgetExceeded(_) => 3,
        CoreRunnerError::ModelUsage(_) => 4,
        CoreRunnerError::ModelFailure(_) => 5,
        CoreRunnerError::HostHandleAccess(_) => 6,
        CoreRunnerError::SecurityPolicyViolation(_) => 7,
        CoreRunnerError::GuardrailViolation(_) => 8,
        CoreRunnerError::CostConfiguration(_) => 9,
        CoreRunnerError::StructuredOutputConfiguration(_) => 10,
        CoreRunnerError::Checkpoint(_) => 11,
        CoreRunnerError::SessionHistory(_) => 12,
        CoreRunnerError::InvalidHistory(_) => 13,
        CoreRunnerError::InvalidPromptImage { .. } => 14,
        CoreRunnerError::Trace(_) => 15,
        CoreRunnerError::ToolExecution(_) => 16,
        CoreRunnerError::ContextOverflow(_) => 17,
        CoreRunnerError::StructuredOutput(_) => 18,
        CoreRunnerError::LifecycleHook(_) => 19,
        CoreRunnerError::DataPlane(_) => 20,
        CoreRunnerError::Other(_) => 21,
        CoreRunnerError::SandboxUnavailable(_) => 22,
        CoreRunnerError::RequestConfiguration(_) => 23,
    }
}
const PLACES: usize = 24;

fn run_errors() -> Vec<CoreRunnerError> {
    use CoreRunnerError as E;
    let text = || "why".to_string();
    let tool = || "lookup".to_string();
    let approval = |paused_state| {
        E::ApprovalRequired(Box::new(ApprovalRequiredDetails {
            reason: text(),
            snapshot_id: "s".into(),
            action: json!({"name": "lookup", "arguments": {}, "id": "c"}),
            paused_state,
        }))
    };
    let mut errors = vec![
        approval(
            json!({"history": [], "source_data": {}, "inherited_source_data": {}, "spent": {"turns": 1}}),
        ),
        // A pause whose run state is unknown.
        approval(Value::Null),
        E::BudgetExceeded(BudgetExceededDetails {
            reason: text(),
            total_tokens: 3,
            total_cost_usd: 0.5,
        }),
        E::ModelFailure(ish_models::ModelError::ContextOverflow(text())),
        E::ModelFailure(ish_models::ModelError::ProviderResponse {
            status: Some(429),
            message: text(),
            retry_after_seconds: Some(120.5),
        }),
        E::ModelFailure(ish_models::ModelError::MissingCredential {
            message: text(),
            variables: vec!["KEY".into()],
        }),
        E::HostHandleAccess(HostHandleAccessError::Cancelled),
        E::HostHandleAccess(HostHandleAccessError::Denied {
            calling_agent: "a".into(),
            target_tool: tool(),
            resource: "context".into(),
            handle: "h".into(),
            callback_failure: None,
        }),
        E::RequestConfiguration(text()),
        E::GuardrailViolation(GuardrailViolationDetails {
            stage: "input".into(),
            violation_type: "content_policy".into(),
            message: text(),
        }),
        E::CostConfiguration(text()),
        E::StructuredOutputConfiguration(text()),
        E::SessionHistory(text()),
        E::InvalidHistory(text()),
        E::InvalidPromptImage {
            index: 1,
            reason: text(),
        },
        E::Trace(text()),
        E::ToolExecution(text()),
        E::SandboxUnavailable(text()),
        E::ContextOverflow(text()),
        E::StructuredOutput(text()),
        E::LifecycleHook(text()),
        E::Other(text()),
    ];
    for marker in [None, Some("ish-secret:1".to_string())] {
        errors.push(E::SecurityPolicyViolation(Box::new(
            SecurityPolicyViolationDetails {
                target_tool: tool(),
                argument_path: "to".into(),
                marker,
                error: ish_data_plane::masking::SecurityPolicyError::UnissuedToken("t".into()),
            },
        )));
    }
    for class in [
        "DataPlanePolicyError",
        "DataPlanePolicyViolationError",
        "MissingHandleError",
        "AmbiguityError",
        "no class",
    ] {
        errors.push(E::DataPlane(format!("{class}: why")));
    }
    use SourceRegisterResolutionError as S;
    errors.extend(
        [
            S::Missing {
                reference: "r".into(),
                target_tool: tool(),
            },
            S::AmbiguousLocal {
                reference: "r".into(),
                sources: vec!["a".into(), "b".into()],
            },
            S::AmbiguousInherited {
                reference: "r".into(),
                sources: vec!["a".into(), "b".into()],
            },
            S::PolicyError { message: text() },
        ]
        .map(E::SourceRegisterResolution),
    );
    errors.extend(
        [
            ToolDispatchError::InvalidArguments { tool_name: tool() },
            ToolDispatchError::InvalidUnfoldStrategy { tool_name: tool() },
            ToolDispatchError::EmptyUnfoldArray {
                parameter_name: "p".into(),
                tool_name: tool(),
            },
            ToolDispatchError::FanOutLimitExceeded {
                call_count: 9,
                limit: 3,
            },
            ToolDispatchError::UnknownTool { tool_name: tool() },
        ]
        .map(E::ToolDispatch),
    );
    errors.extend(
        [
            ModelUsageError::UnpricedCachedTokens,
            ModelUsageError::UnpricedCall { model: None },
            ModelUsageError::InvalidEstimatedCost,
            ModelUsageError::MissingCostProvenance,
            ModelUsageError::InvalidCostProvenance(text()),
            ModelUsageError::NonFiniteAggregateCost,
        ]
        .map(E::ModelUsage),
    );
    errors.extend(
        [
            RunnerCheckpointError::InvalidOptions,
            RunnerCheckpointError::MissingLogger,
            RunnerCheckpointError::Execution(text()),
        ]
        .map(E::Checkpoint),
    );
    errors
}

/// Failures an operation answers, with the code each has.
fn operation_errors() -> Vec<(&'static str, &'static str, Value)> {
    let cycle = json!({"target_agent": "lead", "depth": 1, "chain": ["lead"], "max_depth": 4, "enforce": true});
    let deep = json!({"target_agent": "third", "depth": 2, "chain": ["lead", "second"], "max_depth": 2, "enforce": true});
    let folder = std::env::temp_dir();
    let context = data(invoke("context.create", json!({})), "handle");
    let sandbox = data(
        invoke("sandbox.create", json!({"root_dir": folder})),
        "handle",
    );
    vec![
        ("subagent_cycle", "subagent.guard.check", cycle),
        ("subagent_depth_exceeded", "subagent.guard.check", deep),
        (
            "invalid_type",
            "subagent.guard.check",
            json!({"target_agent": "a", "depth": 0, "chain": [], "max_depth": 1, "enforce": 7}),
        ),
        (
            "context_key_not_found",
            "context.read_formatted",
            json!({"handle": context, "key": "gone"}),
        ),
        (
            "permission_denied",
            "sandbox.read_file",
            json!({"handle": sandbox, "path": "../../../../etc/hostname"}),
        ),
        (
            "file_not_found",
            "context.file.read",
            json!({"storage_dir": folder, "filename": "gone.txt"}),
        ),
        (
            "file_not_found",
            "skills.read_reference",
            json!({"skill_dir": folder, "skill_name": "s", "relative_path": "gone.md"}),
        ),
    ]
}

fn invoke(operation: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap()
}

fn data(envelope: Value, member: &str) -> Value {
    assert_eq!(envelope["ok"], true, "{envelope}");
    envelope["data"][member].clone()
}

#[test]
fn the_details_of_every_typed_run_error_match_error_codes_json() {
    let catalogue = load("error-codes.json");
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut written: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for error in run_errors() {
        seen.insert(place(&error));
        let (code, details) = error.abi_error_details();
        let code = code.unwrap_or("unclassified_error");
        found.extend(mismatches(
            &catalogue,
            code,
            &details,
            &format!("{error:?}"),
        ));
        written
            .entry(code)
            .or_default()
            .extend(details.as_object().unwrap().keys().cloned());
    }
    assert_eq!(
        seen.len(),
        PLACES,
        "every variant has a value here: {seen:?}"
    );
    // The codes only the runner raises: what the catalogue lists is written by one of the values.
    for (code, members) in &written {
        let others = sources::details_sites()
            .iter()
            .any(|site| site.code.as_deref() == Some(code));
        if others || *code == "unclassified_error" {
            continue;
        }
        for member in catalogue["codes"][*code]["details"]
            .as_object()
            .unwrap()
            .keys()
        {
            // `prompt_response` adds these: see the test of a failed ACP prompt.
            let of_a_prompt = ["stop_reason", "event", "ext"].contains(&member.as_str());
            if !members.contains(member) && !of_a_prompt {
                found.push(format!(
                    "{code}.details.{member} is published and never written"
                ));
            }
        }
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn the_details_an_operation_answers_match_error_codes_json() {
    let catalogue = load("error-codes.json");
    let mut found = Vec::new();
    for (code, operation, payload) in operation_errors() {
        let envelope = invoke(operation, payload);
        assert_eq!(envelope["code"], code, "{operation}: {envelope}");
        found.extend(mismatches(
            &catalogue,
            code,
            &envelope["details"],
            operation,
        ));
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// Call sites whose details are not an object literal, each with where its members are checked instead.
const COMPUTED: &[(&str, &str, &str)] = &[
    (
        "ish-core/ffi/c_api.rs",
        "\"approval_required\", text, details",
        "a paused workflow or graph step: c_api.rs a_paused_steps_details_are_members_of_the_catalogue",
    ),
    (
        "ish-engine/session/compact.rs",
        "failure[\"details\"].take()",
        "a typed run error's own details",
    ),
    (
        "ish-core/ffi.rs",
        "&refusal.code",
        "subagent.guard.check, among the operation errors",
    ),
    (
        "ish-core/ffi.rs",
        "\"unclassified_error\", &failure.message, json!(billed)",
        "BilledTokens, below",
    ),
    (
        "ish-core/ffi/sessions.rs",
        "error.code.as_str()",
        "a UiError: the call sites that build one",
    ),
    (
        "ish-core/ffi/sessions.rs",
        "error[\"code\"]",
        "a typed run error's own details",
    ),
    (
        "ish-core/ffi/host_wire_shape.rs",
        "envelope[\"code\"]",
        "the_details_of_a_refused_request_member_match_error_codes_json",
    ),
    (
        "ish-core/ffi/permissions.rs",
        "\"security_policy_violation\"",
        "the message alone",
    ),
    (
        "ish-core/ffi/context_memory.rs",
        "\"file_not_found\"",
        "among the operation errors",
    ),
    (
        "ish-core/ffi/context_memory.rs",
        "code, &message",
        "among the operation errors",
    ),
    (
        "ish-data-plane/acp/mapping.rs",
        "Value::Object(details)",
        "the_details_of_a_failed_acp_prompt",
    ),
    (
        "ish-engine/session/turn.rs",
        "details",
        "an InvalidHistory, among the typed run errors",
    ),
    (
        "ish-server/lib.rs",
        "json!({\"kind\": kind})",
        "invalid_request.kind, checked by the server's own tests",
    ),
];

#[test]
fn every_call_site_writes_only_the_details_error_codes_json_lists() {
    let catalogue = load("error-codes.json");
    let sites = sources::details_sites();
    assert!(sites.len() > 15, "only {} call sites found", sites.len());
    let mut found = Vec::new();
    let mut computed = BTreeSet::new();
    for site in &sites {
        match (&site.code, &site.members) {
            (Some(code), Some(members)) => {
                let entry = &catalogue["codes"][code];
                if !entry.is_object() {
                    found.push(format!("{}: no code {code}: {}", site.file, site.text));
                    continue;
                }
                for member in members {
                    if entry["details"].get(member).is_none() {
                        found.push(format!(
                            "{}: {code}.details.{member} is written and not listed: {}",
                            site.file, site.text
                        ));
                    }
                }
                for required in entry["required"].as_array().into_iter().flatten() {
                    if !members.iter().any(|member| required == member) {
                        found.push(format!(
                            "{}: {code}.details.{required} is required and not written: {}",
                            site.file, site.text
                        ));
                    }
                }
            }
            _ => {
                match COMPUTED
                    .iter()
                    .position(|(file, start, _)| site.file == *file && site.text.starts_with(start))
                {
                    Some(at) => {
                        computed.insert(at);
                    }
                    None => found.push(format!(
                        "{}: list this site in COMPUTED (code {:?}): {}",
                        site.file, site.code, site.text
                    )),
                }
            }
        }
    }
    assert_eq!(
        computed.len(),
        COMPUTED.len(),
        "a listed call site is gone: only {computed:?} are left"
    );
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// What a request is refused with for a member its type does not have, or for a value of no wire shape.
#[test]
fn the_details_of_a_refused_request_member_match_error_codes_json() {
    let catalogue = load("error-codes.json");
    let mut paths = BTreeSet::new();
    for (operation, request) in [
        ("sandbox.create", r#"{"root":"/nowhere"}"#),
        (
            "agent.request.layer",
            r#"{"layers":[{"\u0000undeclared":["bogus"]}]}"#,
        ),
    ] {
        let operation = std::ffi::CString::new(operation).unwrap();
        let request = std::ffi::CString::new(request).unwrap();
        // SAFETY: both texts are NUL-terminated and live through the call.
        let answer = unsafe { ish_core::ffi::ish_ffi_call(operation.as_ptr(), request.as_ptr()) };
        // SAFETY: `answer` is the text the call returned, freed once, below.
        let text = unsafe { std::ffi::CStr::from_ptr(answer) }
            .to_str()
            .unwrap()
            .to_owned();
        unsafe { ish_core::ffi::ish_ffi_free(answer) };
        let refused: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        assert!(refused["details"]["name"].is_string(), "{refused}");
        paths.insert(refused["details"].get("path").is_some());
        let found = mismatches(
            &catalogue,
            "invalid_argument",
            &refused["details"],
            "unknown option",
        );
        assert!(found.is_empty(), "{}", found.join("\n"));
    }
    // one at the top of a request, which has no path, and one inside it
    assert_eq!(paths.len(), 2);
}

/// A failed decision's bill joins `unclassified_error`.
#[test]
fn the_bill_of_a_failed_decision_matches_error_codes_json() {
    let catalogue = load("error-codes.json");
    let billed = json!(ish_models::decisions::BilledTokens {
        input_tokens: 3,
        output_tokens: 1,
    });
    let found = mismatches(&catalogue, "unclassified_error", &billed, "model.decide");
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// A prompt that failed answers its client with the turn's own error, the stop reason and the event.
#[test]
fn the_details_of_a_failed_acp_prompt_match_error_codes_json() {
    let catalogue = load("error-codes.json");
    let mut found = Vec::new();
    let mut codes = BTreeSet::new();
    for reason in ["error", "context_overflow", "interrupted"] {
        for error in run_errors() {
            let (code, details) = error.abi_error_details();
            let event = ish_data_plane::events::CoreEvent {
                event_id: "s:1".into(),
                session_id: "s".into(),
                sequence: 1,
                kind: ish_data_plane::events::kind::TURN_END.into(),
                time_ms: 1,
                parent_tool_call_id: None,
                child_sequence: None,
                payload: json!({"stop_reason": reason, "error": {"code": code, "details": details}}),
            };
            let refused =
                ish_data_plane::acp::mapping::prompt_response(&event, vec![event.to_json()])
                    .unwrap_err();
            let code = refused.code.as_str();
            if codes.insert((reason, code)) {
                found.extend(mismatches(
                    &catalogue,
                    code,
                    &refused.details,
                    "session/prompt",
                ));
            }
        }
    }
    assert!(codes.len() > 5, "{codes:?}");
    assert!(found.is_empty(), "{}", found.join("\n"));
}
