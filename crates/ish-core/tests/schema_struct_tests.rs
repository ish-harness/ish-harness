//! Every schema type that mirrors a Rust struct matches that struct (0.2.1 D.1).
//!
//! No schema-derivation crate is available, so the check walks `serde_json::to_value` of fully populated and default
//! values against the sub-schemas of `operation-schemas.json` and `error-codes.json`: every serialised key is a schema
//! property, every `required` key is serialised, an `additionalProperties: false` object has no extra key, and the
//! JSON types, enums, constants and minimums agree. A fully populated value must also serialise every schema property.
//!
//! The tests of this file check the central types by hand. `types` checks every other one and fails for a serialised Rust
//! type or a named schema type nobody accounted for; `details` does the same for the `details` object of every error.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_caps::jobs::{JobInfo, JobState, Tracking};
use ish_data_plane::types::{
    AgentResult, ChatMessage, CostRateProvenance, MessagePart, ModelUsage, StopReason, ToolCall,
    VerificationReport, Warning,
};
use ish_engine::presets::ToolToggles;
use serde_json::{json, Value};

#[path = "schema_struct/details.rs"]
mod details;
#[path = "schema_struct/sources.rs"]
mod sources;
#[path = "schema_struct/types.rs"]
mod types;

fn load(name: &str) -> Value {
    let path = format!("{}/schemas/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

fn response_schema(operation: &str) -> Value {
    load("operation-schemas.json")["operations"][operation]["response_schema"].clone()
}

fn resolve<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => reference
            .strip_prefix("#/")
            .unwrap()
            .split('/')
            .fold(root, |node, step| &node[step]),
        None => schema,
    }
}

fn type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        other => panic!("unknown schema type {other}"),
    }
}

/// Compares `value` to `schema`; when `exhaustive`, every schema property of an object must be present in `value`.
fn compare(
    value: &Value,
    schema: &Value,
    root: &Value,
    path: &str,
    exhaustive: bool,
    errors: &mut Vec<String>,
) {
    let schema = resolve(schema, root);
    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        let matching: Vec<_> = branches
            .iter()
            .filter(|branch| {
                let mut found = Vec::new();
                compare(value, branch, root, path, exhaustive, &mut found);
                found.is_empty()
            })
            .collect();
        if matching.len() != 1 {
            errors.push(format!(
                "{path}: {} oneOf branches match {value}",
                matching.len()
            ));
        }
        return;
    }
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        if !branches.iter().any(|branch| {
            let mut found = Vec::new();
            compare(value, branch, root, path, exhaustive, &mut found);
            found.is_empty()
        }) {
            errors.push(format!("{path}: no anyOf branch matches {value}"));
        }
        return;
    }
    if let Some(constant) = schema.get("const") {
        if constant != value {
            errors.push(format!("{path}: {value} is not the constant {constant}"));
        }
        return;
    }
    if let Some(kinds) = schema.get("type") {
        let kinds: Vec<&str> = match kinds {
            Value::String(kind) => vec![kind.as_str()],
            Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        if !kinds.iter().any(|kind| type_matches(kind, value)) {
            errors.push(format!("{path}: {value} is none of {kinds:?}"));
            return;
        }
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.contains(value) {
            errors.push(format!("{path}: {value} is not one of {allowed:?}"));
        }
    }
    if let (Some(minimum), Some(number)) = (
        schema.get("minimum").and_then(Value::as_f64),
        value.as_f64(),
    ) {
        if number < minimum {
            errors.push(format!("{path}: {number} is below the minimum {minimum}"));
        }
    }
    if let (Some(minimum), Some(text)) = (
        schema.get("minLength").and_then(Value::as_u64),
        value.as_str(),
    ) {
        if (text.chars().count() as u64) < minimum {
            errors.push(format!("{path}: {text:?} is shorter than {minimum}"));
        }
    }
    match value {
        Value::Object(members) => {
            let properties = schema.get("properties").and_then(Value::as_object);
            // A map: every member is of the one schema.
            if let (None, Some(sub @ Value::Object(_))) =
                (properties, schema.get("additionalProperties"))
            {
                for (key, member) in members {
                    compare(
                        member,
                        sub,
                        root,
                        &format!("{path}.{key}"),
                        exhaustive,
                        errors,
                    );
                }
            }
            if let Some(properties) = properties {
                for (key, member) in members {
                    match properties.get(key) {
                        Some(sub) => compare(
                            member,
                            sub,
                            root,
                            &format!("{path}.{key}"),
                            exhaustive,
                            errors,
                        ),
                        None => errors.push(format!(
                            "{path}.{key} is serialised but is not a schema property"
                        )),
                    }
                }
                for key in schema
                    .get("required")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if !members.contains_key(key) {
                        errors.push(format!(
                            "{path}.{key} is required by the schema but not serialised"
                        ));
                    }
                }
                // A `PromptPart` is one object for several kinds, and "the members a kind does not have are absent":
                // no single part has them all. The check of what Rust writes against it has every one of them written.
                if exhaustive && schema["title"] != "PromptPart" {
                    for key in properties.keys() {
                        if !members.contains_key(key) {
                            errors.push(format!("{path}.{key} is a schema property a fully populated value does not serialise"));
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(sub) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    compare(
                        item,
                        sub,
                        root,
                        &format!("{path}[{index}]"),
                        exhaustive,
                        errors,
                    );
                }
            }
        }
        _ => {}
    }
}

fn check(what: &str, value: &Value, schema: &Value, root: &Value, exhaustive: bool) {
    let mut errors = Vec::new();
    compare(value, schema, root, what, exhaustive, &mut errors);
    assert!(
        errors.is_empty(),
        "{what} does not match its schema:\n{}\nvalue: {value}",
        errors.join("\n")
    );
}

fn usage_schema() -> (Value, Value) {
    let root = response_schema("agent.run");
    let schema = root["properties"]["model_usages"]["items"].clone();
    (schema, root)
}

fn history_schema() -> (Value, Value) {
    let root = response_schema("agent.run");
    let schema = root["properties"]["history"]["items"].clone();
    (schema, root)
}

fn full_usage() -> ModelUsage {
    ModelUsage {
        prompt_tokens: 100,
        cached_prompt_tokens: 40,
        cache_write_tokens: 10,
        completion_tokens: 20,
        reasoning_tokens: 5,
        total_tokens: 120,
        latency_ms: 12.5,
        provider: Some("openai".into()),
        model: Some("gpt".into()),
        estimated_cost_usd: Some(0.25),
        cost_rate_provenance: Some(CostRateProvenance {
            source: "rate card".into(),
            revision: "r1".into(),
            expires_at_unix: 4_102_444_800.0,
        }),
    }
}

fn full_message() -> ChatMessage {
    ChatMessage {
        role: "assistant".into(),
        content: vec![
            MessagePart::text("hello"),
            MessagePart::image("image/png", "AAAA"),
            MessagePart::Reasoning {
                text: Some("thinking".into()),
                signature: Some("sig".into()),
                encrypted: Some("enc".into()),
                provider_data: Some(json!({"type": "reasoning", "id": "rs_1"})),
            },
        ],
        name: Some("agent".into()),
        tool_calls: Some(vec![ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: json!({"path": "a.txt"}),
        }]),
        tool_call_id: Some("call_1".into()),
    }
}

#[test]
fn model_usage_matches_its_schema() {
    let (schema, root) = usage_schema();
    let full = serde_json::to_value(full_usage()).unwrap();
    assert_eq!(
        full.as_object().unwrap().len(),
        11,
        "ModelUsage has 11 fields: {full}"
    );
    check("ModelUsage(full)", &full, &schema, &root, true);
    check(
        "ModelUsage(default)",
        &serde_json::to_value(ModelUsage::default()).unwrap(),
        &schema,
        &root,
        false,
    );
    let back: ModelUsage = serde_json::from_value(full.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(back).unwrap(),
        full,
        "ModelUsage round-trips"
    );
}

#[test]
fn cost_rate_provenance_matches_its_schema() {
    let (schema, root) = usage_schema();
    let sub = &schema["properties"]["cost_rate_provenance"];
    let value = serde_json::to_value(full_usage().cost_rate_provenance).unwrap();
    check("CostRateProvenance", &value, sub, &root, true);
}

#[test]
fn chat_message_and_parts_match_their_schema() {
    let (schema, root) = history_schema();
    check(
        "ChatMessage(full)",
        &serde_json::to_value(full_message()).unwrap(),
        &schema,
        &root,
        true,
    );
    let bare = ChatMessage {
        role: "user".into(),
        content: vec![MessagePart::text("hi")],
        name: None,
        tool_calls: None,
        tool_call_id: None,
    };
    check(
        "ChatMessage(default)",
        &serde_json::to_value(bare).unwrap(),
        &schema,
        &root,
        false,
    );
    // An assistant message that only calls tools has no parts.
    let only_calls = ChatMessage {
        content: vec![],
        ..full_message()
    };
    check(
        "ChatMessage(tool calls only)",
        &serde_json::to_value(only_calls).unwrap(),
        &schema,
        &root,
        false,
    );
    // A reasoning part with no optional member serialises only its tag.
    let bare_reasoning = serde_json::to_value(MessagePart::Reasoning {
        text: None,
        signature: None,
        encrypted: None,
        provider_data: None,
    })
    .unwrap();
    check(
        "ReasoningPart(default)",
        &bare_reasoning,
        &root["$defs"]["ReasoningPart"],
        &root,
        false,
    );
}

#[test]
fn approval_required_history_matches_the_chat_message_schema() {
    let (schema, root) = history_schema();
    let codes = load("error-codes.json");
    let details = &codes["codes"]["approval_required"]["details"]["history"];
    assert_eq!(details["x-ish-type"], "list<ChatMessage>");
    let history = serde_json::to_value(vec![full_message()]).unwrap();
    for (index, message) in history.as_array().unwrap().iter().enumerate() {
        check(
            &format!("approval_required.history[{index}]"),
            message,
            &schema,
            &root,
            true,
        );
    }
}

#[test]
fn warning_stop_reason_and_verification_match_their_schema() {
    let root = response_schema("agent.run");
    let properties = &root["properties"];
    let warning = serde_json::to_value(Warning::new("host", "careful")).unwrap();
    check(
        "Warning",
        &warning,
        &properties["warnings"]["items"],
        &root,
        true,
    );
    for reason in [
        StopReason::EndTurn,
        StopReason::EmptyFinal,
        StopReason::MaxTurns,
        StopReason::LengthError,
        StopReason::Refusal,
        StopReason::Cancelled,
    ] {
        let value = serde_json::to_value(reason).unwrap();
        assert_eq!(value, json!(reason.as_str()));
        check(
            "StopReason",
            &value,
            &properties["stop_reason"],
            &root,
            false,
        );
    }
    let listed = properties["stop_reason"]["enum"].as_array().unwrap().len();
    assert_eq!(listed, 6, "the schema lists every StopReason");
    let full = VerificationReport {
        status: "incomplete".into(),
        structured_output_configured: true,
        structured_output_validated: false,
        expected_artifacts: vec!["a".into()],
        missing_artifacts: vec!["a".into()],
    };
    check(
        "RunVerification(full)",
        &serde_json::to_value(full).unwrap(),
        &properties["verification"],
        &root,
        true,
    );
    let default = serde_json::to_value(VerificationReport::default()).unwrap();
    check(
        "RunVerification(default)",
        &default,
        &properties["verification"],
        &root,
        true,
    );
}

#[test]
fn agent_result_matches_the_agent_run_response_schema() {
    let root = response_schema("agent.run");
    let result = AgentResult {
        trace_id: "t".into(),
        content: "done".into(),
        history: vec![full_message()],
        tool_calls_count: 1,
        duration_ms: 3.5,
        total_tokens: 120,
        prompt_tokens: 100,
        completion_tokens: 20,
        reasoning_tokens: 5,
        total_cost_usd: 0.25,
        cost_is_estimate: true,
        cost_estimate_complete: true,
        data: Some(json!({"k": 1})),
        model_usages: vec![full_usage()],
        verification: VerificationReport {
            status: "passed".into(),
            ..Default::default()
        },
        stop_reason: StopReason::MaxTurns,
        warnings: vec![Warning::new("small_window", "tiny")],
    };
    let mut value = serde_json::to_value(result).unwrap();
    // The run's background jobs are added by the runner from the job registry, not by this struct.
    value["background_jobs"] = json!([]);
    check("AgentResult", &value, &root, &root, false);
}

#[test]
fn job_info_matches_the_job_schema() {
    let root = response_schema("agent.run");
    let schema = &root["properties"]["background_jobs"]["items"];
    let job = JobInfo {
        id: "job_1".into(),
        call_id: "call_1".into(),
        run_id: Some("run_1".into()),
        owner: None,
        pid: 42,
        pgid: Some(42),
        command: "sleep 1".into(),
        started_at: 1_700_000_000_000,
        state: JobState::Exited,
        exit_code: Some(0),
        signal: Some(15),
        tracking: Tracking::Session,
        unattributed: false,
        log_path: Some("jobs/call_1.log".into()),
        procs: vec![(42, 1)],
    };
    // The run response reports a job as `public_json` gives it (no `procs`, the signal by name).
    let public = JobInfo::public_json;
    assert_eq!(
        public(&job)["signal"],
        if cfg!(windows) {
            "TERMINATE"
        } else {
            "SIGTERM"
        }
    );
    check("Job(full)", &public(&job), schema, &root, true);
    let mut sparse = job;
    sparse.run_id = None;
    sparse.pgid = None;
    sparse.exit_code = None;
    sparse.signal = None;
    sparse.log_path = None;
    sparse.state = JobState::Running;
    sparse.tracking = Tracking::ProcessGroup;
    check("Job(default)", &public(&sparse), schema, &root, false);
}

#[test]
fn tool_toggles_read_every_schema_member() {
    let operations = load("operation-schemas.json");
    let request = &operations["operations"]["agent.run"]["request_schema"];
    let toggles = &request["properties"]["tool_toggles"]["properties"];
    let members: Vec<&String> = toggles.as_object().unwrap().keys().collect();
    assert_eq!(members.len(), 9, "ToolToggles has 9 members: {members:?}");
    for member in members {
        let read = ToolToggles::from_json(Some(&json!({ member.as_str(): true })));
        assert_ne!(
            read,
            ToolToggles::default(),
            "ToolToggles ignores the schema member {member}"
        );
    }
}
