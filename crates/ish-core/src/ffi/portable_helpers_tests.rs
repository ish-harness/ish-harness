use super::ish_invoke_json;
use serde_json::{json, Value};

fn call(op: &str, args: Value) -> Result<Value, String> {
    let response: Value = serde_json::from_str(&ish_invoke_json(op, &args.to_string())).unwrap();
    if response["ok"] == json!(true) {
        Ok(response["data"].clone())
    } else {
        Err(response["error"].as_str().unwrap_or("").to_string())
    }
}

fn handle_of(op: &str, args: Value) -> String {
    call(op, args).unwrap()["handle"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn validators_accept_good_input_and_reject_bad_input() {
    let defaults = call("agent.options.validate", json!({"options": {}})).unwrap();
    assert_eq!(defaults["valid"], true);
    assert_eq!(defaults["name"], "agent");
    assert_eq!(defaults["max_depth"], 3);
    let named = call(
        "agent.options.validate",
        json!({"options": {"name": "planner", "max_depth": 5}}),
    )
    .unwrap();
    assert_eq!(
        (named["name"].as_str(), named["max_depth"].as_i64()),
        (Some("planner"), Some(5))
    );
    let warned = call(
        "agent.options.validate",
        json!({"options": {"on_budget_exceeded": "explode"}}),
    )
    .unwrap();
    assert_eq!(warned["valid"], true);
    assert_eq!(warned["warnings"].as_array().unwrap().len(), 1);
    assert!(call(
        "agent.options.validate",
        json!({"options": {"context_window_tokens": 0}})
    )
    .is_err());
    assert!(call("agent.options.validate", json!({})).is_err());
    assert!(call("tool.names.validate", json!({"names": ["a", "b"]})).is_ok());
    assert!(call("tool.names.validate", json!({"names": ["a", "a"]})).is_err());
    assert!(call(
        "tool.names.validate",
        json!({"tools": [{"name": "a", "read_only": "yes"}]})
    )
    .is_err());
    let meta = call(
        "tool.execution_metadata.normalize",
        json!({"descriptor": {"name": "t", "read_only": true}}),
    )
    .unwrap();
    assert_eq!(meta["read_only"], true);
    assert!(call(
        "approval.actions.validate",
        json!({"approved_actions": [{"name": "t", "arguments": {}}]})
    )
    .is_ok());
    assert!(call(
        "approval.actions.validate",
        json!({"approved_actions": [1]})
    )
    .is_err());
    let index = call(
        "approval.actions.index",
        json!({
            "tool_name": "t", "arguments": {"x": 1},
            "approved_actions": [{"name": "t", "arguments": {"x": 2}}, {"name": "t", "arguments": {"x": 1}}]
        }),
    )
    .unwrap();
    assert_eq!(index["index"], 1);
    let missing = call(
        "approval.actions.index",
        json!({"tool_name": "u", "arguments": {}, "approved_actions": []}),
    )
    .unwrap();
    assert!(missing["index"].is_null());
    assert!(call(
        "runner.checkpoint.validate_controls",
        json!({"resume_checkpoint": true})
    )
    .is_err());
    assert!(call(
        "runner.checkpoint.validate_controls",
        json!({"checkpoint_run_id": "run_1"})
    )
    .is_ok());
    assert_eq!(
        call(
            "runner.options.validate",
            json!({"worker_id": 3, "timeout_seconds": 1.5})
        )
        .unwrap()["worker_id"],
        3
    );
    assert!(call("runner.options.validate", json!({"timeout_seconds": 0})).is_err());
    assert!(call("runner.options.validate", json!({"timeout_seconds": true})).is_err());
}

#[test]
fn pure_helpers_match_the_functions_they_wrap() {
    let a = call(
        "runner.checkpoint.fingerprint",
        json!({"model_config": {"model": "m", "api_key": "k1"}}),
    )
    .unwrap();
    let b = call(
        "runner.checkpoint.fingerprint",
        json!({"model_config": {"model": "m", "api_key": "k2"}}),
    )
    .unwrap();
    assert_eq!(a, b, "secret fields do not change checkpoint identity");
    assert!(call(
        "runner.checkpoint.fingerprint",
        json!({"execution_fingerprint": " "})
    )
    .is_err());
    let messages = call(
        "runner.transcript.new_run_messages",
        json!({
            "history": [{"role": "system", "content": [{"type": "text", "text": "s"}]},
                        {"role": "user", "content": [{"type": "text", "text": "hi"}]}],
            "previous_history": [], "user_prompt": "hi"
        }),
    )
    .unwrap();
    assert!(messages["messages"].is_array());
    assert!(call(
        "runner.transcript.after_persisted_prefix",
        json!({"history": [], "user_prompt": "hi"})
    )
    .is_ok());
    assert_eq!(
        call(
            "model.provider.resolve",
            json!({"model": "claude-3-5-sonnet-latest"})
        )
        .unwrap()["provider"],
        "anthropic"
    );
    assert!(call(
        "model.provider.resolve",
        json!({"model": "m", "provider": "nope"})
    )
    .is_err());
    let schema = json!({"type": "object", "title": "T", "properties": {"a": {"type": "string"}}});
    let minified = call("schema.minify", json!({"schema": schema})).unwrap();
    assert!(minified["schema"].is_object());
    let extracted = call(
        "output.extract_structured_json",
        json!({"content": "x ```json\n{\"a\":1}\n``` y"}),
    )
    .unwrap();
    assert_eq!(extracted["value"], json!({"a": 1}));
    let tp = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let parsed = call(
        "trace.context.parse_headers",
        json!({"headers": {"traceparent": tp}}),
    )
    .unwrap();
    assert_eq!(parsed["trace_id"], "0af7651916cd43dd8448eb211c80319c");
    assert!(call(
        "trace.context.parse_headers",
        json!({"headers": {"traceparent": tp, "x": 1}})
    )
    .is_err());
    assert_eq!(
        call("stream.demand.validate", json!({"demand": 3})).unwrap()["demand"],
        3
    );
    for demand in [json!(0), json!(-1), json!("2")] {
        let error = call("stream.demand.validate", json!({"demand": demand})).unwrap_err();
        assert!(error.contains("request must be positive"), "{error}");
    }
    let key = call(
        "workflow.step_cache_key",
        json!({"name": "n", "step_key": "k", "input": {"a": 1}}),
    )
    .unwrap();
    assert!(key["key"].as_str().is_some_and(|key| !key.is_empty()));
    assert_eq!(
        call(
            "workflow.step_input_matches",
            json!({"stored": {"a": 1, "b": 2}, "current": {"b": 2, "a": 1}})
        )
        .unwrap()["matches"],
        true
    );
    assert_eq!(
        call(
            "otel.hex",
            json!({"value": "tr_0af7651916cd43dd8448eb211c80319c", "length": 32})
        )
        .unwrap()["hex"],
        "0af7651916cd43dd8448eb211c80319c"
    );
    assert_eq!(
        call("sqlite.path_is_memory", json!({})).unwrap()["memory"],
        true
    );
    assert_eq!(
        call("sqlite.path_is_memory", json!({"path": "/tmp/x.db"})).unwrap()["memory"],
        false
    );
}

#[test]
fn guardrail_check_all_reports_the_first_violation_in_order() {
    let first = handle_of("guardrail.create", json!({"blocked_keywords": ["abc"]}));
    let second = handle_of("guardrail.create", json!({"blocked_keywords": ["def"]}));
    let found = call(
        "guardrail.check_all",
        json!({"handles": [first, second], "command": "abcdef"}),
    )
    .unwrap();
    assert_eq!(found["violation"]["stage"], "tool_input");
    let violation = found["violation"].to_string();
    assert!(violation.contains("'abc'"), "{violation}");
    assert!(!violation.contains("'def'"), "{violation}");
    let clean = call(
        "guardrail.check_all",
        json!({"handles": [], "stage": "tool_output", "command": "x"}),
    )
    .unwrap();
    assert!(clean["violation"].is_null());
    assert!(call(
        "guardrail.check_all",
        json!({"handles": [], "stage": "other", "command": "x"})
    )
    .is_err());
}

#[test]
fn handle_accessors_report_state() {
    let limits = call("a2a.limits", json!({})).unwrap();
    assert_eq!(limits["default_capacity"], 4096);
    let log = handle_of("a2a.create", json!({"max_messages": 7, "max_bytes": 1000}));
    let stats = call("a2a.stats", json!({"handle": log})).unwrap();
    assert_eq!(
        (
            stats["max_messages"].as_u64(),
            stats["max_bytes"].as_u64(),
            stats["retained_bytes"].as_u64()
        ),
        (Some(7), Some(1000), Some(0))
    );

    let blob_dir = tempfile::tempdir().unwrap();
    let blobs = handle_of("data.blob.create", json!({"directory": blob_dir.path()}));
    assert_eq!(
        call("data.blob.len", json!({"handle": blobs})).unwrap(),
        json!({"len": 0})
    );
    assert!(call("data.blob.clear_cache", json!({"handle": blobs})).is_ok());
    let stored = call(
        "data.blob.store",
        json!({"handle": blobs, "text": "kept on disk"}),
    )
    .unwrap();
    assert!(stored["reference"].is_string());
    let files = || {
        std::fs::read_dir(blob_dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_file())
            .count()
    };
    assert!(files() > 0, "the stored blob is a file on disk");
    assert!(call("data.blob.clear", json!({"handle": blobs})).is_ok());
    assert_eq!(files(), 0, "clear deletes the files, not only the index");
    assert_eq!(
        call("data.blob.len", json!({"handle": blobs})).unwrap()["len"],
        0
    );
    assert!(call("data.blob.len", json!({"handle": "missing"})).is_err());

    let created = call("persistence.create", json!({"mode": "memory"})).unwrap();
    assert_eq!(created["wal_mode"], "memory");
    assert!(created["db_path"].is_null());
    let wal = created["handle"].as_str().unwrap().to_string();
    assert_eq!(
        call("persistence.info", json!({"handle": wal})).unwrap()["wal_mode"],
        "memory"
    );
    assert!(call(
        "persistence.step.result",
        json!({"handle": wal, "workflow_id": "w", "step_name": "s"})
    )
    .unwrap()["step"]
        .is_null());
    assert_eq!(
        call("persistence.span.list_all", json!({"handle": wal})).unwrap()["traces"],
        json!([])
    );
    assert!(
        call("persistence.latency_samples", json!({"handle": wal})).unwrap()["samples"].is_array()
    );

    let dir = std::env::temp_dir();
    let sandbox = call("sandbox.create", json!({"root_dir": dir.to_str().unwrap()})).unwrap();
    assert!(sandbox["root_dir"]
        .as_str()
        .is_some_and(|root| !root.is_empty()));
    let resolved = call(
        "sandbox.resolve",
        json!({"handle": sandbox["handle"], "path": "a.txt"}),
    )
    .unwrap();
    assert!(resolved["path"].as_str().unwrap().ends_with("a.txt"));
    assert!(call(
        "sandbox.resolve",
        json!({"handle": sandbox["handle"], "path": "../../escape"})
    )
    .is_err());
}

#[test]
fn create_operations_echo_the_values_the_native_bindings_exposed() {
    let mailbox = call(
        "events.mailbox.create",
        json!({"max_tenant_backlog_bytes": 99}),
    )
    .unwrap();
    assert_eq!(mailbox["quota"]["max_tenant_backlog_bytes"], 99);
    assert!(mailbox["quota"]["max_queue_messages"].as_u64().unwrap() > 0);
    assert_eq!(
        call("memory.create", json!({"default_scope": "team"})).unwrap()["default_scope"],
        "team"
    );
    assert_eq!(
        call("memory.create", json!({})).unwrap()["default_scope"],
        "agent"
    );
    let agents = call(
        "agents_md.create",
        json!({"path": "/tmp/ish-agents-md-probe"}),
    )
    .unwrap();
    assert!(agents["path"]
        .as_str()
        .unwrap()
        .contains("ish-agents-md-probe"));
    let pad = handle_of("scratchpad.create", json!({}));
    let entries = |ts: f64| json!({"k": {"value": 1, "timestamp": ts, "node_id": "n"}});
    let first = call(
        "scratchpad.merge",
        json!({"handle": pad, "entries": entries(2.0), "node_id": "n"}),
    )
    .unwrap();
    assert_eq!(first["applied"]["k"], true);
    let stale = call(
        "scratchpad.merge",
        json!({"handle": pad, "entries": entries(1.0), "node_id": "n"}),
    )
    .unwrap();
    assert_eq!(stale["applied"]["k"], false);
}

#[test]
fn sha256_accepts_raw_bytes_and_a_forced_backend() {
    let plain = call("crypto.sha256", json!({"text": "abc"})).unwrap();
    let forced = call(
        "crypto.sha256",
        json!({"data": "YWJj", "forced_backend": "software-scalar"}),
    )
    .unwrap();
    assert_eq!(plain["sha256"], forced["sha256"]);
    assert_eq!(forced["backend"], "software-scalar");
    assert_eq!(forced["payload_bytes"], 3);
    assert_eq!(forced["hash_algorithm"], "SHA-256");
    let info = call("crypto.info", json!({"payload_bytes": 42})).unwrap();
    assert_eq!(info["hash_algorithm"], "SHA-256");
    assert_eq!(info["payload_bytes"], 42);
    assert_eq!(call("crypto.info", json!({})).unwrap()["payload_bytes"], 0);
    assert!(plain.get("backend").is_none());
    assert!(call("crypto.sha256", json!({"data": "***"})).is_err());
}

#[test]
fn operation_tool_request_and_result_follow_the_shared_operation_tool() {
    let tool = json!({
        "name": "read",
        "operation": "sandbox.read_file",
        "parameters": {"type": "object", "properties": {"path": {"type": "string"}, "offset": {"type": "integer"}}},
        "base_payload": {"handle": "sbx_1", "path": "fixed"},
        "result_text_field": "output"
    });
    let request = call(
        "tool.operation.request",
        json!({"tool": tool, "arguments": {"path": "model", "offset": 2}}),
    )
    .unwrap();
    assert_eq!(request["operation"], "sandbox.read_file");
    // The descriptor's base payload wins over model-generated arguments.
    assert_eq!(
        request["payload"],
        json!({"handle": "sbx_1", "path": "fixed", "offset": 2})
    );
    // The three forms a descriptor declares its parameters in are the same tool: an undeclared
    // argument is refused in each.
    for declared in [
        json!({"parameters": "path: string, offset: integer?"}),
        json!({"schema": {"type": "object", "properties": {"path": {"type": "string"}, "offset": {"type": "integer"}}}}),
        json!({"parameters": {"type": "object", "properties": {"path": {"type": "string"}, "offset": {"type": "integer"}}}}),
    ] {
        let mut tool = json!({"name": "read", "operation": "sandbox.read_file", "base_payload": {"handle": "sbx_1"}});
        tool.as_object_mut()
            .unwrap()
            .extend(declared.as_object().unwrap().clone());
        let plan = |arguments: Value| {
            call(
                "tool.operation.request",
                json!({"tool": tool, "arguments": arguments}),
            )
        };
        assert_eq!(
            plan(json!({"path": "a", "offset": 2})).unwrap()["payload"],
            json!({"handle": "sbx_1", "path": "a", "offset": 2}),
            "{declared}"
        );
        let error = plan(json!({"path": "a", "handle": "sbx_2"})).unwrap_err();
        assert!(
            error.contains("unknown parameter 'handle'"),
            "{declared}: {error}"
        );
        let refused: Value = serde_json::from_str(&ish_invoke_json(
            "tool.operation.request",
            &json!({"tool": tool, "arguments": {"handle": "sbx_2"}}).to_string(),
        ))
        .unwrap();
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
    }
    // Arguments that are not an object are refused: no operation runs without them. No value and
    // the empty text are no arguments.
    let refused: Value = serde_json::from_str(&ish_invoke_json(
        "tool.operation.request",
        &json!({"tool": tool, "arguments": [1, 2]}).to_string(),
    ))
    .unwrap();
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    for arguments in [Value::Null, json!("")] {
        let request = call(
            "tool.operation.request",
            json!({"tool": tool, "arguments": arguments}),
        )
        .unwrap();
        assert_eq!(
            request["payload"],
            json!({"handle": "sbx_1", "path": "fixed"})
        );
    }
    assert_eq!(
        call(
            "tool.operation.request",
            json!({"tool": {"name": "loop", "operation": "agent.run"}, "arguments": {}}),
        )
        .unwrap_err(),
        "agent.run cannot recursively invoke itself as a tool"
    );
    assert_eq!(
        call("tool.operation.request", json!({"tool": {"name": "x"}})).unwrap_err(),
        "Rust operation tool 'x' requires an operation"
    );
    let text = call(
        "tool.operation.result",
        json!({"tool": tool, "data": {"output": "hello", "bytes": 5}}),
    )
    .unwrap();
    assert_eq!(text["text"], "hello");
    assert_eq!(
        call(
            "tool.operation.result",
            json!({"tool": tool, "data": {"bytes": 5}})
        )
        .unwrap_err(),
        "Core tool operation omitted text result field 'output'"
    );
    let json_text = call(
        "tool.operation.result",
        json!({"tool": {"name": "t", "operation": "a.b"}, "data": {"ok": [1, "x"]}}),
    )
    .unwrap();
    assert_eq!(json_text["text"], Value::Null);
}

/// As a host calls: the request is read by the operation's types.
fn from_host(op: &str, args: Value) -> Result<Value, String> {
    let raw = super::ish_invoke_json_from_host(op, &args.to_string());
    let response: Value = serde_json::from_str(&raw).unwrap();
    if response["ok"] == json!(true) {
        Ok(response["data"].clone())
    } else {
        Err(response["error"].as_str().unwrap_or("").to_string())
    }
}

fn said(role: &str, text: &str) -> Value {
    json!({"role": role, "content": [{"type": "text", "text": text}]})
}

/// A call `id` with `arguments`, and its result.
fn called(id: &str, arguments: Value) -> [Value; 2] {
    [
        json!({"role": "assistant", "content": [],
               "tool_calls": [{"id": id, "name": "read", "arguments": arguments}]}),
        json!({"role": "tool", "content": [{"type": "text", "text": "read"}],
               "tool_call_id": id, "name": "read"}),
    ]
}

/// What 0.2.0 could store as the arguments of a call, and what it is read as.
fn stored_arguments() -> [(Value, Value); 2] {
    [
        (json!("[1]"), json!({})),
        (json!(r#"{"path":"a"}"#), json!({"path": "a"})),
    ]
}

#[test]
fn a_snapshot_with_text_arguments_in_its_history_is_resumed() {
    let pending = |arguments: Value| {
        json!([{"id": "p1", "name": "write", "arguments": arguments}]).to_string()
    };
    let mut history = vec![said("user", "go")];
    let mut read = history.clone();
    for (index, (stored, as_read)) in stored_arguments().into_iter().enumerate() {
        history.extend(called(&format!("c{index}"), stored));
        read.extend(called(&format!("c{index}"), as_read));
    }
    // the call the run paused at
    let [paused, _] = called("p1", json!({}));
    history.push(paused.clone());
    read.push(paused);
    let snapshot = |pending: String| {
        json!({"snapshot_id": "s1", "trace_id": "tr", "status": "pending_approval", "step_index": 1,
               "history_json": Value::Array(history.clone()).to_string(),
               "pending_actions_json": pending})
    };

    let plan = from_host(
        "agent.resume.plan",
        json!({"snapshot": snapshot(pending(json!({}))), "approved": true}),
    )
    .unwrap();
    assert_eq!(plan["history"], Value::Array(read));
    let resumed = from_host(
        "approval.resume.history",
        json!({"history": plan["history"], "actions": plan["actions"].as_array().map(|actions| {
                   let named = |action: &Value| json!({"id": action["id"], "name": action["name"]});
                   actions.iter().map(named).collect::<Vec<_>>()
               }),
               "action_results": [{"id": "p1", "content": "done"}]}),
    )
    .unwrap();
    assert_eq!(resumed["history"].as_array().unwrap().len(), 7);

    // what is still to run is never rewritten
    let refused = from_host(
        "agent.resume.plan",
        json!({"snapshot": snapshot(pending(json!(r#"{"path":"a"}"#))), "approved": true}),
    )
    .unwrap_err();
    assert!(
        refused.contains("'p1' arguments must be a JSON object"),
        "{refused}"
    );
}

#[test]
fn a_transcript_with_text_arguments_lists_only_the_new_messages() {
    for (stored, read) in stored_arguments() {
        let earlier = |arguments: Value| {
            let mut messages = vec![said("user", "earlier")];
            messages.extend(called("c0", arguments));
            messages.push(said("assistant", "before"));
            messages
        };
        for prompt in ["p", ""] {
            let mut new = vec![said("assistant", "finished")];
            if !prompt.is_empty() {
                new.insert(0, said("user", prompt));
            }
            let mut history = earlier(read.clone());
            history.extend(new.clone());
            let new = Value::Array(new);

            let after_run = from_host(
                "runner.transcript.new_run_messages",
                json!({"history": history, "previous_history": earlier(stored.clone()),
                       "user_prompt": prompt}),
            )
            .unwrap();
            assert_eq!(after_run["messages"], new, "{stored} {prompt:?}");
            let after_stored = from_host(
                "runner.transcript.after_persisted_prefix",
                json!({"history": history, "persisted_session_history": earlier(stored.clone()),
                       "caller_history": [], "user_prompt": prompt}),
            )
            .unwrap();
            assert_eq!(after_stored["messages"], new, "{stored} {prompt:?}");
        }
    }
}

#[test]
fn guardrail_create_refuses_a_blank_entry_of_a_block_list() {
    for name in ["denied_commands", "blocked_keywords"] {
        let refused = call("guardrail.create", json!({ name: ["rm", " "] })).unwrap_err();
        assert!(
            refused.contains(&format!("{name}[1] must not be empty")),
            "{refused}"
        );
    }
}
