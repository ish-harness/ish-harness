use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;

use ish_core::{barrier::ArtifactBarrierConfig, Step, StepFn, Workflow};

struct DoubleStep;

#[async_trait]
impl StepFn for DoubleStep {
    async fn execute(&self, state: serde_json::Value) -> Result<serde_json::Value, String> {
        let val = state.get("num").and_then(|v| v.as_i64()).unwrap_or(0);
        Ok(json!({"num": val * 2}))
    }
}

#[tokio::test]
async fn test_workflow_pipeline_execution() {
    let wf = Workflow::new(vec![Step::new("double", Arc::new(DoubleStep))]);

    let initial = json!({"num": 21});
    let result = wf
        .run(initial)
        .await
        .expect("Workflow execution must succeed");
    assert_eq!(result.get("num").unwrap().as_i64().unwrap(), 42);
}

#[test]
fn test_artifact_barrier_verification_and_healing() {
    let tmp = tempfile::tempdir().unwrap();
    let expected = vec![
        tmp.path().join("README.md").to_str().unwrap().to_string(),
        tmp.path().join("Cargo.toml").to_str().unwrap().to_string(),
    ];

    let barrier = ArtifactBarrierConfig::new(expected.clone(), 2);
    let missing = barrier.find_missing();
    assert_eq!(missing.len(), 2);

    let healing_prompt = ArtifactBarrierConfig::format_barrier_prompt(&missing);
    assert!(healing_prompt.contains("README.md"));
    assert!(healing_prompt.contains("Cargo.toml"));

    // Create files
    std::fs::write(tmp.path().join("README.md"), "# Title").unwrap();
    std::fs::write(tmp.path().join("Cargo.toml"), "[package]").unwrap();

    let after_create = barrier.find_missing();
    assert!(after_create.is_empty());
}

#[tokio::test]
async fn test_workflow_multi_step_pipeline() {
    struct AddFive;
    #[async_trait]
    impl StepFn for AddFive {
        async fn execute(&self, state: serde_json::Value) -> Result<serde_json::Value, String> {
            let val = state.get("num").and_then(|v| v.as_i64()).unwrap_or(0);
            Ok(json!({"num": val + 5}))
        }
    }

    let wf = Workflow::new(vec![
        Step::new("step1", Arc::new(DoubleStep)),
        Step::new("step2", Arc::new(AddFive)),
        Step::new("step3", Arc::new(DoubleStep)),
    ]);

    let res = wf.run(json!({"num": 10})).await.unwrap();
    // (10 * 2 + 5) * 2 = 50
    assert_eq!(res.get("num").unwrap().as_i64().unwrap(), 50);
}

#[tokio::test]
async fn test_workflow_error_handling() {
    struct FailStep;
    #[async_trait]
    impl StepFn for FailStep {
        async fn execute(&self, _state: serde_json::Value) -> Result<serde_json::Value, String> {
            Err("Step execution failed: divide by zero".into())
        }
    }

    let wf = Workflow::new(vec![
        Step::new("double", Arc::new(DoubleStep)),
        Step::new("fail", Arc::new(FailStep)),
    ]);

    let err = wf.run(json!({"num": 5})).await.unwrap_err();
    assert!(err.contains("divide by zero"));
}

#[test]
fn test_acp_protocol_and_eval_assertions() {
    use ish_core::protocols::{evaluate_case_assertions, AcpSessionManager};

    let acp = AcpSessionManager::new();
    let (needs_agent, init_resp, _, _) =
        acp.handle_rpc(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#);
    assert!(!needs_agent);
    assert!(init_resp.contains("ish-acp"));

    let (_, create_resp, sid_opt, _) =
        acp.handle_rpc(r#"{"jsonrpc":"2.0","id":2,"method":"session/create"}"#);
    let sid = sid_opt.unwrap();
    assert!(create_resp.contains(&sid));
    assert_eq!(acp.get_session_status(&sid).unwrap(), "ready");

    let (needs_agent, unknown_prompt, _, _) = acp.handle_rpc(
        r#"{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"sess_missing","prompt":"hello"}}"#,
    );
    assert!(
        !needs_agent,
        "unknown sessions must not reach the agent runner"
    );
    let unknown_prompt: serde_json::Value = serde_json::from_str(&unknown_prompt).unwrap();
    assert_eq!(unknown_prompt["error"]["code"], -32001);

    let (_, unknown_cancel, _, _) = acp.handle_rpc(
        r#"{"jsonrpc":"2.0","id":4,"method":"session/cancel","params":{"sessionId":"sess_missing"}}"#,
    );
    let unknown_cancel: serde_json::Value = serde_json::from_str(&unknown_cancel).unwrap();
    assert_eq!(unknown_cancel["error"]["code"], -32001);

    let cancel = format!(
        r#"{{"jsonrpc":"2.0","id":5,"method":"session/cancel","params":{{"sessionId":"{sid}"}}}}"#
    );
    let (_, cancel_resp, _, _) = acp.handle_rpc(&cancel);
    let cancel_resp: serde_json::Value = serde_json::from_str(&cancel_resp).unwrap();
    assert_eq!(cancel_resp["result"]["cancelled"], true);
    assert_eq!(acp.get_session_status(&sid).as_deref(), Some("cancelled"));

    let cancelled_prompt = format!(
        r#"{{"jsonrpc":"2.0","id":6,"method":"session/prompt","params":{{"sessionId":"{sid}","prompt":"again"}}}}"#
    );
    let (needs_agent, cancelled_prompt, _, _) = acp.handle_rpc(&cancelled_prompt);
    assert!(
        !needs_agent,
        "cancelled sessions must not reach the agent runner"
    );
    let cancelled_prompt: serde_json::Value = serde_json::from_str(&cancelled_prompt).unwrap();
    assert_eq!(cancelled_prompt["error"]["code"], -32002);

    let failures = evaluate_case_assertions(
        "The result is 42.",
        2,
        150,
        &["calculator".to_string()],
        Some(&["calculator".to_string(), "search".to_string()]),
        Some(&["rm_file".to_string()]),
        Some("42"),
        Some(r"\d+"),
        None,
        None,
        Some(5),
        Some(100),
    );
    assert_eq!(failures.len(), 2); // missing 'search' tool + exceeded token limit (150 > 100)

    let invalid_regex = evaluate_case_assertions(
        "anything",
        1,
        0,
        &[],
        None,
        None,
        None,
        Some("["),
        None,
        None,
        None,
        None,
    );
    assert_eq!(invalid_regex.len(), 1);
    assert!(invalid_regex[0].starts_with("Invalid expected regex pattern"));
}

#[test]
fn test_eval_case_validates_structured_output_schema_in_rust() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let schema = json!({
        "type": "object",
        "properties": {"answer": {"type": "integer", "minimum": 1}},
        "required": ["answer"],
        "additionalProperties": false
    });
    let evaluate = |content: &str, schema: &Value| -> Value {
        let request = json!({
            "content": content,
            "history": [],
            "expected_output_schema": schema
        });
        serde_json::from_str(&ish_invoke_json("eval.case", &request.to_string())).unwrap()
    };

    let valid = evaluate(r#"{"answer":42}"#, &schema);
    assert_eq!(valid["ok"], true);
    assert_eq!(valid["data"]["passed"], true);

    let invalid = evaluate(r#"{"answer":"42"}"#, &schema);
    assert_eq!(invalid["data"]["passed"], false);
    assert!(invalid["data"]["failure_reasons"][0]
        .as_str()
        .unwrap()
        .contains("Structured output schema validation failed"));

    let valid_tool_call_schema = ish_invoke_json(
        "abi.validate",
        r#"{"operation":"eval.case","payload":{"expected_tool_calls":[{"name":"lookup","arguments":{"query":"rust"}}]}}"#,
    );
    let valid_tool_call_schema: Value = serde_json::from_str(&valid_tool_call_schema).unwrap();
    assert_eq!(valid_tool_call_schema["data"]["valid"], true);

    let invalid_tool_call_schema = ish_invoke_json(
        "abi.validate",
        r#"{"operation":"eval.case","payload":{"expected_tool_calls":[{"name":"lookup"}]}}"#,
    );
    let invalid_tool_call_schema: Value = serde_json::from_str(&invalid_tool_call_schema).unwrap();
    assert_eq!(invalid_tool_call_schema["data"]["valid"], false);

    let malformed = evaluate("not json", &schema);
    assert_eq!(malformed["data"]["passed"], false);
    assert!(malformed["data"]["failure_reasons"][0]
        .as_str()
        .unwrap()
        .contains("Structured output is not valid JSON"));

    let direct_assertion = json!({
        "content": r#"{"answer":42}"#,
        "expected_output_schema": schema
    });
    let checked: Value = serde_json::from_str(&ish_invoke_json(
        "eval.assert",
        &direct_assertion.to_string(),
    ))
    .unwrap();
    assert_eq!(checked["data"]["passed"], true);

    let trajectory = json!({
        "content": "done",
        "history": [{"role":"assistant", "tool_calls":[
            {"id":"1", "name":"lookup", "arguments":{}}, {"id":"2", "name":"format", "arguments":{}}
        ]}],
        "expected_tool_sequence": ["lookup", "format"]
    });
    let checked: Value =
        serde_json::from_str(&ish_invoke_json("eval.case", &trajectory.to_string())).unwrap();
    assert_eq!(checked["data"]["passed"], true);

    let wrong_trajectory = json!({
        "content": "done",
        "history": [{"role":"assistant", "tool_calls":[
            {"id":"1", "name":"format", "arguments":{}}, {"id":"2", "name":"lookup", "arguments":{}}
        ]}],
        "expected_tool_sequence": ["lookup", "format"]
    });
    let checked: Value =
        serde_json::from_str(&ish_invoke_json("eval.case", &wrong_trajectory.to_string())).unwrap();
    assert_eq!(checked["data"]["passed"], false);
    assert!(checked["data"]["failure_reasons"][0]
        .as_str()
        .unwrap()
        .contains("Tool sequence mismatch"));

    let expected_calls = json!({
        "content": "done",
        "history": [{"role":"assistant", "tool_calls":[
            {"id":"provider-id", "name":"lookup", "arguments":{"query":"rust"}}
        ]}],
        "expected_tool_calls": [{"name":"lookup", "arguments":{"query":"rust"}}]
    });
    let checked: Value =
        serde_json::from_str(&ish_invoke_json("eval.case", &expected_calls.to_string())).unwrap();
    assert_eq!(checked["data"]["passed"], true);

    let wrong_args = json!({
        "content": "done",
        "history": [{"role":"assistant", "tool_calls":[
            {"id":"provider-id", "name":"lookup", "arguments":{"query":"rust"}}
        ]}],
        "expected_tool_calls": [{"name":"lookup", "arguments":{"query":"python"}}]
    });
    let checked: Value =
        serde_json::from_str(&ish_invoke_json("eval.case", &wrong_args.to_string())).unwrap();
    assert_eq!(checked["data"]["passed"], false);
    assert!(checked["data"]["failure_reasons"][0]
        .as_str()
        .unwrap()
        .contains("Tool call mismatch at index 0"));
}

#[test]
fn test_eval_suite_artifact_is_available_through_generic_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let request = json!({"cases":[
        {"id":"ok", "observed":{"content":"answer 42", "history":[], "total_tokens":5}, "expected":{"expected_output_contains":"42"}},
        {"id":"bad", "observed":{"content":"unknown", "history":[]}, "expected":{"expected_output_contains":"42"}}
    ]});
    let result: Value =
        serde_json::from_str(&ish_invoke_json("eval.suite", &request.to_string())).unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["data"]["artifact_version"], 2);
    assert_eq!(result["data"]["aggregate"]["passed"], 1);
    assert_eq!(result["data"]["aggregate"]["failed"], 1);

    let invalid: Value = serde_json::from_str(&ish_invoke_json("eval.suite", r#"{"cases":[{"id":"x","observed":{},"expected":{}},{"id":"x","observed":{},"expected":{}}]}"#)).unwrap();
    assert_eq!(invalid["ok"], false);
}

#[test]
fn test_eval_case_validation_is_shared_through_generic_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let result: Value = serde_json::from_str(&ish_invoke_json(
        "eval.validate_cases",
        &json!({"cases":[{"input":"question","expected_output_contains":"answer"}]}).to_string(),
    ))
    .unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(
        result["data"]["cases"][0]["id"],
        json!(ish_core::protocols::evaluation_case_id("question"))
    );
    let invalid: Value = serde_json::from_str(&ish_invoke_json(
        "eval.validate_cases",
        r#"{"cases":[{"input":"question","unexpected":true}]}"#,
    ))
    .unwrap();
    assert_eq!(invalid["ok"], false);
}

#[test]
fn eval_jsonl_parser_and_scoreboard_are_rust_owned() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::Value;
    let parsed: Value = serde_json::from_str(&ish_invoke_json(
        "eval.parse_jsonl",
        r##"{"text":"# cases\n\n{\"input\":\"hello\",\"id\":\"a\"}\n"}"##,
    ))
    .unwrap();
    assert_eq!(parsed["data"]["cases"][0]["input"], "hello");
    let invalid: Value = serde_json::from_str(&ish_invoke_json(
        "eval.parse_jsonl",
        r##"{"text":"{\"input\":7}"}"##,
    ))
    .unwrap();
    assert!(!invalid["ok"].as_bool().unwrap());
    assert!(invalid["error"].as_str().unwrap().contains("line 1"));

    let result: Value = serde_json::from_str(&ish_invoke_json(
        "eval.format_scoreboard",
        r#"{"suite":{"passed":1,"total":1,"accuracy_pct":100,"avg_duration_ms":2.5,"total_tokens":3,"results":[{"case_id":"a","passed":true,"turns":1,"duration_ms":2.5,"tokens":3,"tools_called":[],"failure_reasons":[]}]}}"#,
    )).unwrap();
    assert!(result["data"]["scoreboard"]
        .as_str()
        .unwrap()
        .contains("All assertions met"));
}

#[test]
fn eval_replay_validates_digest_and_normalizes_integral_json_numbers() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let suite: Value = serde_json::from_str(&ish_invoke_json(
        "eval.suite",
        &json!({
            "cases": [{"id":"case-1", "input":"hello", "observed":{"content":"hello"}, "expected":{}}]
        })
        .to_string(),
    ))
    .unwrap();
    assert!(suite["ok"].as_bool().unwrap());
    let artifact = &suite["data"];

    // JavaScript JSON serialization may turn an integral float into an integer.
    // That representation change is harmless, provided the stored digest and
    // all report content still match the Rust recomputation.
    let mut js_round_trip = artifact.clone();
    js_round_trip["aggregate"]["avg_duration_ms"] = json!(0);
    let replay: Value = serde_json::from_str(&ish_invoke_json(
        "eval.replay_artifact",
        &json!({"artifact": js_round_trip}).to_string(),
    ))
    .unwrap();
    assert!(replay["ok"].as_bool().unwrap());

    let mut tampered = artifact.clone();
    tampered["aggregate"]["passed"] = json!(99);
    let rejected: Value = serde_json::from_str(&ish_invoke_json(
        "eval.replay_artifact",
        &json!({"artifact": tampered}).to_string(),
    ))
    .unwrap();
    assert!(!rejected["ok"].as_bool().unwrap());
    assert!(rejected["error"]
        .as_str()
        .unwrap()
        .contains("digest mismatch"));
}

#[test]
fn metrics_lifecycle_filtering_and_extraction_are_rust_owned() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let created: Value = serde_json::from_str(&ish_invoke_json("metrics.create", "{}")).unwrap();
    let handle = created["data"]["handle"].as_str().unwrap();
    for request in [
        json!({"event":"after_model", "context":{"entity_type":"model", "duration_ms":12.5}}),
        json!({"event":"after_tool", "context":{"entity_type":"tool", "duration_ms":4.0}}),
        json!({"event":"model_error", "context":{}}),
        json!({"event":"before_model", "context":{"entity_type":"model", "duration_ms":900}}),
    ] {
        let result: Value = serde_json::from_str(&ish_invoke_json(
            "metrics.on_lifecycle",
            &json!({"handle":handle, "request":request}).to_string(),
        ))
        .unwrap();
        assert!(result["ok"].as_bool().unwrap());
    }
    let snapshot: Value = serde_json::from_str(&ish_invoke_json(
        "metrics.snapshot",
        &json!({"handle":handle}).to_string(),
    ))
    .unwrap();
    assert_eq!(snapshot["data"]["calls"]["model"], 1);
    assert_eq!(snapshot["data"]["calls"]["tool"], 1);
    assert_eq!(snapshot["data"]["errors"], 1);
    assert_eq!(snapshot["data"]["total_duration_ms"], 16.5);
    let _ = ish_invoke_json("handle.close", &json!({"handle":handle}).to_string());
}

#[test]
fn portable_host_helpers_are_owned_by_rust_abi_operations() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::Value;

    let host_context: Value = serde_json::from_str(&ish_invoke_json(
        "context.format_host_entries",
        &json!({"prompt":"base","entries":[{"key":"k","text":"é".repeat(121)}]}).to_string(),
    ))
    .unwrap();
    assert_eq!(
        host_context["data"]["entries"][0]["preview"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        123
    );
    assert!(host_context["data"]["prompt"]
        .as_str()
        .unwrap()
        .contains("[Host Context Active (1 items)]:"));

    let skills_request = json!({"prompt":"base","catalog_prompt":"### Available Skills (Progressive Disclosure)\n- a"});
    let skills: Value = serde_json::from_str(&ish_invoke_json(
        "skills.attach_prompt",
        &skills_request.to_string(),
    ))
    .unwrap();
    assert_eq!(
        skills["data"]["prompt"]
            .as_str()
            .unwrap()
            .matches("### Available Skills")
            .count(),
        1
    );

    let cascade: Value = serde_json::from_str(&ish_invoke_json(
        "model.cascade.normalize",
        r#"{"providers":[{"name":"gpt","temperature":0.2}]}"#,
    ))
    .unwrap();
    assert_eq!(cascade["data"]["providers"][0]["model"], "gpt");
    assert!(cascade["data"]["providers"][0].get("name").is_none());

    let tools: Value =
        serde_json::from_str(&ish_invoke_json("async_job.tool_definitions", "{}")).unwrap();
    assert_eq!(tools["data"]["tools"].as_array().unwrap().len(), 6);
    let message: Value = serde_json::from_str(&ish_invoke_json(
        "async_job.format",
        r#"{"action":"unknown_subagent","subagent_name":"reviewer","available":["z","a"]}"#,
    ))
    .unwrap();
    assert_eq!(
        message["data"]["text"],
        "Error: Unknown subagent 'reviewer'. Available: a, z"
    );

    let turn: Value = serde_json::from_str(&ish_invoke_json(
        "acp.complete_turn",
        r#"{"id":7,"response":"ok","session_id":"s"}"#,
    ))
    .unwrap();
    assert_eq!(turn["data"]["id"], 7);
    assert_eq!(turn["data"]["result"]["sessionId"], "s");
}

#[test]
fn eval_execution_failures_are_normalized_through_generic_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let result: Value = serde_json::from_str(&ish_invoke_json(
        "eval.case",
        &json!({"case_id":"case-7", "duration_ms":12.5, "execution_error":"provider failed"})
            .to_string(),
    ))
    .unwrap();
    assert_eq!(result["ok"], true);
    let data = &result["data"];
    assert_eq!(data["case_id"], "case-7");
    assert_eq!(data["passed"], false);
    assert_eq!(
        data["failure_reasons"][0],
        "Execution exception: provider failed"
    );
    assert_eq!(data["execution_error"], "provider failed");
    assert_eq!(data["duration_ms"], 12.5);
}

#[test]
fn evaluation_concurrency_normalization_is_shared_through_generic_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::Value;

    for (request, expected) in [
        (r#"{}"#, 4),
        (r#"{"concurrency":-2}"#, 1),
        (r#"{"concurrency":0}"#, 1),
        (r#"{"concurrency":3}"#, 3),
    ] {
        let result: Value =
            serde_json::from_str(&ish_invoke_json("eval.normalize_concurrency", request)).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["data"]["concurrency"], expected);
    }
    let invalid: Value = serde_json::from_str(&ish_invoke_json(
        "eval.normalize_concurrency",
        r#"{"concurrency":1.5}"#,
    ))
    .unwrap();
    assert_eq!(invalid["ok"], false);
}

#[test]
fn plan_steps_are_normalized_and_readable_through_generic_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::Value;

    let created: Value = serde_json::from_str(&ish_invoke_json("plan.create", "{}")).unwrap();
    let handle = created["data"]["handle"].as_str().unwrap();
    let request = serde_json::json!({
        "handle": handle,
        "steps": [
            {"step": "inspect", "description": "Inspect repository", "status": "in_progress", "details": "Read code"},
            {"task": "Verify behavior", "status": "invalid"}
        ]
    });
    let updated: Value =
        serde_json::from_str(&ish_invoke_json("plan.update", &request.to_string())).unwrap();
    assert!(updated["data"]["markdown"]
        .as_str()
        .unwrap()
        .contains("Inspect repository"));

    let steps_request = serde_json::json!({"handle": handle});
    let steps: Value =
        serde_json::from_str(&ish_invoke_json("plan.steps", &steps_request.to_string())).unwrap();
    assert_eq!(
        steps["data"]["steps"],
        serde_json::json!([
            {"id": "inspect", "title": "Inspect repository", "status": "in_progress", "notes": "Read code"},
            {"id": "2", "title": "Verify behavior", "status": "pending", "notes": null}
        ])
    );

    // plan.agent_tools returns exactly the tool descriptors plan.markdown carries, bound to the handle.
    let tools: Value = serde_json::from_str(&ish_invoke_json(
        "plan.agent_tools",
        &steps_request.to_string(),
    ))
    .unwrap();
    let markdown: Value = serde_json::from_str(&ish_invoke_json(
        "plan.markdown",
        &steps_request.to_string(),
    ))
    .unwrap();
    assert_eq!(tools["ok"], true);
    assert_eq!(tools["data"]["tools"], markdown["data"]["tools"]);
    assert_eq!(tools["data"]["tools"][0]["name"], "update_plan");
    assert_eq!(tools["data"]["tools"][0]["base_payload"]["handle"], handle);
    let missing: Value = serde_json::from_str(&ish_invoke_json(
        "plan.agent_tools",
        r#"{"handle":"plan_missing"}"#,
    ))
    .unwrap();
    assert_eq!(missing["ok"], false);
}

#[test]
fn http_server_security_policy_is_shared_through_generic_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::Value;

    let local: Value = serde_json::from_str(&ish_invoke_json(
        "server.validate_bind",
        r#"{"host":"127.0.0.1","has_auth_token":false}"#,
    ))
    .unwrap();
    assert_eq!(local["ok"], true);
    let remote_without_auth: Value = serde_json::from_str(&ish_invoke_json(
        "server.validate_bind",
        r#"{"host":"0.0.0.0","has_auth_token":false}"#,
    ))
    .unwrap();
    assert_eq!(remote_without_auth["ok"], false);
    for (request, allowed, status) in [
        (
            r#"{"authorization":"Bearer secret","auth_token":"secret","content_length":10,"max_body_bytes":10}"#,
            true,
            200,
        ),
        (
            r#"{"authorization":"Bearer wrong","auth_token":"secret","content_length":1,"max_body_bytes":10}"#,
            false,
            401,
        ),
        (
            r#"{"authorization":"","content_length":11,"max_body_bytes":10}"#,
            false,
            413,
        ),
        (
            r#"{"transfer_encoding":"chunked","has_content_length":false}"#,
            true,
            200,
        ),
        (r#"{"transfer_encoding":"gzip, chunked"}"#, false, 400),
        (
            r#"{"transfer_encoding":"chunked","has_content_length":true}"#,
            false,
            400,
        ),
    ] {
        let result: Value =
            serde_json::from_str(&ish_invoke_json("server.validate_request", request)).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["data"]["allowed"], allowed);
        assert_eq!(result["data"]["status"], status);
    }
    for request in [
        r#"{"host":7}"#,
        r#"{"host":"127.0.0.1","has_auth_token":"yes"}"#,
        r#"{"auth_token":7}"#,
        r#"{"content_length":1.5}"#,
        r#"{"transfer_encoding":1}"#,
        r#"{"has_content_length":"yes"}"#,
        r#"{"max_body_bytes":-1}"#,
    ] {
        let operation = if request.contains("host") || request.contains("has_auth_token") {
            "server.validate_bind"
        } else {
            "server.validate_request"
        };
        let invalid: Value = serde_json::from_str(&ish_invoke_json(operation, request)).unwrap();
        assert_eq!(invalid["ok"], false, "{operation}: {request}");
    }
}

#[test]
fn test_eval_artifact_diff_is_available_through_generic_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let before: Value = serde_json::from_str(&ish_invoke_json(
        "eval.suite",
        &json!({"cases":[{
            "id":"case-a",
            "observed":{"content":"old answer","history":[],"total_tokens":2},
            "expected":{"expected_output_contains":"answer"}
        }]})
        .to_string(),
    ))
    .unwrap();
    let after: Value = serde_json::from_str(&ish_invoke_json(
        "eval.suite",
        &json!({"cases":[{
            "id":"case-a",
            "observed":{"content":"new answer","history":[],"total_tokens":3},
            "expected":{"expected_output_contains":"answer"}
        },{
            "id":"case-b",
            "observed":{"content":"extra","history":[],"total_tokens":1},
            "expected":{"expected_output_contains":"extra"}
        }]})
        .to_string(),
    ))
    .unwrap();

    let diff: Value = serde_json::from_str(&ish_invoke_json(
        "eval.diff",
        &json!({
            "before_artifact_json": before["data"].to_string(),
            "after_artifact_json": after["data"].to_string()
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(diff["ok"], true);
    assert_eq!(diff["data"]["changed"][0]["id"], "case-a");
    assert_eq!(diff["data"]["added"][0]["id"], "case-b");
    assert_eq!(diff["data"]["aggregate_delta"]["total"], 1.0);

    let invalid: Value = serde_json::from_str(&ish_invoke_json(
        "eval.diff",
        &json!({
            "before_artifact_json": before["data"].to_string(),
            "after_artifact_json": r#"{"artifact_version":1}"#
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(invalid["ok"], false);
}

#[test]
fn test_eval_quality_gate_is_available_through_generic_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let artifact: Value = serde_json::from_str(&ish_invoke_json(
        "eval.suite",
        &json!({"cases":[{
            "id":"safe",
            "observed":{"content":"answer", "history":[], "duration_ms":2.0, "total_tokens":3},
            "expected":{"expected_output_contains":"answer", "safety_assertions":[
                {"kind":"output_not_contains", "value":"secret"},
                {"kind":"no_execution_error"}
            ]}
        }]})
        .to_string(),
    ))
    .unwrap();
    assert_eq!(artifact["ok"], true);

    let report: Value = serde_json::from_str(&ish_invoke_json(
        "eval.quality_gate",
        &json!({
            "artifact": artifact["data"],
            "policy": {"min_pass_rate_pct":100.0, "max_total_tokens":3, "require_all_cases_pass":true}
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["data"]["passed"], true);
    assert_eq!(report["data"]["checks"].as_array().unwrap().len(), 3);

    let tagged_artifact: Value = serde_json::from_str(&ish_invoke_json(
        "eval.suite",
        &json!({"cases":[
            {"id":"tool-ok", "tags":["tool-use", "safety"], "observed":{"content":"ok", "history":[], "total_tokens":4}, "expected":{"expected_output_contains":"ok"}},
            {"id":"tool-fail", "tags":["tool-use"], "observed":{"content":"no", "history":[], "total_tokens":8}, "expected":{"expected_output_contains":"ok"}}
        ]})
        .to_string(),
    ))
    .unwrap();
    assert_eq!(tagged_artifact["ok"], true);
    let by_tag: Value = serde_json::from_str(&ish_invoke_json(
        "eval.aggregate_by_tag",
        &json!({"artifact":tagged_artifact["data"]}).to_string(),
    ))
    .unwrap();
    assert_eq!(by_tag["ok"], true);
    assert_eq!(by_tag["data"]["tag_count"], 2);
    assert_eq!(by_tag["data"]["groups"][0]["tag"], "safety");
    assert_eq!(by_tag["data"]["groups"][0]["aggregate"]["passed"], 1);
    assert_eq!(by_tag["data"]["groups"][1]["aggregate"]["failed"], 1);

    let invalid: Value = serde_json::from_str(&ish_invoke_json(
        "eval.quality_gate",
        &json!({"artifact": artifact["data"], "policy":{"unknown_threshold":1}}).to_string(),
    ))
    .unwrap();
    assert_eq!(invalid["ok"], false);
}
