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
    // The same payload is counted again, another one is not.
    assert_eq!(first["repeated_calls"], 1, "{first}");
    assert_eq!(again["repeated_calls"], 2, "{again}");
    let other = data(
        "cycle_detector.record",
        json!({"handle": handle, "tool_name": "search", "payload": {"q": "b"}}),
    );
    assert_eq!(other["repeated_calls"], 1, "{other}");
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

/// A limit the call sets is strict (a limit that cannot be applied fails the command) unless `strict_cpu` is false. Every platform
/// applies a CPU limit: Unix by `setrlimit`, Windows by the job supervisor.
#[test]
fn sandbox_execute_takes_per_call_limits() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = data("sandbox.create", json!({"root_dir": dir.path()}));
    let handle = sandbox["handle"].as_str().unwrap();
    let ran = |out: &Value| {
        assert_eq!(out["ok"], true, "{out}");
        assert!(
            out["data"]["output"]
                .as_str()
                .unwrap_or_default()
                .contains("limited"),
            "{out}"
        );
    };

    // No limit: runs on every platform.
    ran(&call(
        "sandbox.execute",
        json!({"handle": handle, "command": "echo limited", "kernel_isolation": false}),
    ));
    // A best-effort limit: runs on every platform.
    ran(&call(
        "sandbox.execute",
        json!({"handle": handle, "command": "echo limited", "max_cpu_seconds": 5,
               "strict_cpu": false, "kernel_isolation": false}),
    ));
    // A strict limit (the default for a limit the call sets).
    ran(&call(
        "sandbox.execute",
        json!({"handle": handle, "command": "echo limited", "max_cpu_seconds": 5,
               "kernel_isolation": false}),
    ));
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
        json!({"concurrency": 2, "cases": [{"id": "a", "input": "x"}, {"id": "b", "input": "y"}]}),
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
        json!({"concurrency": 2, "cases": [{"id": "a", "input": "x"}, {"id": "b", "input": "y"}]}),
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

#[test]
fn eval_prepare_run_always_returns_the_run_handle() {
    let cases = json!([{"id": "a", "input": "x"}]);
    // With and without a concurrency option, a persistence claim aside, the run has a handle.
    for request in [
        json!({"cases": cases}),
        json!({"cases": cases, "concurrency": 2}),
    ] {
        let prepared = data("eval.run.prepare", request);
        let run = prepared["run_handle"].as_str().expect("a run handle");
        assert_eq!(
            prepared["assignments"].as_array().unwrap().len(),
            1,
            "{prepared}"
        );
        let recorded = data(
            "eval.run.record_case",
            json!({"run_handle": run, "agent_result": {"content": "x", "history": []}}),
        );
        assert!(recorded["result"].is_object(), "{recorded}");
        data("handle.close", json!({"handle": run}));
    }
}

#[test]
fn a_subscription_is_always_a_non_empty_handle() {
    let bus = data("events.create", json!({}));
    let subscribed = data(
        "events.subscribe",
        json!({"handle": bus["handle"], "pattern": "a.*"}),
    );
    assert!(
        subscribed["subscription"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{subscribed}"
    );
    // A pattern that cannot be subscribed to is an error, never a null subscription.
    let bad = call(
        "events.subscribe",
        json!({"handle": bus["handle"], "pattern": 7}),
    );
    assert_eq!(bad["ok"], false, "{bad}");
}

/// The `default` a request member declares in the catalog, found by walking the operation's request schema.
fn declared_default(operation: &str, member: &str) -> Option<Value> {
    fn walk(schema: &Value, member: &str) -> Option<Value> {
        match schema {
            Value::Object(map) => {
                if let Some(found) = map
                    .get("properties")
                    .and_then(|properties| properties.get(member))
                    .and_then(|property| property.get("default"))
                {
                    return Some(found.clone());
                }
                map.values().find_map(|value| walk(value, member))
            }
            Value::Array(items) => items.iter().find_map(|value| walk(value, member)),
            _ => None,
        }
    }
    let catalog: Value =
        serde_json::from_str(include_str!("../../schemas/operation-schemas.json")).unwrap();
    walk(&catalog["operations"][operation]["request_schema"], member)
}

/// Every member whose absence Rust answers with a constant declares that constant in the catalog (so a flag that is false when absent is a
/// plain value in the SDKs and the others carry their default): the 0.2.0 sweep of the optional numbers and flags that had none.
#[test]
fn the_remaining_effective_defaults_are_declared_in_the_catalog() {
    for (operation, member, default) in [
        ("a2a.create", "max_messages", json!(4096)),
        ("a2a.create", "max_bytes", json!(67108864)),
        ("agent.request.compose", "has_executor", json!(false)),
        ("agent.request.compose", "has_agent", json!(false)),
        ("context.create", "document_max_output_chars", json!(9000)),
        ("context.create", "document_max_read_lines", json!(80)),
        ("context.create", "document_full_read_chars", json!(12000)),
        ("data.object.create", "capacity_bytes", json!(67108864)),
        ("document_index.create", "max_output_chars", json!(9000)),
        ("document_index.create", "max_read_lines", json!(80)),
        ("document_index.create", "full_read_chars", json!(12000)),
        ("document_index.search", "limit", json!(6)),
        ("events.create", "subscription_buffer", json!(1024)),
        ("events.durable_mailbox.claim", "lease_seconds", json!(30)),
        ("events.poll", "limit", json!(100)),
        ("mcp.server.dispatch", "catalog_page_size", json!(100)),
        ("mcp.server.error", "code", json!(-32603)),
        ("model.decide", "timeout", json!(60)),
        ("model.decide", "max_tokens", json!(1024)),
        ("otel.build_span", "duration_ms", json!(50)),
        ("persistence.await_durable_ack", "timeout_ms", json!(5000)),
        ("persistence.create", "sqlite_busy_timeout_ms", json!(5000)),
        ("persistence.resolve", "sqlite_busy_timeout_ms", json!(5000)),
        ("persistence.span.log", "duration_ms", json!(0)),
        ("remote_agent.run", "timeout", json!(60)),
        ("sandbox.process.format", "timeout_seconds", json!(30)),
        ("sandbox.wasm.execute", "fuel_limit", json!(100000000)),
        ("mcp.server.create", "catalog_page_size", json!(100)),
        ("workflow.graph.create", "max_steps", json!(50)),
        ("workflow.graph.add_node", "max_concurrency", json!(1)),
    ] {
        assert_eq!(
            declared_default(operation, member),
            Some(default),
            "{operation}.{member}"
        );
    }
    // Declared nowhere, on purpose: a derived value (a tool's `read_only`, `mutates` and `parallel_safe` follow each other), a
    // `configure` that keeps the current value when absent, the model configuration, which echoes only what it was given, and the
    // timeout of an MCP client, which is not one number when absent (30 seconds, and 300 for a tool call).
    for (operation, member) in [
        ("tool.from_descriptors", "read_only"),
        ("tool.from_descriptors", "parallel_safe"),
        ("sandbox.process.options", "max_cpu_seconds"),
        ("workflow.graph.configure", "max_steps"),
        ("mcp.server.configure", "catalog_page_size"),
        ("mcp.transport.start", "timeout"),
        ("mcp.transport.start_http", "timeout"),
        ("mcp.transport.start_stdio", "timeout"),
        ("model.provider.normalize", "store"),
        ("model.provider.normalize", "retry_attempts"),
    ] {
        assert_eq!(
            declared_default(operation, member),
            None,
            "{operation}.{member}"
        );
    }
}

#[test]
fn a_declared_default_is_what_an_absent_member_does() {
    // The catalog declares the value Rust uses when the member is absent.
    for (operation, member, default) in [
        ("bm25.search", "top_k", json!(5)),
        ("sandbox.process.format", "exit_code", json!(0)),
        ("otel.exporter.create", "export_timeout_ms", json!(5000)),
        ("model.decide", "retry_attempts", json!(3)),
        ("agent.run", "max_artifact_retries", json!(2)),
        ("eval.run.prepare", "capture_inputs", json!(true)),
        ("subagent.task.prepare", "accepts_context", json!(false)),
        ("workflow.reconcile_claim", "process_stopped", json!(false)),
        ("agent.run", "circuit_breaker_threshold", json!(3)),
        ("events.create", "diagnostic_capacity", json!(128)),
        ("server.validate_bind", "max_body_bytes", json!(1_048_576)),
        ("events.inbox", "unread_only", json!(true)),
        ("document_index.compare", "limit_each", json!(1)),
        ("events.poll", "wait_ms", json!(0)),
        ("context.create", "blackboard_only", json!(false)),
        ("sandbox.process.options", "default_timeout", json!(30)),
        (
            "mcp.client.catalog_continue",
            "max_catalog_pages",
            json!(64),
        ),
        ("model.decide", "retry_backoff_base", json!(1)),
        ("model.decide", "retry_backoff_max", json!(60)),
        ("model.decide", "connect_timeout", json!(30)),
        ("context.search_formatted", "max_matches", json!(20)),
        ("context.offload_output", "preview_chars", json!(500)),
        ("context.offload_output", "max_bytes", json!(10240)),
        ("context.read_formatted", "start_line", json!(1)),
        ("server.notify_webhook", "port", json!(8000)),
        ("runner.registers.finish", "publish", json!(false)),
        ("agent.run", "max_skill_prompt_items", json!(40)),
        (
            "data.blob.create",
            "cache_capacity_bytes",
            json!(67_108_864),
        ),
        ("eval.run.prepare", "concurrency", json!(4)),
        ("server.validate_bind", "keepalive_seconds", json!(15)),
        (
            "mcp.server.serve_stdio",
            "max_line_bytes",
            json!(16_777_216),
        ),
    ] {
        assert_eq!(
            declared_default(operation, member),
            Some(default),
            "{operation}.{member}"
        );
    }
    // Absent behaves as the default: five results for top_k, the same as sending 5.
    let index = data("bm25.create", json!({}));
    for text in [
        "alpha one",
        "alpha two",
        "alpha three",
        "alpha four",
        "alpha five",
        "alpha six",
        "alpha seven",
    ] {
        data("bm25.add", json!({"handle": index["handle"], "text": text}));
    }
    let absent = data(
        "bm25.search",
        json!({"handle": index["handle"], "query": "alpha"}),
    );
    let explicit = data(
        "bm25.search",
        json!({"handle": index["handle"], "query": "alpha", "top_k": 5}),
    );
    assert_eq!(absent, explicit);
    assert_eq!(absent["results"].as_array().unwrap().len(), 5);
}

#[test]
fn source_data_is_resolved_in_rust_when_given_unless_said_otherwise() {
    let config = |request: Value| {
        ish_engine::config::RunnerConfig::from_json(&request.to_string())
            .resolve_source_data_in_rust
    };
    // Absent: resolved when source data is given, and the schema declares no default for it.
    assert!(config(json!({"initial_source_data": {"k": "v"}})));
    assert!(config(json!({"inherited_source_data": {"k": "v"}})));
    assert!(!config(json!({})));
    assert!(!config(
        json!({"initial_source_data": {"k": "v"}, "resolve_source_data_in_rust": false})
    ));
    assert_eq!(
        declared_default("agent.run", "resolve_source_data_in_rust"),
        None
    );
}

#[test]
fn every_declared_default_fits_its_own_member_schema() {
    let catalog: Value =
        serde_json::from_str(include_str!("../../schemas/operation-schemas.json")).unwrap();
    let mut checked = 0;
    fn walk(operation: &str, schema: &Value, checked: &mut usize) {
        match schema {
            Value::Object(map) => {
                for (name, property) in map
                    .get("properties")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                {
                    if let Some(default) = property.get("default") {
                        let types: Vec<&str> = match property.get("type") {
                            Some(Value::String(kind)) => vec![kind.as_str()],
                            Some(Value::Array(kinds)) => {
                                kinds.iter().filter_map(Value::as_str).collect()
                            }
                            _ => vec![],
                        };
                        let fits = types.is_empty()
                            || types.iter().any(|kind| match *kind {
                                "boolean" => default.is_boolean(),
                                "integer" => default.is_i64() || default.is_u64(),
                                "number" => default.is_number(),
                                "string" => default.is_string(),
                                "array" => default.is_array(),
                                "object" => default.is_object(),
                                "null" => default.is_null(),
                                _ => true,
                            });
                        assert!(
                            fits,
                            "{operation}.{name}: default {default} does not fit {types:?}"
                        );
                        if let (Some(minimum), Some(value)) = (
                            property.get("minimum").and_then(Value::as_f64),
                            default.as_f64(),
                        ) {
                            assert!(
                                value >= minimum,
                                "{operation}.{name}: default {default} is below its minimum"
                            );
                        }
                        *checked += 1;
                    }
                }
                map.values()
                    .for_each(|value| walk(operation, value, checked));
            }
            Value::Array(items) => items
                .iter()
                .for_each(|value| walk(operation, value, checked)),
            _ => {}
        }
    }
    for (operation, entry) in catalog["operations"].as_object().unwrap() {
        walk(operation, &entry["request_schema"], &mut checked);
    }
    assert!(checked > 150, "only {checked} defaults found");
}

#[test]
fn absent_members_behave_as_their_declared_defaults() {
    // events.inbox: unread_only defaults to true, so a read message is not listed again.
    let bus = data("events.create", json!({}));
    data(
        "events.publish",
        json!({"handle": bus["handle"], "topic": "inbox.me", "payload": {"n": 1}}),
    );
    let listed = |extra: Value| {
        let mut request = json!({"handle": bus["handle"], "agent": "me"});
        for (member, value) in extra.as_object().unwrap() {
            request[member] = value.clone();
        }
        data("events.inbox", request)["events"]
            .as_array()
            .map(Vec::len)
    };
    assert_eq!(
        listed(json!({})),
        Some(1),
        "the message is not there to read"
    );
    assert_eq!(
        listed(json!({})),
        Some(0),
        "a read message was listed again"
    );
    assert_eq!(listed(json!({"unread_only": false})), Some(1));
    // events.poll: wait_ms 0 returns at once.
    let subscribed = data(
        "events.subscribe",
        json!({"handle": bus["handle"], "pattern": "none.*"}),
    );
    let started = std::time::Instant::now();
    data(
        "events.poll",
        json!({"subscription": subscribed["subscription"]}),
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn model_config_echoes_only_what_was_given_so_its_members_declare_no_default() {
    let config = |extra: Value| {
        let mut request = json!({"model": "gpt-4.1", "provider": "openai_responses"});
        request
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        data("model.config", request)["config"].clone()
    };
    // store absent is not store false: the config answers `store` only when it was given.
    assert!(config(json!({})).get("store").is_none());
    assert_eq!(config(json!({"store": false}))["store"], false);
    for member in [
        "store",
        "anthropic_prompt_caching",
        "retry_attempts",
        "retry_backoff_base",
        "retry_backoff_max",
        "connect_timeout",
    ] {
        assert_eq!(declared_default("model.config", member), None, "{member}");
    }
}

#[test]
fn every_copy_of_a_shared_definition_is_identical() {
    let catalog: Value =
        serde_json::from_str(include_str!("../../schemas/operation-schemas.json")).unwrap();
    let mut seen: std::collections::HashMap<String, (String, Value)> =
        std::collections::HashMap::new();
    for (operation, entry) in catalog["operations"].as_object().unwrap() {
        for side in ["request_schema", "response_schema"] {
            for (name, definition) in entry[side]["$defs"].as_object().into_iter().flatten() {
                match seen.get(name) {
                    Some((first, expected)) => assert_eq!(
                        definition, expected,
                        "$defs {name} in {operation} {side} differs from the copy in {first}"
                    ),
                    None => {
                        seen.insert(
                            name.clone(),
                            (format!("{operation} {side}"), definition.clone()),
                        );
                    }
                }
            }
        }
    }
    assert!(seen.contains_key("ModelConfig"));
}

#[test]
fn the_http_server_options_declare_the_defaults_server_validate_bind_does() {
    let host: Value =
        serde_json::from_str(include_str!("../../schemas/host-callbacks.json")).unwrap();
    let options = &host["entry_points"]["ish_ffi_http_server_open"]["request_schema"]["$defs"]
        ["http_server_options"]["properties"];
    for member in ["keepalive_seconds", "max_body_bytes"] {
        assert_eq!(
            options[member].get("default"),
            declared_default("server.validate_bind", member).as_ref(),
            "{member}"
        );
    }
}

#[test]
fn an_absent_has_handler_is_not_false() {
    let log = data("a2a.create", json!({}));
    // false is the host saying it has no handler: refused. Absent says nothing: accepted.
    let refused = call(
        "a2a.endpoint.register",
        json!({"handle": log["handle"], "name": "w", "has_handler": false}),
    );
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    assert_eq!(
        data(
            "a2a.endpoint.register",
            json!({"handle": log["handle"], "name": "w"})
        )["registered"],
        true
    );
    assert_eq!(
        declared_default("a2a.endpoint.register", "has_handler"),
        None
    );
}

#[test]
fn an_explicit_empty_default_scope_is_not_absent() {
    let named = |args: Value| data("memory.create", args)["default_scope"].clone();
    assert_eq!(named(json!({})), "agent");
    assert_eq!(named(json!({"default_scope": ""})), "");
    assert_eq!(
        declared_default("memory.create", "default_scope"),
        Some(json!("agent"))
    );
}

/// A server that answers every request with a small 200 and then stops accepting.
fn one_answer_server() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(16) {
            let Ok(mut stream) = stream else { break };
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let body = "{}";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{address}")
}

/// An operation that blocks the calling thread must not start a runtime of its own: called from inside a running
/// runtime (the Rust SDK under `#[tokio::main]`) that panics. Each of these runs from inside both runtime flavours.
#[test]
fn blocking_operations_work_from_inside_a_running_runtime() {
    let base = one_answer_server();
    let calls = |base: &str| -> Vec<(&'static str, Value)> {
        vec![
            (
                "model.decide",
                json!({
                    "model": "m", "provider": "openai", "base_url": base, "api_key": "k",
                    "text": "hi", "retry_attempts": 1,
                    "questions": [{"type": "predicate", "name": "q", "instructions": "yes?"}],
                }),
            ),
            (
                "web.fetch_page",
                json!({"url": format!("{base}/page"), "allow_private_hosts": true}),
            ),
            ("remote_agent.run", json!({"url": base, "prompt": "hi"})),
            (
                "model.generate",
                json!({
                    "model": "m", "provider": "openai", "base_url": base, "api_key": "k",
                    "prompt": "hi", "timeout": 5,
                }),
            ),
        ]
    };
    let dir = tempfile::tempdir().unwrap();
    let sandbox = data("sandbox.create", json!({"root_dir": dir.path()}));
    let sandbox = sandbox["handle"].as_str().unwrap().to_string();
    for multi in [false, true] {
        let mut builder = if multi {
            tokio::runtime::Builder::new_multi_thread()
        } else {
            tokio::runtime::Builder::new_current_thread()
        };
        let runtime = builder.enable_all().build().unwrap();
        runtime.block_on(async {
            let mut all = calls(&base);
            all.push((
                "sandbox.execute",
                json!({"handle": sandbox, "command": "echo hi", "kernel_isolation": false}),
            ));
            for (op, args) in all {
                let out = call(op, args);
                let text = out.to_string();
                assert!(
                    !text.contains("runtime") && !text.contains("panicked"),
                    "{op} (multi_thread {multi}) failed inside a runtime: {text}"
                );
            }
        });
    }
}

#[test]
fn extra_members_reach_the_operation_beside_the_known_ones() {
    let created = data("plan.create", json!({}));
    let handle = created["handle"].as_str().unwrap();
    let update = |extra: Value| {
        let step = json!({"id": "s1", "title": "t", "extra": extra});
        call("plan.update", json!({"handle": handle, "steps": [step]}))
    };
    // `extra` keys are merged by Rust: an operation sees them as ordinary members.
    let refused = update(json!({"title": "again"}));
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    assert!(
        refused["error"].as_str().unwrap().contains("'title'"),
        "{refused}"
    );
    let accepted = update(json!({"vendor": true}));
    assert_eq!(accepted["ok"], true, "{accepted}");
}

#[test]
fn host_value_require_matches_has_no_default_and_the_host_rules_need_it() {
    let catalog: Value =
        serde_json::from_str(include_str!("../../schemas/operation-schemas.json")).unwrap();
    let matches =
        &catalog["operations"]["host.value.require"]["request_schema"]["properties"]["matches"];
    assert!(matches.get("default").is_none(), "{matches}");
    for rule in [
        "sandbox_or_path",
        "subagent",
        "runner_primitive",
        "runner_persistence",
        "object_table",
        "blob_table",
    ] {
        let absent = call(
            "host.value.require",
            json!({"rule": rule, "kind": "object", "name": "x"}),
        );
        assert_eq!(absent["code"], "invalid_argument", "{rule}: {absent}");
        assert!(
            absent["error"]
                .as_str()
                .unwrap()
                .contains("boolean matches"),
            "{rule}: {absent}"
        );
        let given = call(
            "host.value.require",
            json!({"rule": rule, "kind": "object", "name": "x", "matches": true}),
        );
        assert_eq!(given["ok"], true, "{rule}: {given}");
    }
    // The other rules do not need it.
    let present = call(
        "host.value.require",
        json!({"rule": "present", "kind": "object", "name": "x"}),
    );
    assert_eq!(present["ok"], true, "{present}");
}

/// The members a host reads back from a creator (`Sandbox.root_dir`, `AgentsMd.path`, `Scratchpad.node_id`, the OTel exporter's settings)
/// are Rust's answer: the creator's response holds the EFFECTIVE value of every member the request carried (canonical, resolved or
/// lower-cased as Rust decides), so a host reads that answer and keeps no precedence rule of its own between what it sent and what
/// Rust resolved.
#[test]
fn a_creator_answers_the_effective_value_of_every_member_the_request_carried() {
    let dir = tempfile::tempdir().unwrap();
    // The normal form of the path a user reads back: on Windows `std::fs::canonicalize` is verbatim (`\\?\C:\...`), Rust's answer is not.
    let canonical = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let sandbox = data("sandbox.create", json!({"root_dir": dir.path()}));
    assert_eq!(sandbox["root_dir"], json!(canonical.to_string_lossy()));
    assert!(
        !canonical.to_string_lossy().starts_with(r"\\?\"),
        "{canonical:?}"
    );
    let unset = data("sandbox.create", json!({}));
    assert!(
        unset["root_dir"]
            .as_str()
            .is_some_and(|root| !root.is_empty()),
        "{unset}"
    );

    let path = dir.path().join("AGENTS.md");
    let agents = data("agents_md.create", json!({"path": path}));
    assert!(
        agents["path"]
            .as_str()
            .is_some_and(|resolved| resolved.ends_with("AGENTS.md")),
        "{agents}"
    );

    assert_eq!(
        data("scratchpad.create", json!({"node_id": "n1"}))["node_id"],
        "n1"
    );
    assert_eq!(data("scratchpad.create", json!({}))["node_id"], "default");

    let exporter = data(
        "otel.exporter.create",
        json!({"endpoint": "http://localhost:4318", "service_name": "svc", "trace_export_data": "FULL",
               "export_to_memory": true, "disabled": true, "preset": "generic"}),
    );
    assert_eq!(exporter["service_name"], "svc");
    assert_eq!(
        exporter["trace_export_data"], "full",
        "Rust lower-cases the mode and answers the lower-cased one"
    );
    assert_eq!(exporter["export_to_memory"], true);
    assert_eq!(exporter["disabled"], true);
    assert_eq!(exporter["preset"], "generic");
    assert!(
        exporter["endpoint"]
            .as_str()
            .is_some_and(|endpoint| endpoint.contains("localhost:4318")),
        "{exporter}"
    );
    let defaults = data("otel.exporter.create", json!({}));
    assert_eq!(defaults["service_name"], "ish-agent");
    assert_eq!(defaults["trace_export_data"], "digest");
}

/// A misspelled choice is refused with the accepted names; it never becomes the default.
#[test]
fn a_misspelled_choice_is_refused_with_the_accepted_names() {
    let mailbox = data("events.mailbox.create", json!({}))["handle"].clone();
    let store = data("persistence.create", json!({}))["handle"].clone();
    let cases = [
        (
            "events.mailbox.create",
            json!({"overflow_policy": "drop-newest"}),
            "drop_newest",
        ),
        (
            "events.mailbox.create",
            json!({"overflow_policy": 1}),
            "drop_newest",
        ),
        (
            "events.mailbox.send",
            json!({"handle": mailbox, "topic": "t", "payload": 1, "message_class": "durable"}),
            "durable_mailbox_messages",
        ),
        (
            "events.mailbox.telemetry_tags",
            json!({"message_class": "durable", "status": "success"}),
            "durable_mailbox_messages",
        ),
        ("events.create", json!({"grammar": "mqqt"}), "mqtt"),
        (
            "persistence.intent.update",
            json!({"handle": store, "intent_id": "i", "status": "complete"}),
            "completed",
        ),
        (
            "otel.resolve_exporter",
            json!({"preset": "langfuze"}),
            "langfuse",
        ),
        (
            "otel.exporter.create",
            json!({"preset": "langfuze"}),
            "langfuse",
        ),
        (
            "otel.exporter.create",
            json!({"trace_export_data": "off"}),
            "none",
        ),
        (
            "otel.project",
            json!({"value": "v", "mode": "redact"}),
            "none",
        ),
        (
            "permissions.create",
            json!({"default_mode": "denied"}),
            "deny",
        ),
        (
            "permissions.create",
            json!({"rules": [{"paths": ["!secret/**"], "mode": "denny"}]}),
            "deny",
        ),
        (
            "data_policy.create",
            json!({"default_mode": "denied"}),
            "deny",
        ),
        (
            "data_policy.create",
            json!({"rules": [{"agent_pattern": "*", "source_tool_pattern": "*", "mode": "denny"}]}),
            "deny",
        ),
        (
            "crypto.sha256",
            json!({"data": "YWJj", "forced_backend": "scalar"}),
            "software-scalar",
        ),
        (
            "mcp.server.complete_result",
            json!({"id": 1, "result": {}, "kind": "resourse"}),
            "resource",
        ),
    ];
    for (op, args, accepted) in cases {
        let answer: Value =
            serde_json::from_str(&super::ish_invoke_json(op, &args.to_string())).unwrap();
        assert_eq!(answer["ok"], false, "{op} {args}: {answer}");
        assert_eq!(answer["code"], "invalid_argument", "{op}: {answer}");
        let message = answer["error"].as_str().unwrap();
        assert!(message.contains(accepted), "{op}: {message}");
    }
}

/// The digest that answers for a value that is not hex has 64 characters.
#[test]
fn otel_hex_refuses_a_length_over_64() {
    let whole = data("otel.hex", json!({"value": "tr_x", "length": 64}));
    assert_eq!(whole["hex"].as_str().unwrap().len(), 64, "{whole}");
    for value in ["tr_x".to_string(), "a".repeat(80)] {
        let refused = call("otel.hex", json!({"value": value, "length": 65}));
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        let message = refused["error"].as_str().unwrap_or_default();
        assert!(message.contains("at most 64"), "{refused}");
    }
}

/// A registry handle id carries a whole random UUID (128 bits), so a new handle never takes the id
/// of a live one and a late close of an old id cannot reach a new object.
#[test]
fn registry_handle_ids_carry_a_whole_uuid() {
    for (op, prefix) in [("context.create", "context_"), ("plan.create", "plan_")] {
        let handle = data(op, json!({}))["handle"].as_str().unwrap().to_owned();
        let random = handle.strip_prefix(prefix).expect(&handle);
        assert_eq!(random.len(), 32, "{handle}");
        assert!(random.bytes().all(|b| b.is_ascii_hexdigit()), "{handle}");
        data("handle.close", json!({"handle": handle}));
    }
}

/// `ish-server` refuses a `/api/decide` member by the list in ish-models: it is the operation's own.
#[test]
fn the_decide_members_of_the_model_layer_are_the_operations() {
    let catalog: Value =
        serde_json::from_str(include_str!("../../schemas/operation-schemas.json")).unwrap();
    let mut declared: Vec<&str> = catalog["operations"]["model.decide"]["request_schema"]
        ["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut listed = ish_models::MODEL_DECIDE_MEMBERS.to_vec();
    declared.sort_unstable();
    listed.sort_unstable();
    assert_eq!(listed, declared);
}

/// A request a host sends, checked against the operation's declared members as the C ABI checks it.
fn from_host(op: &str, args: Value) -> Value {
    let out: Value =
        serde_json::from_str(&super::ish_invoke_json_from_host(op, &args.to_string())).unwrap();
    assert_eq!(out["ok"], true, "{op}: {out}");
    out["data"].clone()
}

#[test]
fn a_host_keeps_an_opaque_path_of_the_engines_unmask() {
    let policy = from_host("data_policy.create", json!({"mask_secrets": true}));
    let masker = from_host("security.masker.create", json!({}));
    let value = json!({"token": "[SECRET:forged]", "note": "plain"});
    let unmasked = from_host(
        "data_policy.engine.unmask",
        json!({"handle": policy["handle"], "masker_handle": masker["handle"], "value": value,
               "fail_closed": true, "opaque_paths": [["token"]]}),
    );
    assert_eq!(unmasked["value"], value);
    data("handle.close", json!({"handle": policy["handle"]}));
    data("handle.close", json!({"handle": masker["handle"]}));
}

#[test]
fn a_host_passes_the_answer_of_a_wrong_method_on_to_the_response_plan() {
    let mut route = from_host(
        "server.route",
        json!({"method": "PUT", "target": "/stream"}),
    );
    assert_eq!(route["action"], "method_not_allowed", "{route}");
    // the whole answer, with the outcome its action names
    route["outcome"] = route["action"].clone();
    let plan = from_host("server.response_plan", route);
    assert_eq!(plan["status"], 405, "{plan}");
    assert_eq!(plan["allow"], "GET, POST", "{plan}");
}
