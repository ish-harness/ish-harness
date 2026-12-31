//! What a caller gave wrongly is answered with a code that says so, never `unclassified_error`.

use serde_json::{json, Value};

fn call(operation: &str, payload: Value) -> Value {
    serde_json::from_str(&super::ish_invoke_json(operation, &payload.to_string()))
        .expect("an envelope")
}

fn refused(operation: &str, payload: Value, code: &str, says: &str) {
    let answer = call(operation, payload.clone());
    let error = answer["error"].as_str().unwrap_or_default();
    assert!(
        answer["code"] == code && error.contains(says),
        "{operation} {payload}: {answer}"
    );
}

fn validate(options: Value, code: &str, says: &str) {
    refused(
        "agent.options.validate",
        json!({ "options": options }),
        code,
        says,
    );
}

#[test]
fn options_validate_refuses_what_a_run_refuses() {
    for (delegation, says) in [
        (json!({}), "delegation.depth is required"),
        (
            json!({"depth": "one"}),
            "delegation.depth must be an integer",
        ),
        (
            json!({"depth": 1, "max_depth": "x"}),
            "delegation.max_depth must be an integer",
        ),
        (
            json!({"depth": 1, "chain": "a"}),
            "delegation.chain must be an array of strings",
        ),
        (
            json!({"depth": 1, "chain": [7]}),
            "delegation.chain[0] must be a string",
        ),
        (
            json!({"depth": 1, "usage_scope": 7}),
            "delegation.usage_scope must be a string",
        ),
    ] {
        validate(
            json!({ "delegation": delegation }),
            "invalid_delegation",
            says,
        );
    }
    validate(
        json!({"delegation": {"depth": 1, "zz": 1}}),
        "invalid_argument",
        "unknown option 'zz'",
    );
    validate(
        json!({"delegation": {"depth": 9, "max_depth": 2}}),
        "subagent_depth_exceeded",
        "",
    );
    for schema in [
        json!({"properties": 5}),
        json!({"not": {}}),
        json!({"$ref": "#/$defs/none"}),
    ] {
        validate(
            json!({ "structured_output_schema": schema }),
            "structured_output_configuration",
            "",
        );
    }
    validate(
        json!({"host_persistence": {"hooks": ["nope"]}}),
        "invalid_argument",
        "host_persistence.hooks entries must be among",
    );
    let accepted = call(
        "agent.options.validate",
        json!({"options": {
            "delegation": {"depth": 1, "chain": ["a"]},
            "structured_output_schema": {"type": "object", "x-order": [], "required": []},
        }}),
    );
    assert_eq!(accepted["ok"], true, "{accepted}");
}

#[test]
fn a_wrong_value_is_an_invalid_argument() {
    for timeout in [0, -1] {
        refused(
            "runner.options.validate",
            json!({ "timeout_seconds": timeout }),
            "invalid_argument",
            "timeout_seconds must be a positive finite number",
        );
    }
    validate(
        json!({"context_window_tokens": 1}),
        "invalid_argument",
        "context_window_tokens",
    );
    refused(
        "runner.checkpoint.get",
        json!({"persistence_handle": "persistence_none", "run_id": "r"}),
        "invalid_argument",
        "Invalid persistence handle",
    );
    refused(
        "workflow.run_step",
        json!({}),
        "invalid_argument",
        "requires operation",
    );
}

/// The handle an operation that creates something answers with.
fn created(operation: &str, payload: Value) -> Value {
    let answer = call(operation, payload);
    let handle = answer["data"]["handle"].clone();
    assert!(handle.is_string(), "{operation}: {answer}");
    handle
}

#[test]
fn a_refused_value_has_its_code_from_where_it_is_checked() {
    let parent = json!({"traceparent": format!("00-{}-{}-01", "1".repeat(32), "2".repeat(16))});
    for (operation, payload, says) in [
        (
            "approval.actions.validate",
            json!({"approved_actions": [{"name": 1}]}),
            "approved_actions entries require",
        ),
        (
            "runner.checkpoint.fingerprint",
            json!({}),
            "requires an explicit execution_fingerprint",
        ),
        (
            "runner.checkpoint.fingerprint",
            json!({"execution_fingerprint": " "}),
            "execution_fingerprint must be a non-empty string",
        ),
        (
            "eval.validate_cases",
            json!({"cases": [{"id": "a", "input": "x"}, {"id": "a", "input": "y"}]}),
            "Duplicate",
        ),
        (
            "eval.validate_cases",
            json!({"cases": [{"id": "a"}]}),
            "requires string input",
        ),
        (
            "eval.validate_cases",
            json!({"cases": [{"id": "a", "input": "x", "expected_zz": 1}]}),
            "unsupported assertion",
        ),
        (
            "trace.context.child",
            json!({"parent": parent, "child_span_id": "2".repeat(16)}),
            "must differ from its parent ID",
        ),
        (
            "data.blob.create",
            json!({"cache_capacity_bytes": -1}),
            "cache_capacity_bytes must be a non-negative integer",
        ),
        (
            "crypto.info",
            json!({"payload_bytes": -1}),
            "payload_bytes must be a non-negative integer",
        ),
        (
            "tool.schema_from_signature",
            json!({"function": {"parameters": [{}]}}),
            "needs a name",
        ),
        (
            "subagent.definition.normalize",
            json!({"definition": {"name": ""}}),
            "non-empty name",
        ),
        (
            "server.sse_frame",
            json!({"event_type": "a\nb"}),
            "SSE event type",
        ),
        (
            "agent.resume.plan",
            json!({"snapshot": {}, "approved": true}),
            "missing snapshot_id",
        ),
        (
            "server.route",
            json!({"method": "POST", "target": "/v1/approvals/s", "body": "{}"}),
            "approved is required",
        ),
    ] {
        refused(operation, payload, "invalid_argument", says);
    }
    refused(
        "subagent.definition.normalize",
        json!({"definition": 5}),
        "invalid_type",
        "a subagent definition must be an object",
    );
    refused(
        "server.route",
        json!({"method": "POST", "target": "/v1/approvals/s", "body": r#"{"approved":"yes"}"#}),
        "invalid_type",
        "approved must be a boolean",
    );
}

#[test]
fn what_names_nothing_in_a_store_is_an_argument() {
    let store = created("persistence.create", json!({}));
    let jobs = created("async_jobs.create", json!({}));
    for (operation, payload, says) in [
        (
            "runner.checkpoint.get",
            json!({"handle": store, "run_id": " x"}),
            "run_id must be",
        ),
        (
            "runner.checkpoint.reconcile",
            json!({"handle": store, "run_id": "x", "expected_revision": 0, "sequence": 0, "state": {}}),
            "does not exist",
        ),
        (
            "eval.run.claim",
            json!({"handle": store, "run_id": "a", "claimed_at": -1}),
            "claimed_at must be finite and non-negative",
        ),
        (
            "eval.run.list",
            json!({"handle": store, "limit": 0}),
            "limit must be between 1 and 1000",
        ),
        (
            "eval.run.save",
            json!({"handle": store, "run_id": "a", "artifact": {}}),
            "missing artifact_version",
        ),
        (
            "workflow.approve",
            json!({"handle": store, "snapshot_id": "zz"}),
            "was not found",
        ),
        (
            "persistence.side_effect.finish",
            json!({"handle": store, "intent_id": "zz", "error": "x"}),
            "Unknown side-effect intent",
        ),
        (
            "async_job.format",
            json!({"action": "validate_name", "subagent_name": " "}),
            "subagent name must not be blank",
        ),
        (
            "async_jobs.complete",
            json!({"handle": jobs, "job_id": "nope"}),
            "Unknown job",
        ),
        (
            "async_jobs.reconcile",
            json!({"handle": jobs, "job_id": "nope", "outcome": "zz", "detail": "d"}),
            "Outcome must be",
        ),
    ] {
        refused(operation, payload, "invalid_argument", says);
    }
}

#[test]
fn a_refusal_of_access_is_permission_denied() {
    let folder = tempfile::tempdir().unwrap();
    let directory = folder.path().to_str().unwrap();
    let sandbox = created("sandbox.create", json!({"root_dir": directory}));
    for (operation, payload, says) in [
        (
            "context.check_storage_path",
            json!({"storage_dir": directory, "filename": "../x"}),
            "Access outside storage_dir is denied",
        ),
        (
            "sandbox.resolve",
            json!({"handle": sandbox, "path": "../../outside"}),
            "Access denied",
        ),
    ] {
        refused(operation, payload, "permission_denied", says);
    }
}

#[test]
fn a_whole_float_is_the_integer_and_a_negative_count_is_an_argument() {
    let index = created("bm25.create", json!({}));
    let mut arguments = json!({"handle": index, "query": "x", "top_k": 5.0});
    assert_eq!(
        super::request_walk::wrong_type("bm25.search", &mut arguments),
        None
    );
    assert_eq!(arguments["top_k"].as_u64(), Some(5));
    validate_ok(json!({"tools": [{"name": "t", "max_result_chars": 5000.0}]}));
    validate(
        json!({"tools": [{"name": "t", "max_result_chars": -1}]}),
        "invalid_argument",
        "tools[0].max_result_chars must be a non-negative integer",
    );
    validate(
        json!({"tools": [{"name": "t", "max_result_chars": 1.5}]}),
        "invalid_type",
        "tools[0].max_result_chars must be a non-negative integer",
    );
}

fn validate_ok(options: Value) {
    let answer = call("agent.options.validate", json!({ "options": options }));
    assert_eq!(answer["ok"], true, "{answer}");
}

#[test]
fn options_validate_refuses_duplicate_tools_and_unreadable_approvals() {
    validate(
        json!({"tools": [{"name": "a"}, {"name": "a"}]}),
        "invalid_argument",
        "Duplicate tool name: a",
    );
    validate(
        json!({"approved_actions": [{"name": 1}]}),
        "invalid_argument",
        "approved_actions entries require",
    );
    validate(
        json!({"approved_actions": 5}),
        "invalid_type",
        "approved_actions must be an array or None",
    );
}

/// A saved snapshot that does not decode is what the store holds, not a mistake of the call.
#[test]
fn a_stored_snapshot_that_does_not_decode_is_not_an_argument() {
    let store = created("persistence.create", json!({}));
    let saved = call(
        "persistence.snapshot.save",
        json!({"handle": store, "snapshot_id": "s", "payload": {
            "snapshot_id": "s",
            "status": "pending_approval",
            "history_json": r#"[{"content": []}]"#,
            "pending_actions_json": r#"[{"id": "c", "name": "write", "arguments": {}}]"#,
        }}),
    );
    assert_eq!(saved["ok"], true, "{saved}");
    let answer = call(
        "approval.resume.session.begin",
        json!({"persistence_handle": store, "snapshot_id": "s", "approved": true}),
    );
    assert!(
        answer["ok"] == false
            && answer["code"] != "invalid_argument"
            && answer["error"]
                .as_str()
                .unwrap()
                .contains("missing field `role`"),
        "{answer}"
    );
}

/// A code is read from these texts where no code can travel with them. A text that is reworded, added or removed
/// fails here, so that the rule that reads it is changed with it.
#[test]
fn texts_a_code_is_read_from() {
    let caps_sandbox = include_str!("../../../ish-caps/src/os_sandbox.rs");
    let separate = include_str!("../../../ish-caps/src/backend/separate.rs");
    let search = include_str!("../../../ish-caps/src/backend/search.rs");
    let file_tools = include_str!("../../../ish-caps/src/file_tools.rs");
    let reach = include_str!("../../../ish-caps/src/session_reach.rs");
    let skills = include_str!("../../../ish-context/src/skills.rs");
    let models = include_str!("../../../ish-models/src/config.rs");
    let store = include_str!("../../../ish-storage/src/wal.rs");
    let steps = include_str!("../../../ish-workflows/src/lib.rs");
    let sequence = include_str!("../../../ish-workflows/src/sequence.rs");
    let graph = include_str!("../../../ish-workflows/src/graph.rs");
    let jobs = include_str!("../../../ish-caps/src/jobs/mod.rs");
    let errors = include_str!("../../../ish-engine/src/errors.rs");
    let turn_loop = include_str!("../../../ish-engine/src/turn_loop.rs");
    let batch = include_str!("../../../ish-engine/src/batch.rs");
    let subagents = include_str!("../../../ish-engine/src/subagents.rs");
    let tools = include_str!("../../../ish-data-plane/src/tool_backend.rs");
    for (source, text, times) in [
        // permission_denied
        (caps_sandbox, "\"Access denied: ", 5),
        (separate, "\"Access denied: ", 1),
        (search, "\"Access denied: ", 1),
        (file_tools, "\"Access denied: ", 1),
        (reach, "\"Access denied: ", 1),
        (skills, "\"Access denied: ", 2),
        // invalid_argument
        (
            models,
            "\"ModelConfigurationError: temperature must be a finite number\"",
            1,
        ),
        (
            models,
            "\"ModelConfigurationError: timeout must be a positive finite number\"",
            2,
        ),
        (
            models,
            "\"ModelConfigurationError: retry_attempts must not be negative\"",
            1,
        ),
        (
            models,
            "\"ModelConfigurationError: retry_attempts must be an integer\"",
            1,
        ),
        (
            models,
            "\"ModelConfigurationError: max_output_tokens must be a positive 32-bit integer\"",
            3,
        ),
        (
            models,
            "\"ModelConfigurationError: reasoning_display must be ",
            1,
        ),
        // the codes of failures that cross the crates as text
        (store, "\"Status lookup required but not provided\"", 1),
        (steps, "\"workflow step cancelled\"", 1),
        (sequence, "\"workflow sequence cancelled\"", 2),
        (graph, "\"workflow graph cancelled\"", 1),
        (jobs, "\"job not found: {id}\"", 1),
        (errors, "\"StreamCancelled: ", 1),
        (turn_loop, "\"StreamCancelled: ", 1),
        (batch, "\"StreamCancelled: ", 1),
        (subagents, "\"StreamCancelled: ", 1),
        (tools, "\"StreamCancelled: ", 1),
        (include_str!("c_api.rs"), "\"operation cancelled\"", 3),
        (include_str!("completion.rs"), "\"operation cancelled\"", 1),
        (include_str!("host_ops.rs"), "\"operation cancelled\"", 1),
        (include_str!("server_host.rs"), "\"operation cancelled\"", 1),
        (include_str!("sessions.rs"), "\"operation cancelled\"", 1),
        (include_str!("stream.rs"), "\"operation cancelled\"", 1),
        (
            include_str!("host_ops.rs"),
            "\"no callback registered for A2A endpoint ",
            1,
        ),
        (
            include_str!("workflow.rs"),
            "\"no callback registered for workflow step ",
            1,
        ),
        (
            include_str!("host_argument_checks.rs"),
            "\"no callback registered for ",
            2,
        ),
        (
            include_str!("../ffi.rs"),
            "format!(\"no callback registered for tool ",
            1,
        ),
        (
            include_str!("c_api.rs"),
            "format!(\"no callback registered for tool ",
            1,
        ),
    ] {
        let code = source.split("\nmod tests {").next().unwrap_or(source);
        assert_eq!(code.matches(text).count(), times, "{text}");
    }
    for (member, rest) in [
        ("temperature", "be a finite number"),
        ("timeout", "be a positive finite number"),
        ("retry_attempts", "not be negative"),
        ("max_output_tokens", "be a positive 32-bit integer"),
        ("reasoning_display", "be \"summarized\" or \"omitted\""),
    ] {
        let message = format!("ModelConfigurationError: {member} must {rest}");
        assert!(super::is_bad_model_value(&message), "{message}");
    }
}

/// A history a caller gives with a result that cannot be read is the caller's mistake.
#[test]
fn an_unreadable_history_of_a_result_is_an_invalid_argument() {
    let answer = call(
        "eval.case",
        json!({"agent_result": {"history": [{"role": 5}]}, "case": {"id": "c"}}),
    );
    assert_eq!(answer["code"], "invalid_argument", "{answer}");
}

/// An approval snapshot the store does not hold, and an action result without its members, are the caller's mistakes.
#[test]
fn an_unknown_snapshot_is_an_invalid_argument() {
    let store = created("persistence.create", json!({}));
    let of = |extra: Value| {
        let mut request = json!({"handle": store, "snapshot_id": "nope"});
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        request
    };
    for (operation, request, says) in [
        ("approval.resume.inspect", of(json!({})), "not found"),
        (
            "approval.resume.begin",
            of(json!({"approved": true})),
            "not found",
        ),
        (
            "approval.resume.session.begin",
            json!({"persistence_handle": store, "snapshot_id": "nope", "approved": true}),
            "not found",
        ),
        (
            "approval.resume.save_progress",
            of(
                json!({"expected_revision": 1, "claim_token": "t", "approved": true, "history": []}),
            ),
            "not found",
        ),
        (
            "approval.resume.history",
            json!({"history": [], "action_results": [{"id": "a", "content": "x"}]}),
            "missing name",
        ),
    ] {
        refused(operation, request, "invalid_argument", says);
    }
}
