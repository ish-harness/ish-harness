//! Tests of the operation changes of the 0.2.0 simple API: one mailbox kind, one cycle-detector record, binary
//! `data` members, per-call sandbox limits, the eval run handle, snake_case enum values and a Rust-made span id.

use super::ish_invoke_json;
use serde_json::{json, Value};

fn call(op: &str, args: Value) -> Value {
    serde_json::from_str(&ish_invoke_json(op, &args.to_string())).unwrap()
}

fn data(op: &str, args: Value) -> Value {
    let out = call(op, args);
    assert_eq!(out["ok"], true, "{op}: {out}");
    out["data"].clone()
}

#[test]
fn one_mailbox_kind_is_durable_with_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("one.sqlite");
    let memory = data("events.mailbox.create", json!({}));
    assert_eq!(memory["sqlite_synchronous"], Value::Null);
    let durable = data("events.mailbox.create", json!({"path": path}));
    assert_eq!(durable["sqlite_synchronous"], "FULL");
    let handle = durable["handle"].as_str().unwrap();
    assert!(handle.starts_with("mailbox_"), "one handle kind: {handle}");
    data(
        "events.mailbox.send",
        json!({"handle": handle, "topic": "t", "payload": "p"}),
    );
    let stats = data("events.mailbox.stats", json!({"handle": handle}));
    assert_eq!(stats["len"], 1);
    assert_eq!(stats["overflow_policy"], Value::Null);
    // The same operations serve an in-memory mailbox.
    let memory_handle = memory["handle"].as_str().unwrap();
    data(
        "events.mailbox.send",
        json!({"handle": memory_handle, "topic": "t", "payload": "p"}),
    );
    assert_eq!(
        data("events.mailbox.stats", json!({"handle": memory_handle}))["overflow_policy"],
        "drop_oldest"
    );
    // claim/ack are durable-only; an in-memory mailbox refuses them.
    let refused = call(
        "events.durable_mailbox.claim",
        json!({"handle": memory_handle, "lease_seconds": 5}),
    );
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    // Each option belongs to one kind.
    let no_path = call(
        "events.mailbox.create",
        json!({"sqlite_synchronous": "off"}),
    );
    assert_eq!(no_path["code"], "invalid_argument", "{no_path}");
    let with_path = call(
        "events.mailbox.create",
        json!({"path": dir.path().join("two.sqlite"), "overflow_policy": "reject"}),
    );
    assert_eq!(with_path["code"], "invalid_argument", "{with_path}");
    // The removed durable operations are gone.
    for gone in ["open", "send", "pop", "stats"] {
        let out = call(&format!("events.durable_mailbox.{gone}"), json!({}));
        assert_eq!(out["ok"], false, "{gone}");
    }
}

#[test]
fn cycle_detector_record_hashes_the_payload() {
    let detector = data("cycle_detector.create", json!({}));
    let handle = detector["handle"].as_str().unwrap();
    let first = data(
        "cycle_detector.record",
        json!({"handle": handle, "tool_name": "search", "payload": {"q": "a"}}),
    );
    assert!(
        first["record"].is_object() || first["record"].is_null(),
        "{first}"
    );
    let again = data(
        "cycle_detector.record",
        json!({"handle": handle, "tool_name": "search", "payload": {"q": "a"}}),
    );
    assert!(
        again["repeated_calls"].as_u64() >= first["repeated_calls"].as_u64(),
        "{first} {again}"
    );
    assert_eq!(call("cycle_detector.record_event", json!({}))["ok"], false);
    // The tool name is required.
    let missing = call("cycle_detector.record", json!({"handle": handle}));
    assert_eq!(missing["code"], "invalid_argument", "{missing}");
}

#[test]
fn binary_members_are_base64_data() {
    let objects = data("data.object.create", json!({}));
    let handle = objects["handle"].as_str().unwrap();
    let stored = data(
        "data.object.store",
        json!({"handle": handle, "data": "AAEC/w=="}),
    );
    let reference = stored["reference"].as_str().unwrap().to_owned();
    let got = data(
        "data.object.get",
        json!({"handle": handle, "reference": reference}),
    );
    assert_eq!(got["data"], "AAEC/w==");
    // Text is the alternative form; one of the two is required.
    let by_text = data("data.object.store", json!({"handle": handle, "text": "hi"}));
    let got = data(
        "data.object.get",
        json!({"handle": handle, "reference": by_text["reference"]}),
    );
    assert_eq!(got["text"], "hi");
    let neither = call("data.object.store", json!({"handle": handle}));
    assert_eq!(neither["code"], "invalid_argument", "{neither}");
    let bad = call(
        "data.object.store",
        json!({"handle": handle, "data": "***"}),
    );
    assert_eq!(bad["ok"], false, "{bad}");
    let digest = data("crypto.sha256", json!({"data": "YWJj"}));
    assert_eq!(
        digest["sha256"],
        data("crypto.sha256", json!({"text": "abc"}))["sha256"]
    );
}

#[test]
fn sandbox_execute_takes_per_call_limits() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = data("sandbox.create", json!({"root": dir.path()}));
    let handle = sandbox["handle"].as_str().unwrap();
    let out = data(
        "sandbox.execute",
        json!({"handle": handle, "command": "echo limited", "max_cpu_seconds": 5,
               "kernel_isolation": false}),
    );
    assert!(
        out["output"]
            .as_str()
            .unwrap_or_default()
            .contains("limited"),
        "{out}"
    );
    let wrong = call(
        "sandbox.execute",
        json!({"handle": handle, "command": "echo x", "max_cpu_seconds": "many"}),
    );
    assert_eq!(wrong["ok"], false, "{wrong}");
}

#[test]
fn closing_an_eval_run_releases_it() {
    let prepared = data(
        "eval.run.prepare",
        json!({"scheduler": true, "concurrency": 2, "cases": [{"id": "a", "input": "x"}, {"id": "b", "input": "y"}]}),
    );
    let run = prepared["run_handle"].as_str().unwrap();
    assert!(run.starts_with("evalrun_"), "{run}");
    assert_eq!(data("handle.close", json!({"handle": run}))["closed"], true);
    assert_eq!(
        data("handle.close", json!({"handle": run}))["closed"],
        false
    );
}

#[test]
fn eval_records_the_next_case_without_an_assignment_id() {
    let prepared = data(
        "eval.run.prepare",
        json!({"scheduler": true, "concurrency": 2, "cases": [{"id": "a", "input": "x"}, {"id": "b", "input": "y"}]}),
    );
    let run = prepared["run_handle"].as_str().unwrap();
    for _ in 0..2 {
        let recorded = call(
            "eval.run.record_case",
            json!({"run_handle": run, "agent_result": {"content": "ok", "history": []}}),
        );
        assert_eq!(recorded["ok"], true, "{recorded}");
    }
    let third = call(
        "eval.run.record_case",
        json!({"run_handle": run, "agent_result": {"content": "ok", "history": []}}),
    );
    assert_eq!(third["ok"], false, "{third}");
    data("handle.close", json!({"handle": run}));
}

#[test]
fn enum_values_are_snake_case_on_the_wire() {
    let created = data("persistence.create", json!({"mode": "memory"}));
    assert_eq!(created["wal_mode"], "memory");
    let pascal = call("persistence.create", json!({"mode": "Memory"}));
    assert_eq!(pascal["ok"], false, "{pascal}");
    let bus = data(
        "events.mailbox.create",
        json!({"overflow_policy": "reject"}),
    );
    assert_eq!(
        data("events.mailbox.stats", json!({"handle": bus["handle"]}))["overflow_policy"],
        "reject"
    );
}

#[test]
fn a_child_trace_context_gets_a_span_id_from_rust() {
    let parent = json!({"traceparent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"});
    let child = data("trace.context.child", json!({"parent": parent}));
    let span = child["traceparent"]["parent_id"].as_str().unwrap();
    assert_eq!(span.len(), 16);
    assert_ne!(span, "b7ad6b7169203331");
    assert_eq!(
        child["traceparent"]["trace_id"],
        "0af7651916cd43dd8448eb211c80319c"
    );
    let formatted = data(
        "trace.context.format",
        json!({"context": {"trace_id": "0af7651916cd43dd8448eb211c80319c", "parent_id": span}}),
    );
    assert!(formatted["traceparent"]
        .as_str()
        .unwrap()
        .ends_with(&format!("{span}-01")));
    let missing = call("trace.context.child", json!({}));
    assert_eq!(missing["code"], "invalid_argument", "{missing}");
}

#[test]
fn a_subscription_names_its_pattern() {
    let bus = data("events.create", json!({}));
    let handle = bus["handle"].as_str().unwrap();
    let missing = call("events.subscribe", json!({"handle": handle}));
    assert_eq!(missing["code"], "invalid_argument", "{missing}");
    assert!(
        missing["error"].as_str().unwrap().contains("pattern"),
        "{missing}"
    );
    data(
        "events.subscribe",
        json!({"handle": handle, "pattern": "task.*"}),
    );
}

#[test]
fn a_mcp_command_is_one_string() {
    let array = call("mcp.transport.start", json!({"command": ["npx", "x"]}));
    assert_eq!(array["code"], "invalid_argument", "{array}");
}

#[test]
fn a_reused_store_answers_the_wire_mode_string_creation_answers() {
    let created = data("persistence.resolve", json!({}));
    assert_eq!(created["wal_mode"], "memory");
    let reused = data("persistence.resolve", json!({"handle": created["handle"]}));
    assert_eq!(reused["wal_mode"], "memory");
    assert_eq!(reused["created"], false);
    assert_eq!(reused["wal_mode"], created["wal_mode"]);
    let info = data("persistence.info", json!({"handle": created["handle"]}));
    assert_eq!(info["wal_mode"], reused["wal_mode"]);
}

#[test]
fn both_mailbox_kinds_pop_the_same_shape() {
    let dir = tempfile::tempdir().unwrap();
    let memory = data("events.mailbox.create", json!({}));
    let durable = data(
        "events.mailbox.create",
        json!({"path": dir.path().join("shape.sqlite")}),
    );
    let mut seen = Vec::new();
    for mailbox in [&memory, &durable] {
        let handle = mailbox["handle"].as_str().unwrap();
        for payload in [json!({"a": [1, 2]}), json!("text"), json!(7)] {
            data(
                "events.mailbox.send",
                json!({"handle": handle, "topic": "t", "payload": payload}),
            );
        }
        let mut popped = Vec::new();
        for _ in 0..3 {
            let message = data("events.mailbox.pop", json!({"handle": handle}))["message"].clone();
            popped.push(message["payload"].clone());
        }
        assert_eq!(
            data("events.mailbox.pop", json!({"handle": handle}))["message"],
            Value::Null
        );
        seen.push(popped);
    }
    assert_eq!(seen[0], seen[1], "one mailbox, one result shape");
}

#[test]
fn a_durable_mailbox_creates_the_directories_of_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("a").join("b").join("mail.sqlite");
    let created = data("events.mailbox.create", json!({"path": nested}));
    assert!(nested.is_file());
    data("handle.close", json!({"handle": created["handle"]}));
    // A relative path works too.
    let relative = format!("ish-mailbox-test-{}/m.sqlite", std::process::id());
    let created = data("events.mailbox.create", json!({"path": relative}));
    assert!(std::path::Path::new(&relative).is_file());
    data("handle.close", json!({"handle": created["handle"]}));
    let _ = std::fs::remove_dir_all(relative.split('/').next().unwrap());
    // A path that cannot be a file is an error naming the path, not a panic.
    let refused = call("events.mailbox.create", json!({"path": dir.path()}));
    assert_eq!(refused["ok"], false, "{refused}");
}

#[test]
fn a_sandbox_rooted_at_a_file_is_an_invalid_argument_naming_root_dir() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("plain.txt");
    std::fs::write(&file, "x").unwrap();
    let refused = call("sandbox.create", json!({"root_dir": file}));
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    assert!(
        refused["error"].as_str().unwrap().contains("root_dir"),
        "{refused}"
    );
    let wrong_type = call("sandbox.create", json!({"root_dir": 7}));
    assert_eq!(wrong_type["code"], "invalid_argument", "{wrong_type}");
    assert_eq!(
        call("sandbox.create", json!({"root_dir": dir.path()}))["ok"],
        true
    );
}

#[test]
fn an_invalid_graph_is_an_invalid_argument_naming_the_node() {
    // 0.1.8 refused a last node without an outgoing edge too (ish-workflows graph.rs): `END` must be an edge target.
    let graph = data("workflow.graph.create", json!({"entry": "a"}));
    let handle = graph["handle"].as_str().unwrap();
    data(
        "workflow.graph.add_node",
        json!({"handle": handle, "name": "a"}),
    );
    let open_end = call("workflow.graph.validate", json!({"handle": handle}));
    assert_eq!(open_end["code"], "invalid_argument", "{open_end}");
    assert!(
        open_end["error"].as_str().unwrap().contains("node 'a'"),
        "{open_end}"
    );
    data(
        "workflow.graph.add_edge",
        json!({"handle": handle, "source": "a", "target": "END"}),
    );
    assert_eq!(
        call("workflow.graph.validate", json!({"handle": handle}))["ok"],
        true
    );
    // An edge to a node that does not exist names that node.
    data(
        "workflow.graph.add_edge",
        json!({"handle": handle, "source": "a", "target": "ghost"}),
    );
    let unknown = call("workflow.graph.validate", json!({"handle": handle}));
    assert_eq!(unknown["code"], "invalid_argument", "{unknown}");
    assert!(
        unknown["error"].as_str().unwrap().contains("'ghost'"),
        "{unknown}"
    );
}

#[test]
fn responses_leave_out_unset_optional_members() {
    let miss = data(
        "approval.actions.index",
        json!({"tool_name": "deploy", "arguments": {"env": "dev"},
               "approved_actions": [{"name": "deploy", "arguments": {"env": "prod"}}]}),
    );
    assert_eq!(miss, json!({}));
    let bind = data("server.validate_bind", json!({}));
    assert!(
        bind.get("public_base_url").is_none() && bind.get("webhook_url").is_none(),
        "{bind}"
    );
    let mailbox = data("events.mailbox.create", json!({}));
    let empty = data("events.mailbox.pop", json!({"handle": mailbox["handle"]}));
    assert_eq!(empty, json!({}));
}

#[test]
fn a_fresh_irreversible_claim_has_no_completed_result() {
    let store = data("persistence.create", json!({"mode": "memory"}));
    let claim = data(
        "persistence.intent.claim_irreversible",
        json!({"handle": store["handle"], "intent": {"intent_id": "i1", "step_id": "s1",
               "idempotency_key": "i1:s1", "tool_name": "charge", "arguments": {},
               "capability_tier": "neither", "status": "pending_intent",
               "created_at": 1.0, "updated_at": 1.0}}),
    );
    assert_eq!(claim["claimed"], true, "{claim}");
    assert!(claim.get("completed_result").is_none(), "{claim}");
}

#[test]
fn a_step_completed_with_a_null_result_is_replayed_not_run_again() {
    let store = data("persistence.create", json!({"mode": "memory"}));
    let intent = json!({"intent_id": "n1", "step_id": "s1", "idempotency_key": "n1:s1",
        "tool_name": "charge", "arguments": {}, "capability_tier": "neither",
        "status": "pending_intent", "created_at": 1.0, "updated_at": 1.0});
    let claim = || {
        data(
            "persistence.intent.claim_irreversible",
            json!({"handle": store["handle"], "intent": intent}),
        )
    };
    assert_eq!(claim()["claimed"], true);
    data(
        "persistence.intent.update",
        json!({"handle": store["handle"], "intent_id": "n1", "status": "completed", "result": null}),
    );
    // The result is null, so `completed_result` is absent; `claimed: false` is what says it ran.
    let replay = claim();
    assert_eq!(replay["claimed"], false, "{replay}");
    assert!(replay.get("completed_result").is_none(), "{replay}");
}
