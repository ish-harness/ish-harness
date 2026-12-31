//! The operations behind the generated MetricsInterceptor, OTelInterceptor, McpClient and McpToolSet facades:
//! lifecycle observers built and validated in Rust, an exporter's resolved settings, one MCP transport constructor
//! that picks stdio or HTTP, and one typed operation per MCP transport action.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use serde_json::{json, Value};

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_core::ffi::ish_invoke_json(op, &payload.to_string())).unwrap()
}

fn data(op: &str, payload: Value) -> Value {
    let envelope = call(op, payload);
    assert_eq!(envelope["ok"], true, "{op}: {envelope}");
    envelope["data"].clone()
}

#[test]
fn metrics_observer_is_the_agent_run_lifecycle_observer() {
    let handle = data("metrics.create", json!({}))["handle"].clone();
    let observer = data(
        "metrics.observer",
        json!({"handle": handle, "events": ["after_tool"], "entity_types": ["tool"]}),
    )["observer"]
        .clone();
    assert_eq!(
        observer,
        json!({"kind": "metrics", "handle": handle, "events": ["after_tool"], "entity_types": ["tool"]})
    );
    let bare = data("metrics.observer", json!({"handle": handle}))["observer"].clone();
    assert_eq!(bare, json!({"kind": "metrics", "handle": handle}));
    let bad_event = call(
        "metrics.observer",
        json!({"handle": handle, "events": ["bogus"]}),
    );
    assert_eq!(bad_event["code"], "invalid_argument", "{bad_event}");
    assert_eq!(
        call("metrics.observer", json!({"handle": "metrics_missing"}))["ok"],
        false
    );
    data("handle.close", json!({"handle": handle}));
}

#[test]
fn otel_exporter_reports_its_resolved_settings() {
    let created = data(
        "otel.exporter.create",
        json!({"export_to_memory": true, "genai": true}),
    );
    let handle = created["handle"].clone();
    assert_eq!(created["service_name"], "ish-agent");
    assert_eq!(created["trace_export_data"], "digest");
    assert_eq!(created["export_to_memory"], true);
    assert_eq!(created["disabled"], false);
    assert_eq!(created["genai"], true);
    assert_eq!(created["preset"], Value::Null);
    let described = data("otel.exporter.describe", json!({"handle": handle}));
    assert_eq!(described["endpoint"], created["endpoint"]);
    assert_eq!(described["headers"], json!({}));
    let observer = data("otel.exporter.observer", json!({"handle": handle}))["observer"].clone();
    assert_eq!(observer, json!({"kind": "otel_exporter", "handle": handle}));
    data("handle.close", json!({"handle": handle}));
    assert_eq!(
        call("otel.exporter.describe", json!({"handle": handle}))["ok"],
        false
    );
}

#[test]
fn mcp_transport_start_takes_exactly_one_transport() {
    for (payload, message) in [
        (json!({}), "requires command (stdio) or url (HTTP)"),
        (json!({"command": ["x"]}), "command must be a string"),
        (json!({"command": "  "}), "command must not be empty"),
        (
            json!({"command": "x", "url": "http://127.0.0.1:9"}),
            "not both",
        ),
        (
            json!({"url": "http://127.0.0.1:9", "cwd": "/"}),
            "cwd does not apply to an http MCP transport",
        ),
        (
            json!({"command": "x", "headers": {"a": "b"}}),
            "headers does not apply to an stdio MCP transport",
        ),
    ] {
        let refused = call("mcp.transport.start", payload);
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        assert!(
            refused["error"]
                .as_str()
                .unwrap_or_default()
                .contains(message),
            "{refused}"
        );
    }
}

#[test]
fn mcp_transport_actions_refuse_an_unknown_handle() {
    for op in [
        "mcp.transport.list_tools",
        "mcp.transport.list_resources",
        "mcp.transport.list_prompts",
    ] {
        let refused = call(op, json!({"handle": "mcp_missing"}));
        assert_eq!(refused["ok"], false, "{op}: {refused}");
        assert!(refused["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Invalid MCP client handle"));
    }
}
