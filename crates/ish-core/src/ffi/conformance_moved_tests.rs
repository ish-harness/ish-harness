//! Assertions the shared conformance cases used to make through raw calls: internal operations, an unknown
//! operation, and payloads no typed SDK request can hold (a fraction for an integer member, a string for a
//! boolean, a number for a string, an array for a map). They test the Rust core, not the SDKs, so they live here with
//! the same inputs and the same expected answers; the shared cases keep only what the public typed SDK path expresses.

use serde_json::{json, Value};

fn call(operation: &str, payload: Value) -> Value {
    serde_json::from_str(&super::ish_invoke_json(operation, &payload.to_string()))
        .expect("an envelope")
}

fn data(operation: &str, payload: Value) -> Value {
    let envelope = call(operation, payload);
    assert_eq!(envelope["ok"], true, "{operation}: {envelope}");
    envelope["data"].clone()
}

fn error(operation: &str, payload: Value) -> String {
    let envelope = call(operation, payload);
    assert_eq!(envelope["ok"], false, "{operation}: {envelope}");
    envelope["error"].as_str().expect("error text").to_string()
}

#[test]
fn an_unknown_operation_is_refused_with_its_name() {
    assert_eq!(
        error("not.a.real.operation", json!({})),
        "Unknown operation 'not.a.real.operation'"
    );
}

#[test]
fn offload_output_refuses_a_non_string_output() {
    let dir = std::env::temp_dir().join(format!("ish-offload-{}", std::process::id()));
    assert_eq!(
        error(
            "context.offload_output",
            json!({"output": 3, "directory": dir.to_string_lossy()})
        ),
        "TypeError: output must be a string"
    );
}

#[test]
fn statistics_percentiles_summarise_values() {
    let answer = data("statistics.percentiles", json!({"values": [1, 2, 3, 4]}));
    assert_eq!(
        answer,
        json!({"count": 4, "p50": 2.0, "p95": 3.0, "p99": 3.0})
    );
}

#[test]
fn approval_snapshot_prepare_builds_the_pending_snapshot() {
    let answer = data(
        "approval.snapshot.prepare",
        json!({"snapshot_id": "snap-1", "history": [],
               "action": {"id": "call-1", "name": "deploy", "arguments": {"env": "prod"}}}),
    );
    assert_eq!(
        answer,
        json!({
            "history": [{"content": "", "role": "assistant", "tool_calls": [
                {"arguments": {"env": "prod"}, "id": "call-1", "name": "deploy"}]}],
            "pending_actions": [{"arguments": {"env": "prod"}, "id": "call-1", "name": "deploy"}],
            "snapshot_data": {"snapshot_id": "snap-1"},
            "status": "pending_approval"
        })
    );
}

#[test]
fn fractional_limits_are_refused_for_every_integer_member() {
    for (operation, member, message) in [
        (
            "events.mailbox.create",
            "max_queue_messages",
            "max_queue_messages must be a non-negative integer in range",
        ),
        (
            "events.mailbox.create",
            "max_queue_bytes",
            "max_queue_bytes must be a non-negative integer in range",
        ),
        (
            "events.mailbox.create",
            "max_message_bytes",
            "max_message_bytes must be a non-negative integer in range",
        ),
        (
            "events.mailbox.create",
            "max_tenant_backlog_bytes",
            "max_tenant_backlog_bytes must be a non-negative integer in range",
        ),
        (
            "a2a.create",
            "max_messages",
            "max_messages must be a non-negative integer in range",
        ),
        (
            "a2a.create",
            "max_bytes",
            "max_bytes must be a non-negative integer in range",
        ),
    ] {
        assert_eq!(
            error(operation, json!({member: 1.5})),
            message,
            "{operation} {member}"
        );
    }
    let a2a = data("a2a.create", json!({}))["handle"].clone();
    assert_eq!(
        error("a2a.history", json!({"handle": a2a, "limit": 1.5})),
        "limit must be a non-negative integer in range"
    );
    let store = data("persistence.create", json!({"mode": "memory"}))["handle"].clone();
    assert_eq!(
        error(
            "persistence.create",
            json!({"mode": "memory", "capacity": 1.5})
        ),
        "capacity must be a non-negative integer in range"
    );
    assert_eq!(
        error(
            "persistence.trace.list",
            json!({"handle": store, "limit": 1.5})
        ),
        "limit must be a non-negative integer in range"
    );
    assert_eq!(
        error(
            "persistence.workflow.list",
            json!({"handle": store, "limit": 1.5})
        ),
        "limit must be a non-negative integer in range"
    );
}

fn run_error(model: Value) -> String {
    error(
        "agent.run",
        json!({"name": "model-option-probes", "model_config": model,
               "instructions": "Follow the user instruction exactly.",
               "user_prompt": "Return the expected response."}),
    )
}

/// A listener standing where a provider would be: a request refused before dispatch never connects to it, while a dead
/// port would fail a dispatched request the same way for a different reason.
fn provider_listener() -> std::net::TcpListener {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn was_not_contacted(listener: &std::net::TcpListener) -> bool {
    matches!(listener.accept(), Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock)
}

fn model_with(base_url: &str, member: &str, value: Value) -> Value {
    let mut model = json!({"provider": "openai_chat", "model": "gpt-4.1",
                           "base_url": base_url, "api_key": "conformance-test-key"});
    model[member] = value;
    model
}

#[test]
fn model_options_of_the_wrong_kind_are_refused_before_dispatch() {
    let listener = provider_listener();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    assert_eq!(
        run_error(model_with(&base_url, "retry_attempts", json!(1.5))),
        "TypeError: model_config.retry_attempts must be an integer"
    );
    assert_eq!(
        run_error(model_with(&base_url, "max_output_tokens", json!(1.5))),
        "TypeError: model_config.max_output_tokens must be an integer"
    );
    assert_eq!(
        run_error(model_with(&base_url, "extra_headers", json!([]))),
        "ModelConfigurationError: extra_headers must be a JSON object of string values"
    );
    assert_eq!(
        run_error(model_with(&base_url, "extra_headers", json!({"x-bad": 1}))),
        "ModelConfigurationError: extra header 'x-bad' must have a string value"
    );
    assert_eq!(
        run_error(model_with(&base_url, "extra_body", json!([]))),
        "ModelConfigurationError: extra_body must be a JSON object"
    );
    assert!(was_not_contacted(&listener), "the provider was contacted");
}

#[test]
fn a_fractional_decision_retry_count_is_refused() {
    let listener = provider_listener();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let envelope = call(
        "model.decide",
        json!({"provider": "openai", "model": "gpt-decisions-conformance",
               "base_url": base_url, "api_key": "conformance-test-key",
               "retry_attempts": 1.5,
               "text": "Ticket 418 is open, has high priority, and is critical severity.",
               "questions": [{"type": "predicate", "name": "is_open", "instructions": "Is the ticket open?"}]}),
    );
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert!(
        envelope["error"]
            .as_str()
            .is_some_and(|error| error.ends_with("retry_attempts must be an integer")),
        "{envelope}"
    );
    assert_eq!(envelope["code"], "invalid_type", "{envelope}");
    assert!(was_not_contacted(&listener), "the provider was contacted");
}

#[test]
fn subagent_flags_of_the_wrong_kind_are_refused() {
    let refused = |definition: Value| {
        let mut subagent = json!({"name": "reviewer"});
        for (key, value) in definition.as_object().unwrap() {
            subagent[key] = value.clone();
        }
        error(
            "agent.run",
            json!({"name": "validation-probe",
                   "model_config": {"provider": "openai_chat", "name": "gpt-4.1",
                             "base_url": "http://127.0.0.1:9", "api_key": "conformance-test-key"},
                   "instructions": "Validate subagent configuration.", "user_prompt": "Probe.",
                   "subagents": [subagent]}),
        )
    };
    assert!(refused(json!({"pass_by_reference": "yes"}))
        .contains("pass_by_reference must be a boolean"));
    assert!(refused(json!({"return_direct": 1})).contains("return_direct must be a boolean"));
}

#[test]
fn otel_exporter_presets_resolve_their_endpoint_and_headers() {
    let expected = [
        (
            json!({"headers": {}}),
            json!({"endpoint": "http://localhost:4318/v1/traces", "headers": {}}),
        ),
        (
            json!({"preset": "langfuse", "langfuse_host": "https://traces.example///", "api_key": "public",
                   "secret_key": "secret", "headers": {"x-custom": "kept"}}),
            json!({"endpoint": "https://traces.example/api/public/otel/v1/traces",
                   "headers": {"x-custom": "kept", "Authorization": "Basic cHVibGljOnNlY3JldA=="}}),
        ),
        (
            json!({"preset": "langtrace", "endpoint": "https://custom.example/v1/traces", "api_key": "trace-token",
                   "headers": {"x-custom": "kept"}}),
            json!({"endpoint": "https://custom.example/v1/traces",
                   "headers": {"x-custom": "kept", "x-api-key": "trace-token"}}),
        ),
        (
            json!({"preset": "phoenix"}),
            json!({"endpoint": "http://localhost:6006/v1/traces", "headers": {}}),
        ),
    ];
    for (request, resolved) in expected {
        assert_eq!(
            data("otel.resolve_exporter", request.clone()),
            resolved,
            "{request}"
        );
    }
    let wrapper = data(
        "otel.resolve_exporter",
        json!({"preset": "langtrace", "api_key": "trace-token", "headers": {"x-custom": "kept"}}),
    );
    assert_eq!(wrapper["endpoint"], "https://api.langtrace.ai/api/trace");
    assert_eq!(wrapper["headers"]["x-custom"], "kept");
    assert_eq!(wrapper["headers"]["x-api-key"], "trace-token");
}

#[test]
fn otel_lifecycle_spans_export_as_one_resource_span_payload() {
    let context = json!({"trace_id": "trace-otel-model", "span_id": "span-otel-model",
        "parent_span_id": "span-otel-parent", "entity_type": "model", "entity_name": "gpt-4.1",
        "input_payload": [{"role": "user", "content": "Find the status."}],
        "output_payload": {"content": "Operational."}, "duration_ms": 125.0,
        "metadata": {"prompt_tokens": 8, "completion_tokens": 3}});
    for genai in [false, true] {
        let span = data(
            "otel.lifecycle_span",
            json!({"service_name": "conformance-otel", "mode": "full", "context": context,
                   "genai": genai, "now_ns": 1_700_000_000_000_000_000u64}),
        );
        assert_eq!(span["name"], "model:gpt-4.1", "genai={genai}: {span}");
    }
    let span = data(
        "otel.lifecycle_span",
        json!({"service_name": "conformance-otel-network", "mode": "digest", "context": context,
               "genai": false, "now_ns": 1_700_000_000_000_000_000u64}),
    );
    let payload = data(
        "otel.export_payload",
        json!({"service_name": "conformance-otel-network", "spans": [span]}),
    );
    let resource = &payload["resourceSpans"][0];
    let service = resource["resource"]["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|attribute| attribute["key"] == "service.name")
        .unwrap();
    assert_eq!(service["value"]["stringValue"], "conformance-otel-network");
    let spans = resource["scopeSpans"][0]["spans"].as_array().unwrap();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0]["name"], "model:gpt-4.1");
}

#[test]
fn a_fractional_worker_id_is_refused_by_agent_run() {
    let envelope = call(
        "agent.run",
        json!({"user_prompt": "hi", "model_config": {"provider": "gemini", "model": "gemini-2.5-flash"},
               "worker_id": 1.5}),
    );
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert!(
        envelope["error"]
            .as_str()
            .is_some_and(|error| error.ends_with("worker_id must be an integer")),
        "{envelope}"
    );
    assert_eq!(envelope["code"], "invalid_type", "{envelope}");
}

#[test]
fn reconcile_resume_refuses_a_non_boolean_process_stopped() {
    let store = data("persistence.create", json!({"mode": "memory"}))["handle"].clone();
    let envelope = call(
        "persistence.snapshot.reconcile_resume",
        json!({"handle": store, "snapshot_id": "snap", "resolution": "completed",
               "process_stopped": "yes"}),
    );
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert!(envelope["error"]
        .as_str()
        .unwrap()
        .contains("process_stopped must be a boolean"));
    assert_eq!(envelope["code"], "invalid_type");
}

#[test]
fn typed_forms_of_the_reshaped_case_steps_keep_their_errors() {
    // `server.notify_webhook` with only the members of its request type.
    let message = error(
        "server.notify_webhook",
        json!({"url": "http://127.0.0.1:9/hook", "snapshot_id": "s", "reason": "r", "action": {},
               "max_redirects": 99, "allow_private_hosts": true}),
    );
    assert!(
        message.contains("max_redirects must be between 0 and"),
        "{message}"
    );
    // `context.append` with its `content` member on a missing key.
    let context = data("context.create", json!({}))["handle"].clone();
    assert_eq!(
        error(
            "context.append",
            json!({"handle": context, "key": "gone", "content": "x"})
        ),
        "Key 'gone' not found in context store"
    );
}

#[test]
fn a_failed_decision_carries_its_billed_usage_in_the_error_details() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(ish_testkit::stub_server::StubServer::start(vec![
        ish_testkit::stub_server::Reply::json(
            200,
            &json!({"content":[],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":5}}),
        ),
    ]));
    let envelope = call(
        "model.decide",
        json!({"provider": "anthropic", "model": "claude-haiku-4-5",
               "base_url": format!("{}/v1", server.url()), "api_key": "conformance-test-key",
               "text": "Ticket 418 is open.",
               "questions": [{"type": "predicate", "name": "is_open", "instructions": "Open?"}]}),
    );
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert_eq!(envelope["code"], "unclassified_error", "{envelope}");
    assert_eq!(
        envelope["details"],
        json!({"input_tokens": 10, "output_tokens": 5}),
        "{envelope}"
    );
}

/// Core and the standalone server give the same envelope for a refused decision.
#[cfg(feature = "server")]
#[test]
fn a_refused_decision_has_the_same_envelope_in_both_hosts() {
    use ish_server::CoreHost;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let refused = || ish_testkit::stub_server::Reply::text(401, "no");
    let server = runtime.block_on(ish_testkit::stub_server::StubServer::start(vec![
        refused(),
        refused(),
    ]));
    let request = json!({"provider": "anthropic", "model": "claude-haiku-4-5",
        "base_url": format!("{}/v1", server.url()), "api_key": "conformance-test-key",
        "text": "t", "questions": [{"type": "predicate", "name": "q", "instructions": "?"}]});
    let core = call("model.decide", request.clone());
    let standalone: Value = serde_json::from_slice(
        &ish_server::StandaloneCoreHost
            .invoke("model.decide", request.to_string().as_bytes())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(core, standalone);
}
