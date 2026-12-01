use async_trait::async_trait;
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use ish_core::{
    barrier::ArtifactBarrierConfig,
    data_plane::BlobTable,
    interceptors::TraceContext,
    models::MockModel,
    permissions::{NativeDataPlanePolicy, RegisterAccessRule},
    persistence::SqliteWalLogger,
    runner::{
        dereference_json_value_with_policy, CoreRunner, GuardrailStages, RunnerConfig, ToolBackend,
    },
    types::{ChatMessage, ModelResponse, ToolCall},
};

struct ParallelReadOnlyTool {
    name: &'static str,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    parallel_safe: bool,
}

#[async_trait]
impl ToolBackend for ParallelReadOnlyTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "Read an independent fixture value"
    }
    fn read_only(&self) -> bool {
        true
    }
    fn parallel_safe(&self) -> bool {
        self.parallel_safe
    }

    async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(80)).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(self.name.to_string())
    }
}

#[tokio::test]
async fn independent_read_only_tool_calls_execute_concurrently() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let response = ModelResponse {
        content: None,
        tool_calls: vec![
            ToolCall {
                id: "read-a".into(),
                name: "read_a".into(),
                arguments: json!({}),
            },
            ToolCall {
                id: "read-b".into(),
                name: "read_b".into(),
                arguments: json!({}),
            },
        ],
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: None,
        model: None,
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    };
    let done = ModelResponse {
        content: Some("both reads completed".into()),
        tool_calls: vec![],
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: None,
        model: None,
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    };
    let runner = CoreRunner::new(
        Arc::new(MockModel::new(vec![response, done])),
        vec![
            Arc::new(ParallelReadOnlyTool {
                name: "read_a",
                active: active.clone(),
                peak: peak.clone(),
                parallel_safe: true,
            }),
            Arc::new(ParallelReadOnlyTool {
                name: "read_b",
                active,
                peak: peak.clone(),
                parallel_safe: true,
            }),
        ],
        3,
        ArtifactBarrierConfig::default(),
    );

    let result = runner
        .run("tr_parallel_read_only".into(), None, "read both".into())
        .await
        .unwrap();
    assert_eq!(result.content, "both reads completed");
    assert_eq!(result.tool_calls_count, 2);
    assert_eq!(peak.load(Ordering::SeqCst), 2);
}

fn parallel_tool_model(calls: Vec<ToolCall>) -> MockModel {
    MockModel::new(vec![
        ModelResponse {
            content: None,
            tool_calls: calls,
            prompt_tokens: 1,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 2,
            latency_ms: 0.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
        ModelResponse {
            content: Some("calls completed".into()),
            tool_calls: vec![],
            prompt_tokens: 1,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 2,
            latency_ms: 0.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
    ])
}

fn two_tool_calls(first_name: &str, second_name: &str) -> Vec<ToolCall> {
    [first_name, second_name]
        .into_iter()
        .enumerate()
        .map(|(index, name)| ToolCall {
            id: format!("instrumented-{index}"),
            name: name.into(),
            arguments: json!({}),
        })
        .collect()
}

#[tokio::test]
async fn read_only_host_callbacks_without_parallel_safety_run_sequentially() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let runner = CoreRunner::new(
        Arc::new(parallel_tool_model(two_tool_calls("host_a", "host_b"))),
        vec![
            Arc::new(ParallelReadOnlyTool {
                name: "host_a",
                active: active.clone(),
                peak: peak.clone(),
                parallel_safe: false,
            }),
            Arc::new(ParallelReadOnlyTool {
                name: "host_b",
                active: active.clone(),
                peak: peak.clone(),
                parallel_safe: true,
            }),
        ],
        3,
        ArtifactBarrierConfig::default(),
    );

    let result = runner
        .run(
            "tr_unsafe_host_parallel_callbacks".into(),
            None,
            "read both".into(),
        )
        .await
        .unwrap();
    assert_eq!(result.tool_calls_count, 2);
    assert_eq!(peak.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn duplicate_read_only_tool_calls_commit_in_order() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let runner = CoreRunner::new(
        Arc::new(parallel_tool_model(two_tool_calls(
            "same_tool",
            "same_tool",
        ))),
        vec![Arc::new(ParallelReadOnlyTool {
            name: "same_tool",
            active: active.clone(),
            peak: peak.clone(),
            parallel_safe: true,
        })],
        3,
        ArtifactBarrierConfig::default(),
    );

    let result = runner
        .run(
            "tr_duplicate_parallel_tool_calls".into(),
            None,
            "repeat read".into(),
        )
        .await
        .unwrap();
    assert_eq!(result.tool_calls_count, 2);
    assert_eq!(peak.load(Ordering::SeqCst), 1);
}

struct LargeDirectReturnTool;

#[async_trait]
impl ToolBackend for LargeDirectReturnTool {
    fn name(&self) -> &str {
        "specialist_report"
    }
    fn description(&self) -> &str {
        "Return the specialist report"
    }
    fn return_direct(&self) -> bool {
        true
    }
    async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
        Ok("verified specialist report ".repeat(40))
    }
}

#[tokio::test]
async fn direct_return_keeps_full_answer_when_history_output_is_virtualized() {
    let tmp = tempfile::tempdir().unwrap();
    let report = "verified specialist report ".repeat(40);
    let response = ModelResponse {
        content: None,
        tool_calls: vec![ToolCall {
            id: "specialist-1".into(),
            name: "specialist_report".into(),
            arguments: json!({}),
        }],
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: None,
        model: None,
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    };
    let config = RunnerConfig {
        auto_virtualize: true,
        virtualize_threshold: 20,
        blob_table: Some(BlobTable::new(Some(tmp.path()))),
        ..Default::default()
    };
    let runner = CoreRunner::with_config(
        Arc::new(MockModel::new(vec![response])),
        vec![Arc::new(LargeDirectReturnTool)],
        2,
        ArtifactBarrierConfig::default(),
        config,
    );

    let result = runner
        .run("tr_large_direct_result".into(), None, "delegate".into())
        .await
        .unwrap();
    assert_eq!(result.content, report);
    let tool_message = result
        .history
        .iter()
        .find(|message| message.role == "tool")
        .unwrap();
    assert!(tool_message.content.as_deref().unwrap().contains("$DATA:"));
}

#[tokio::test]
async fn core_runner_propagates_w3c_parent_into_persisted_span_tree() {
    let logger = SqliteWalLogger::in_memory().unwrap();
    let model = Arc::new(MockModel::new(vec![
        ModelResponse {
            content: Some("calling echo".into()),
            tool_calls: vec![ToolCall {
                id: "echo-1".into(),
                name: "echo_tool".into(),
                arguments: json!({"msg": "hello"}),
            }],
            prompt_tokens: 1,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 2,
            latency_ms: 0.0,
            provider: Some("fixture".into()),
            model: Some("fixture-model".into()),
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        },
        ModelResponse {
            content: Some("completed".into()),
            tool_calls: vec![],
            prompt_tokens: 1,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 2,
            latency_ms: 0.0,
            provider: Some("fixture".into()),
            model: Some("fixture-model".into()),
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        },
    ]));
    let config = RunnerConfig {
        agent_name: "trace-child".into(),
        wal_logger: Some(logger.clone()),
        ..Default::default()
    };
    let runner = CoreRunner::with_config(
        model,
        vec![Arc::new(TestEchoTool)],
        2,
        ArtifactBarrierConfig::default(),
        config,
    );
    let context = TraceContext::parse(
        "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01",
        Some("vendor=value"),
    )
    .unwrap();

    let result = runner
        .run_with_trace_context(
            context,
            None,
            "child request".into(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let spans = logger.list_spans_with_parents(&result.trace_id).unwrap();
    let root = spans.iter().find(|span| span.4 == "agent_run").unwrap();
    assert_eq!(root.2.as_deref(), Some("0123456789abcdef"));
    let model_spans = spans
        .iter()
        .filter(|span| span.4 == "model")
        .collect::<Vec<_>>();
    assert_eq!(model_spans.len(), 2);
    assert!(model_spans
        .iter()
        .all(|span| span.2.as_deref() == Some(root.0.as_str())));
    let tool = spans.iter().find(|span| span.4 == "tool").unwrap();
    assert_eq!(tool.2.as_deref(), Some(model_spans[0].0.as_str()));

    // The original convenience API keeps its six-field tuple stable.
    let legacy_spans = logger.list_spans(&result.trace_id).unwrap();
    assert_eq!(legacy_spans.len(), 4);
    let _: (String, String, Option<String>, String, Option<String>, f64) =
        legacy_spans.into_iter().next().unwrap();
}

#[tokio::test]
async fn core_runner_hydrates_and_appends_session_history_in_rust() {
    let logger = SqliteWalLogger::in_memory().unwrap();
    logger
        .save_session_message(
            "session-core",
            "user",
            Some("persisted turn"),
            None,
            None,
            None,
            1.0,
        )
        .unwrap();
    let config = RunnerConfig {
        agent_name: "session-fixture".into(),
        wal_logger: Some(logger.clone()),
        ..Default::default()
    };
    let runner = CoreRunner::with_config(
        Arc::new(MockModel::new(vec![])),
        vec![],
        2,
        ArtifactBarrierConfig::default(),
        config,
    );

    let caller_history = vec![ChatMessage::user("caller supplied turn")];
    let result = runner
        .run_with_session_history(
            "tr_session_core".into(),
            None,
            "current turn".into(),
            Some(caller_history),
            Some("session-core".into()),
        )
        .await
        .unwrap();

    assert!(result.history.iter().any(|message| {
        message.role == "user" && message.content.as_deref() == Some("persisted turn")
    }));
    let saved = logger.get_session_messages("session-core").unwrap();
    assert_eq!(saved.len(), 4, "persisted + caller + current + assistant");
    assert_eq!(saved[0].1.as_deref(), Some("persisted turn"));
    assert_eq!(saved[1].1.as_deref(), Some("caller supplied turn"));
    assert_eq!(saved[2].1.as_deref(), Some("current turn"));
    assert_eq!(saved[3].0, "assistant");
    let spans = logger.list_spans(&result.trace_id).unwrap();
    assert_eq!(
        spans.len(),
        2,
        "stored assistant history must not be respanned; run and new model spans are stored"
    );
    assert_eq!(
        spans.iter().filter(|span| span.3 == "model").count(),
        1,
        "only the new model turn is spanned"
    );

    let second = runner
        .run_with_session_history(
            "tr_session_core_2".into(),
            None,
            "follow-up turn".into(),
            None,
            Some("session-core".into()),
        )
        .await
        .unwrap();
    assert!(second.history.iter().any(|message| {
        message.role == "user" && message.content.as_deref() == Some("current turn")
    }));
    assert_eq!(
        logger.get_session_messages("session-core").unwrap().len(),
        6
    );
}

#[tokio::test]
async fn test_staged_guardrails_run_in_rust_and_buffer_blocked_stream_output() {
    let model = Arc::new(MockModel::new(vec![ModelResponse {
        content: Some("blocked-output".into()),
        tool_calls: vec![],
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }]));
    let config = RunnerConfig {
        guardrails: GuardrailStages {
            input: vec![ish_core::interceptors::GuardrailChecker::new(
                vec![],
                vec!["blocked-input".into()],
            )],
            output: vec![ish_core::interceptors::GuardrailChecker::new(
                vec![],
                vec!["blocked-output".into()],
            )],
            ..Default::default()
        },
        ..Default::default()
    };
    let runner =
        CoreRunner::with_config(model, vec![], 3, ArtifactBarrierConfig::default(), config);

    let input_error = runner
        .run(
            "tr_input_guardrail".into(),
            None,
            "blocked-input request".into(),
        )
        .await
        .unwrap_err();
    assert!(input_error.starts_with("GuardrailViolationError: input:"));

    let mut events = Vec::new();
    let output_error = runner
        .run_with_history_streaming(
            "tr_output_guardrail".into(),
            None,
            "safe request".into(),
            None,
            &mut |event| events.push(event),
        )
        .await
        .unwrap_err();
    assert!(output_error.starts_with("GuardrailViolationError: output:"));
    assert!(events.iter().all(|event| event.event_type != "token"));

    let tool_response = || ModelResponse {
        content: None,
        tool_calls: vec![ToolCall {
            id: "guardrail_tool_call".into(),
            name: "echo_tool".into(),
            arguments: json!({"msg": "deny-me"}),
        }],
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    };
    let tool_input_runner = CoreRunner::with_config(
        Arc::new(MockModel::new(vec![tool_response()])),
        vec![Arc::new(TestEchoTool)],
        3,
        ArtifactBarrierConfig::default(),
        RunnerConfig {
            guardrails: GuardrailStages {
                tool_input: vec![ish_core::interceptors::GuardrailChecker::new(
                    vec![],
                    vec!["deny-me".into()],
                )],
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let tool_input_error = tool_input_runner
        .run(
            "tr_tool_input_guardrail".into(),
            None,
            "safe request".into(),
        )
        .await
        .unwrap_err();
    assert!(tool_input_error.starts_with("GuardrailViolationError: tool_input:"));

    let tool_output_runner = CoreRunner::with_config(
        Arc::new(MockModel::new(vec![tool_response()])),
        vec![Arc::new(TestEchoTool)],
        3,
        ArtifactBarrierConfig::default(),
        RunnerConfig {
            guardrails: GuardrailStages {
                tool_output: vec![ish_core::interceptors::GuardrailChecker::new(
                    vec![],
                    vec!["echo:".into()],
                )],
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let tool_output_error = tool_output_runner
        .run(
            "tr_tool_output_guardrail".into(),
            None,
            "safe request".into(),
        )
        .await
        .unwrap_err();
    assert!(tool_output_error.starts_with("GuardrailViolationError: tool_output:"));
}

#[tokio::test]
async fn test_runner_config_rejects_invalid_cost_budget_before_model_call() {
    let config = RunnerConfig::from_json(r#"{"max_cost_usd":-0.01}"#);
    let runner = CoreRunner::with_config(
        Arc::new(MockModel::new(vec![])),
        vec![],
        2,
        ArtifactBarrierConfig::default(),
        config,
    );
    let error = runner
        .run("tr_invalid_cost_config".into(), None, "hello".into())
        .await
        .expect_err("invalid cost budget must fail closed");
    assert!(error.starts_with("CostConfigurationError: max_cost_usd"));
    assert!(RunnerConfig::from_json(
        r#"{"max_cost_usd":null,"prompt_cost_per_million_tokens":null}"#
    )
    .cost_config_error
    .is_none());
    let manual_config_runner = CoreRunner::with_config(
        Arc::new(MockModel::new(vec![])),
        vec![],
        2,
        ArtifactBarrierConfig::default(),
        RunnerConfig {
            max_cost_usd: Some(-0.01),
            ..Default::default()
        },
    );
    let manual_error = manual_config_runner
        .run("tr_invalid_manual_cost_config".into(), None, "hello".into())
        .await
        .expect_err("manually constructed invalid cost config must fail closed");
    assert!(manual_error.starts_with("CostConfigurationError: max_cost_usd"));
}

#[test]
fn test_agent_guardrail_stages_are_published_in_abi_schema() {
    let valid = ish_core::ffi::ish_invoke_json(
        "abi.validate",
        r#"{"operation":"agent.run","payload":{"guardrails":{"input":[{"blocked_keywords":["secret"]}],"output":[{"denied_commands":["rm -rf"]}]}}}"#,
    );
    let valid: serde_json::Value = serde_json::from_str(&valid).unwrap();
    assert_eq!(valid["data"]["valid"], true, "{valid}");

    let invalid = ish_core::ffi::ish_invoke_json(
        "abi.validate",
        r#"{"operation":"agent.run","payload":{"guardrails":{"input":[{"unknown_policy_field":true}]}}}"#,
    );
    let invalid: serde_json::Value = serde_json::from_str(&invalid).unwrap();
    assert_eq!(invalid["data"]["valid"], false, "{invalid}");
}

#[test]
fn test_agent_session_id_is_published_in_abi_schema() {
    let valid = ish_core::ffi::ish_invoke_json(
        "abi.validate",
        r#"{"operation":"agent.run","payload":{"session_id":"conversation-1","persistence_handle":"persist-1"}}"#,
    );
    let valid: serde_json::Value = serde_json::from_str(&valid).unwrap();
    assert_eq!(valid["data"]["valid"], true, "{valid}");

    let invalid = ish_core::ffi::ish_invoke_json(
        "abi.validate",
        r#"{"operation":"agent.run","payload":{"session_id":""}}"#,
    );
    let invalid: serde_json::Value = serde_json::from_str(&invalid).unwrap();
    assert_eq!(invalid["data"]["valid"], false, "{invalid}");
}

#[test]
fn test_agent_structured_output_config_is_published_in_abi_schema() {
    let valid = ish_core::ffi::ish_invoke_json(
        "abi.validate",
        r#"{"operation":"agent.run","payload":{"structured_output_schema":{"type":"object","required":["answer"],"properties":{"answer":{"type":"string"}}},"structured_output_retries":2}}"#,
    );
    let valid: serde_json::Value = serde_json::from_str(&valid).unwrap();
    assert_eq!(valid["data"]["valid"], true, "{valid}");

    for retries in [-1, 6] {
        let invalid = ish_core::ffi::ish_invoke_json(
            "abi.validate",
            &serde_json::json!({
                "operation": "agent.run",
                "payload": {"structured_output_retries": retries}
            })
            .to_string(),
        );
        let invalid: serde_json::Value = serde_json::from_str(&invalid).unwrap();
        assert_eq!(invalid["data"]["valid"], false, "{invalid}");
    }
}

struct TestEchoTool;

#[async_trait]
impl ToolBackend for TestEchoTool {
    fn name(&self) -> &str {
        "echo_tool"
    }
    fn description(&self) -> &str {
        "Echo input parameter"
    }
    async fn call(&self, args: serde_json::Value) -> Result<String, String> {
        let msg = args.get("msg").and_then(|v| v.as_str()).unwrap_or("empty");
        Ok(format!("ECHO: {msg}"))
    }
}

#[tokio::test]
async fn denied_tool_input_precedes_approval_and_host_events() {
    struct ApprovalProbe {
        approval_checks: AtomicUsize,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl ToolBackend for ApprovalProbe {
        fn name(&self) -> &str {
            "approval_probe"
        }
        fn description(&self) -> &str {
            "Counts approval and dispatch callbacks"
        }
        async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("called".into())
        }
        fn requires_approval(&self) -> Result<bool, String> {
            self.approval_checks.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
    }

    let tool = Arc::new(ApprovalProbe {
        approval_checks: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
    });
    let model = Arc::new(MockModel::new(vec![ModelResponse {
        content: None,
        tool_calls: vec![ToolCall {
            id: "denied-call".into(),
            name: "approval_probe".into(),
            arguments: json!({"payload": "blocked-content"}),
        }],
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: None,
        model: None,
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }]));
    let config = RunnerConfig {
        guardrails: GuardrailStages {
            tool_input: vec![ish_core::interceptors::GuardrailChecker::new(
                vec![],
                vec!["blocked-content".into()],
            )],
            ..Default::default()
        },
        ..Default::default()
    };
    let runner = CoreRunner::with_config(
        model,
        vec![tool.clone()],
        1,
        ArtifactBarrierConfig::default(),
        config,
    );
    let mut events = Vec::new();
    let result = runner
        .run_with_history_streaming(
            "tr_denied_tool_input".into(),
            None,
            "invoke the tool".into(),
            None,
            &mut |event| events.push(event.event_type),
        )
        .await;

    assert!(result
        .unwrap_err()
        .starts_with("GuardrailViolationError: tool_input:"));
    assert_eq!(tool.approval_checks.load(Ordering::SeqCst), 0);
    assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
    assert!(!events.iter().any(|event| event == "tool_start"));
}

#[tokio::test]
async fn test_runner_multi_turn_loop_with_tools() {
    let responses = vec![
        ModelResponse {
            content: Some("Calling echo tool...".into()),
            tool_calls: vec![ToolCall {
                id: "call_1".into(),
                name: "echo_tool".into(),
                arguments: json!({"msg": "hello from rust"}),
            }],
            prompt_tokens: 15,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 10,
            reasoning_tokens: 0,
            total_tokens: 25,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
        ModelResponse {
            content: Some("Tool returned successfully. Final answer.".into()),
            tool_calls: vec![],
            prompt_tokens: 30,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 15,
            reasoning_tokens: 0,
            total_tokens: 45,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
    ];

    let mock_model = Arc::new(MockModel::new(responses));
    let tools: Vec<Arc<dyn ToolBackend>> = vec![Arc::new(TestEchoTool)];

    let runner = CoreRunner::new(mock_model, tools, 10, ArtifactBarrierConfig::default());

    let result = runner
        .run(
            "tr_rust_1".to_string(),
            Some("You are a test assistant".to_string()),
            "Execute echo".to_string(),
        )
        .await
        .expect("Runner must complete execution");

    assert_eq!(result.content, "Tool returned successfully. Final answer.");
    assert_eq!(result.tool_calls_count, 1);
    assert_eq!(result.total_tokens, 70);
    assert!(result.cost_is_estimate);

    // Verify history turns
    assert!(result
        .history
        .iter()
        .any(|m| m.role == "tool" && m.content.as_deref() == Some("ECHO: hello from rust")));
}

#[tokio::test]
async fn test_runner_existing_history_preservation() {
    use ish_core::types::ChatMessage;

    let responses = vec![ModelResponse {
        content: Some("I remember your name is Bob!".into()),
        tool_calls: vec![],
        prompt_tokens: 20,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 10,
        reasoning_tokens: 0,
        total_tokens: 30,
        latency_ms: 1.0,
        provider: None,
        model: None,
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }];

    let mock_model = Arc::new(MockModel::new(responses));
    let runner = CoreRunner::new(mock_model, vec![], 5, ArtifactBarrierConfig::default());

    let existing = vec![
        ChatMessage::system("You are a helpful assistant"),
        ChatMessage::user("My name is Bob"),
        ChatMessage::assistant("Nice to meet you, Bob!"),
    ];

    let result = runner
        .run_with_history(
            "tr_hist_1".into(),
            None,
            "What is my name?".into(),
            Some(existing),
        )
        .await
        .unwrap();

    assert_eq!(result.content, "I remember your name is Bob!");
    assert_eq!(result.history.len(), 5); // 3 existing + 1 user prompt + 1 assistant
}

#[tokio::test]
async fn test_runner_fatal_error_propagation() {
    struct FailingTool;
    #[async_trait]
    impl ToolBackend for FailingTool {
        fn name(&self) -> &str {
            "fail_tool"
        }
        fn description(&self) -> &str {
            "Always fails"
        }
        async fn call(&self, _args: serde_json::Value) -> Result<String, String> {
            Err("FatalPythonError::CustomError::Tool crashed unexpectedly".into())
        }
    }

    let responses = vec![ModelResponse {
        content: Some("Calling fail tool...".into()),
        tool_calls: vec![ToolCall {
            id: "c_fail".into(),
            name: "fail_tool".into(),
            arguments: json!({}),
        }],
        prompt_tokens: 10,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 5,
        reasoning_tokens: 0,
        total_tokens: 15,
        latency_ms: 1.0,
        provider: None,
        model: None,
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }];

    let mock_model = Arc::new(MockModel::new(responses));
    let runner = CoreRunner::new(
        mock_model,
        vec![Arc::new(FailingTool)],
        5,
        ArtifactBarrierConfig::default(),
    );

    let err = runner
        .run("tr_err".into(), None, "Run fail".into())
        .await
        .unwrap_err();
    assert!(err.contains("FatalPythonError::CustomError"));
}

#[tokio::test]
async fn test_runner_non_fatal_tool_error_formatting() {
    struct SoftFailTool;
    #[async_trait]
    impl ToolBackend for SoftFailTool {
        fn name(&self) -> &str {
            "soft_fail"
        }
        fn description(&self) -> &str {
            "Returns non-fatal error"
        }
        async fn call(&self, _args: serde_json::Value) -> Result<String, String> {
            Err("File not found: data.txt".into())
        }
    }

    let responses = vec![
        ModelResponse {
            content: Some("Calling soft fail...".into()),
            tool_calls: vec![ToolCall {
                id: "c_soft".into(),
                name: "soft_fail".into(),
                arguments: json!({}),
            }],
            prompt_tokens: 10,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 5,
            reasoning_tokens: 0,
            total_tokens: 15,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
        ModelResponse {
            content: Some("Recovered from error".into()),
            tool_calls: vec![],
            prompt_tokens: 20,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 5,
            reasoning_tokens: 0,
            total_tokens: 25,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
    ];

    let mock = Arc::new(MockModel::new(responses));
    let runner = CoreRunner::new(
        mock,
        vec![Arc::new(SoftFailTool)],
        5,
        ArtifactBarrierConfig::default(),
    );
    let res = runner
        .run("tr_soft".into(), None, "Try file".into())
        .await
        .unwrap();
    assert_eq!(res.content, "Recovered from error");
    assert!(res.history.iter().any(|m| m.role == "tool"
        && m.content
            .as_deref()
            .unwrap_or("")
            .contains("Error executing tool 'soft_fail': File not found")));
}

#[tokio::test]
async fn test_runner_max_steps_exceeded() {
    let loop_response = ModelResponse {
        content: Some("Looping...".into()),
        tool_calls: vec![ToolCall {
            id: "c_loop".into(),
            name: "echo_tool".into(),
            arguments: json!({"msg": "loop"}),
        }],
        prompt_tokens: 5,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 5,
        reasoning_tokens: 0,
        total_tokens: 10,
        latency_ms: 1.0,
        provider: None,
        model: None,
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    };

    let responses = vec![
        loop_response.clone(),
        loop_response.clone(),
        loop_response.clone(),
    ];
    let mock = Arc::new(MockModel::new(responses));
    let runner = CoreRunner::new(
        mock,
        vec![Arc::new(TestEchoTool)],
        2,
        ArtifactBarrierConfig::default(),
    );

    let res = runner
        .run("tr_max".into(), None, "Run infinite".into())
        .await
        .unwrap();
    assert_eq!(res.tool_calls_count, 2);
}

#[test]
fn test_cycle_detector_and_guardrail_checker() {
    use ish_core::interceptors::{CycleDetector, GuardrailChecker};

    let det = CycleDetector::new(3, 6);
    assert_eq!(det.record_and_check("bash", "{\"cmd\":\"ls\"}"), (false, 1));
    assert_eq!(det.record_and_check("bash", "{\"cmd\":\"ls\"}"), (false, 2));
    assert_eq!(det.record_and_check("bash", "{\"cmd\":\"ls\"}"), (true, 3));

    let guard = GuardrailChecker::new(vec!["rm -rf".to_string()], vec!["drop table".to_string()]);
    assert_eq!(guard.check("sudo rm -rf /").unwrap().0, "PermissionError");
    assert_eq!(
        guard.check("SELECT * ; DROP TABLE users").unwrap().0,
        "ValueError"
    );
    assert!(guard.check("ls -la").is_none());
}

#[tokio::test]
async fn test_runner_auto_virtualization_and_handle_dereferencing() {
    use ish_core::data_plane::BlobTable;
    use ish_core::runner::{CoreRunner, RunnerConfig, ToolBackend};

    struct LargeProducerTool;
    #[async_trait]
    impl ToolBackend for LargeProducerTool {
        fn name(&self) -> &str {
            "produce_data"
        }
        fn description(&self) -> &str {
            "Produces large payload"
        }
        async fn call(&self, _args: serde_json::Value) -> Result<String, String> {
            Ok("X".repeat(250))
        }
    }

    struct ConsumerTool;
    #[async_trait]
    impl ToolBackend for ConsumerTool {
        fn name(&self) -> &str {
            "consume_data"
        }
        fn description(&self) -> &str {
            "Consumes dereferenced payload"
        }
        async fn call(&self, args: serde_json::Value) -> Result<String, String> {
            let input = args.get("payload").and_then(|v| v.as_str()).unwrap_or("");
            Ok(format!("RECEIVED_LEN={}", input.len()))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let blob_table = BlobTable::new(Some(tmp.path()));

    let responses = vec![
        ModelResponse {
            content: Some("Producing...".into()),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "produce_data".into(),
                arguments: json!({}),
            }],
            prompt_tokens: 10,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 5,
            reasoning_tokens: 0,
            total_tokens: 15,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
        ModelResponse {
            content: Some("Consuming via $SOURCE_DATA:produce_data...".into()),
            tool_calls: vec![ToolCall {
                id: "c2".into(),
                name: "consume_data".into(),
                arguments: json!({"payload": "$SOURCE_DATA:produce_data"}),
            }],
            prompt_tokens: 15,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 5,
            reasoning_tokens: 0,
            total_tokens: 20,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
        ModelResponse {
            content: Some("Done!".into()),
            tool_calls: vec![],
            prompt_tokens: 20,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 5,
            reasoning_tokens: 0,
            total_tokens: 25,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
    ];

    let cfg = RunnerConfig {
        auto_virtualize: true,
        virtualize_threshold: 100,
        tombstone_observations: true,
        tombstone_threshold: 20,
        blob_table: Some(blob_table),
        ..Default::default()
    };

    let runner = CoreRunner::with_config(
        Arc::new(MockModel::new(responses)),
        vec![Arc::new(LargeProducerTool), Arc::new(ConsumerTool)],
        5,
        ArtifactBarrierConfig::default(),
        cfg,
    );

    let res = runner
        .run("tr_virt".into(), None, "Run pipeline".into())
        .await
        .unwrap();
    assert_eq!(res.content, "Done!");
    assert!(res
        .history
        .iter()
        .any(|m| m.role == "tool" && m.content.as_deref().unwrap_or("").contains("\"$DATA:")));
    assert!(res
        .history
        .iter()
        .any(|m| m.role == "tool" && m.content.as_deref() == Some("RECEIVED_LEN=250")));
}

#[tokio::test]
async fn test_runner_circuit_breaker_and_budget_enforcement() {
    use ish_core::runner::{CoreRunner, RunnerConfig};

    let tc = ToolCall {
        id: "c_rep".into(),
        name: "echo_tool".into(),
        arguments: json!({"msg": "same"}),
    };
    let responses = vec![
        ModelResponse {
            content: None,
            tool_calls: vec![tc.clone(), tc.clone(), tc.clone()],
            prompt_tokens: 50,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 50,
            reasoning_tokens: 0,
            total_tokens: 100,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
        ModelResponse {
            content: Some("Stopped after circuit breaker".into()),
            tool_calls: vec![],
            prompt_tokens: 20,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 10,
            reasoning_tokens: 0,
            total_tokens: 30,
            latency_ms: 1.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        },
    ];

    let cfg = RunnerConfig {
        enable_circuit_breaker: true,
        ..Default::default()
    };
    let runner = CoreRunner::with_config(
        Arc::new(MockModel::new(responses)),
        vec![Arc::new(TestEchoTool)],
        5,
        ArtifactBarrierConfig::default(),
        cfg,
    );

    let res = runner
        .run("tr_cb".into(), None, "Test cb".into())
        .await
        .unwrap();
    assert!(res.history.iter().any(|m| m.role == "tool"
        && m.content
            .as_deref()
            .unwrap_or("")
            .contains("[Circuit Breaker]")));
}

#[test]
fn test_plan_state_and_prompt_assembly() {
    use ish_core::runner::{assemble_system_prompt, PlanState};

    let plan = PlanState::new();
    plan.update_steps(vec![
        (
            "1".into(),
            "Analyze".into(),
            "completed".into(),
            Some("Done fast".into()),
        ),
        ("2".into(), "Implement".into(), "in_progress".into(), None),
    ]);
    let md = plan.to_markdown();
    assert!(md.contains("- [x] **#1**: Analyze [COMPLETED] (Done fast)"));
    assert!(md.contains("- [/] **#2**: Implement [IN_PROGRESS]"));

    let prompt = assemble_system_prompt(
        "Base instructions",
        &[("explorer".into(), "Explore repo".into())],
        &[("env".into(), "production".into())],
        None,
    );
    assert!(prompt.contains("### Available Subagents"));
    assert!(prompt.contains("- `explorer`: Explore repo"));
    assert!(prompt.contains("### Shared Context: `env`\nproduction"));
}

#[test]
fn test_agents_md_memory_and_two_tier_prompt() {
    use ish_core::memory::{AgentsMdMemory, MemoryStore};

    let tmp = tempfile::tempdir().unwrap();
    let md_path = tmp.path().join("AGENTS.md");
    std::fs::write(&md_path, "# Project Rules\nAlways run cargo test.").unwrap();

    let ag_mem = AgentsMdMemory::new(md_path.to_str().unwrap());
    ag_mem.append_pitfall("Never block async runtime", "tokio");
    let loaded = ag_mem.load();
    assert!(loaded.contains("# Project Rules"));
    assert!(loaded.contains("- Never block async runtime (tokio)"));

    let store = MemoryStore::new();
    store.store("agent", "db_schema", "users(id, email)");
    let block = store.get_system_prompt_block();
    assert!(block.contains("`db_schema`"));
    assert!(store
        .recall_formatted("users", None)
        .contains("[AGENT] db_schema: users(id, email)"));
}

#[test]
fn test_agent_resume_plan_is_shared_through_abi() {
    use ish_core::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    let snapshot = json!({
        "snapshot_id": "snap_plan_test",
        "trace_id": "trace_plan_test",
        "status": "pending_approval",
        "step_index": 2,
        "history_json": r#"[{"role":"user","content":"perform action"}]"#,
        "pending_actions_json": r#"[{"id":"call_1","name":"write","arguments":{"path":"file.txt"}}]"#
    });
    let approved: Value = serde_json::from_str(&ish_invoke_json(
        "agent.resume.plan",
        &json!({"snapshot":snapshot, "approved":true}).to_string(),
    ))
    .unwrap();
    assert_eq!(approved["ok"], true);
    assert_eq!(approved["data"]["trace_id"], "trace_plan_test");
    assert_eq!(
        approved["data"]["actions"][0]["intent_id"],
        "approval:snap_plan_test:call_1"
    );
    assert_eq!(approved["data"]["step_index"], 3);

    let rejected_snapshot = json!({
        "snapshot_id": "snap_plan_test",
        "status": "pending_approval",
        "history_json": r#"[]"#,
        "pending_actions_json": r#"[{"id":"call_1","name":"write","arguments":{}}]"#
    });
    let rejected: Value = serde_json::from_str(&ish_invoke_json(
        "agent.resume.plan",
        &json!({"snapshot":rejected_snapshot,"approved":false,"feedback":"denied"}).to_string(),
    ))
    .unwrap();
    assert_eq!(rejected["data"]["actions"].as_array().unwrap().len(), 0);
    assert_eq!(
        rejected["data"]["history"][0]["content"],
        "Action rejected: denied"
    );
    assert_eq!(rejected["data"]["history"][0]["tool_call_id"], "call_1");

    let consumed: Value = serde_json::from_str(&ish_invoke_json(
        "agent.resume.plan",
        &json!({"snapshot":{"snapshot_id":"snap_plan_test","status":"completed"}}).to_string(),
    ))
    .unwrap();
    assert_eq!(consumed["ok"], false);
    assert!(consumed["error"]
        .as_str()
        .unwrap()
        .contains("not resumable"));
}

#[test]
fn test_universal_ffi_json_bridge_for_all_languages() {
    use ish_core::ffi::{global_registry, ish_ffi_call, ish_ffi_free, ish_invoke_json};
    use std::ffi::{CStr, CString};

    let tmp = tempfile::tempdir().unwrap();
    let create_req = serde_json::json!({"root_dir": tmp.path().to_str().unwrap()}).to_string();
    let resp_str = ish_invoke_json("sandbox.create", &create_req);
    let resp: serde_json::Value = serde_json::from_str(&resp_str).unwrap();
    assert!(resp.get("ok").unwrap().as_bool().unwrap());
    let handle = resp["data"]["handle"].as_str().unwrap().to_string();

    // Test C-ABI extern "C" call (used by C#, Java, TypeScript, Go)
    let op_c = CString::new("sandbox.write_file").unwrap();
    let payload_c = CString::new(
        serde_json::json!({
            "handle": handle,
            "path": "ffi_test.txt",
            "content": "hello from universal C-ABI!"
        })
        .to_string(),
    )
    .unwrap();

    unsafe {
        let raw_ptr = ish_ffi_call(op_c.as_ptr(), payload_c.as_ptr());
        let out_str = CStr::from_ptr(raw_ptr).to_str().unwrap().to_string();
        ish_ffi_free(raw_ptr);
        assert!(out_str.contains("Successfully wrote"));
    }

    let read_resp: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "sandbox.read_file",
        &serde_json::json!({"handle": handle, "path": "ffi_test.txt"}).to_string(),
    ))
    .unwrap();
    assert!(read_resp["data"]["output"]
        .as_str()
        .unwrap()
        .contains("hello from universal C-ABI!"));

    // The language-neutral ABI exposes the same atomic claim used by PyO3.
    let persistence_resp: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.create",
        &serde_json::json!({"path": tmp.path().join("ffi-intents.db").to_str().unwrap()})
            .to_string(),
    ))
    .unwrap();
    let persistence_handle = persistence_resp["data"]["handle"].as_str().unwrap();
    let logger = global_registry()
        .persistence
        .get(persistence_handle)
        .unwrap()
        .clone();
    let snapshot_saved: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.snapshot.save",
        &serde_json::json!({"handle": persistence_handle, "snapshot_id": "approval-ffi", "payload": {"status": "pending_approval"}}).to_string(),
    )).unwrap();
    assert_eq!(snapshot_saved["ok"], true);
    let revision = logger
        .get_snapshot_with_revision("approval-ffi")
        .unwrap()
        .unwrap()
        .1;
    let claim_req = serde_json::json!({"handle": persistence_handle, "snapshot_id": "approval-ffi", "expected_revision": revision, "claim_token": "ffi-owner"}).to_string();
    let claim_a: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.snapshot.claim_resume",
        &claim_req,
    ))
    .unwrap();
    let claim_b_req = serde_json::json!({"handle": persistence_handle, "snapshot_id": "approval-ffi", "expected_revision": revision, "claim_token": "other-owner"}).to_string();
    let claim_b: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.snapshot.claim_resume",
        &claim_b_req,
    ))
    .unwrap();
    assert_eq!(claim_a["data"]["claimed"], true);
    assert_eq!(claim_b["data"]["claimed"], false);
    let claimed_save_req = serde_json::json!({"handle": persistence_handle, "snapshot_id": "approval-ffi", "expected_revision": revision, "claim_token": "ffi-owner", "payload": {"status": "resumed"}}).to_string();
    let claimed_save: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.snapshot.save_claimed",
        &claimed_save_req,
    ))
    .unwrap();
    assert_eq!(claimed_save["data"]["saved"], true);
    let finish_req = serde_json::json!({"handle": persistence_handle, "snapshot_id": "approval-ffi", "claim_token": "ffi-owner", "status": "completed"}).to_string();
    let finished: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.snapshot.finish_resume",
        &finish_req,
    ))
    .unwrap();
    assert_eq!(finished["data"]["finished"], true);
    let inspected: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.snapshot.get_resume_claim",
        &serde_json::json!({"handle": persistence_handle, "snapshot_id": "approval-ffi"})
            .to_string(),
    ))
    .unwrap();
    assert_eq!(inspected["data"]["claim"]["status"], "completed");

    logger
        .save_snapshot(
            "approval-reconcile",
            "{\"status\":\"pending_approval\"}",
            10.0,
        )
        .unwrap();
    let revision = logger
        .get_snapshot_with_revision("approval-reconcile")
        .unwrap()
        .unwrap()
        .1;
    assert!(logger
        .claim_approval_resume("approval-reconcile", revision, "reconcile-owner", 11.0)
        .unwrap());
    assert!(logger
        .finish_approval_resume("approval-reconcile", "reconcile-owner", "uncertain", 12.0)
        .unwrap());
    let reconcile_req = serde_json::json!({"handle": persistence_handle, "snapshot_id": "approval-reconcile", "resolution": "retry", "process_stopped": true, "safe_to_retry": true}).to_string();
    let reconciled: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.snapshot.reconcile_resume",
        &reconcile_req,
    ))
    .unwrap();
    assert_eq!(reconciled["data"]["reconciled"], true);
    let inspect_req =
        serde_json::json!({"handle": persistence_handle, "snapshot_id": "approval-reconcile"})
            .to_string();
    let inspected: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.snapshot.get_resume_claim",
        &inspect_req,
    ))
    .unwrap();
    assert_eq!(inspected["data"]["claim"]["status"], "retry_authorized");

    assert!(logger
        .claim_workflow_step(
            "workflow-claim",
            "charge",
            "charge-1",
            "{\"amount\":7}",
            1.0,
        )
        .unwrap());
    let resolved_claim: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "workflow.reconcile_claim",
        &serde_json::json!({
            "handle": persistence_handle,
            "workflow_id": "workflow-claim",
            "step_name": "charge",
            "step_key": "charge-1",
            "resolution": "completed",
            "output": {"receipt": "r-1"},
            "process_stopped": true
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(resolved_claim["data"]["resolved"], true);
    let valid_reconciliation_schema: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "abi.validate",
        &serde_json::json!({
            "operation": "workflow.reconcile_claim",
            "payload": {
                "handle": persistence_handle,
                "workflow_id": "workflow-claim",
                "step_name": "charge",
                "step_key": "charge-1",
                "resolution": "retry",
                "process_stopped": true,
                "safe_to_retry": true
            }
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(valid_reconciliation_schema["data"]["valid"], true);
    let invalid_reconciliation_schema: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "abi.validate",
        &serde_json::json!({
            "operation": "workflow.reconcile_claim",
            "payload": {
                "handle": persistence_handle,
                "workflow_id": "workflow-claim",
                "step_name": "charge",
                "step_key": "charge-1",
                "resolution": "retry"
            }
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(invalid_reconciliation_schema["data"]["valid"], false);
    let replayed_step: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "workflow.run_step",
        &serde_json::json!({
            "handle": persistence_handle,
            "workflow_id": "workflow-claim",
            "step_name": "charge",
            "step_key": "charge-1",
            "operation": "crypto.sha256",
            "input": {"amount": 7}
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(replayed_step["data"]["output"]["receipt"], "r-1");

    let intent = serde_json::json!({
        "intent_id": "ffi-approval",
        "step_id": "tool-call",
        "idempotency_key": "ffi-approval",
        "tool_name": "external_write",
        "arguments_json": "{}",
        "capability_tier": "Neither",
        "status": "PendingIntent",
        "created_at": 1.0,
        "updated_at": 1.0,
        "result_json": null,
        "error_message": null
    });
    let claim_req = serde_json::json!({"handle": persistence_handle, "intent": intent}).to_string();
    let claim: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.intent.claim_irreversible",
        &claim_req,
    ))
    .unwrap();
    assert_eq!(claim["data"]["claimed"], true);
    assert!(claim["data"]["completed_result_json"].is_null());

    let completion: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.intent.update",
        &serde_json::json!({
            "handle": persistence_handle,
            "intent_id": "ffi-approval",
            "status": "Completed",
            "result": {"ok": true}
        })
        .to_string(),
    ))
    .unwrap();
    assert!(completion["ok"].as_bool().unwrap());
    let replay: serde_json::Value = serde_json::from_str(&ish_invoke_json(
        "persistence.intent.claim_irreversible",
        &claim_req,
    ))
    .unwrap();
    assert_eq!(replay["data"]["claimed"], false);
    assert_eq!(replay["data"]["completed_result_json"], r#"{"ok":true}"#);
}

#[tokio::test]
async fn test_delegation_binding_and_register_shadowing_regression() {
    // Exact scenario requested by auditor:
    // Parent: $SOURCE_DATA = original telemetry (from fetch_telemetry)
    // Delegate to Child: bind original telemetry as immutable inherited reference
    // Child: execute intermediate_tool() -> $SOURCE_DATA = intermediate output
    // Child: resolve qualified parent reference ($SOURCE_DATA:fetch_telemetry) -> expected: original telemetry
    // Child: resolve bare $SOURCE_DATA -> expected: intermediate output
    // Inverse: unauthorized child must not access parent's original telemetry merely because reference was inherited.

    let mut parent_source_data = std::collections::HashMap::new();
    parent_source_data.insert(
        "fetch_telemetry".to_string(),
        "ORIGINAL_TELEMETRY_PAYLOAD_V1".to_string(),
    );

    // Snapshot delegation to child
    let child_inherited_data = parent_source_data.clone();

    // Child executes intermediate_tool
    let mut child_source_data = std::collections::HashMap::new();
    child_source_data.insert(
        "intermediate_tool".to_string(),
        "INTERMEDIATE_OUTPUT_CHILD_V2".to_string(),
    );

    // Policy allowing authorized_child to access both fetch_telemetry and intermediate_tool
    let policy = NativeDataPlanePolicy::new(
        vec![
            RegisterAccessRule {
                agent_pattern: "authorized_child".to_string(),
                source_tool_pattern: "fetch_telemetry".to_string(),
                target_tool_pattern: Some("diagnostic_tool".to_string()),
                mode: "allow".to_string(),
            },
            RegisterAccessRule {
                agent_pattern: "authorized_child".to_string(),
                source_tool_pattern: "intermediate_tool".to_string(),
                target_tool_pattern: Some("diagnostic_tool".to_string()),
                mode: "allow".to_string(),
            },
            // Explicit deny for unauthorized_child
            RegisterAccessRule {
                agent_pattern: "unauthorized_child".to_string(),
                source_tool_pattern: "fetch_telemetry".to_string(),
                target_tool_pattern: None,
                mode: "deny".to_string(),
            },
        ],
        "deny",
    );

    // 1. Child resolves qualified parent reference ($SOURCE_DATA:fetch_telemetry) -> returns original telemetry
    let qualified_req = serde_json::json!({
        "telemetry_input": "$SOURCE_DATA:fetch_telemetry"
    });
    let qualified_res = dereference_json_value_with_policy(
        &qualified_req,
        &child_source_data,
        &child_inherited_data,
        None,
        None,
        Some(&policy),
        "authorized_child",
        "diagnostic_tool",
    )
    .expect("Should resolve qualified parent telemetry");

    assert_eq!(
        qualified_res["telemetry_input"],
        "ORIGINAL_TELEMETRY_PAYLOAD_V1"
    );

    // 2. Child resolves bare $SOURCE_DATA -> returns child intermediate output (local register shadows bare ref)
    let bare_req = serde_json::json!({
        "current_state": "$SOURCE_DATA"
    });
    let bare_res = dereference_json_value_with_policy(
        &bare_req,
        &child_source_data,
        &child_inherited_data,
        None,
        None,
        Some(&policy),
        "authorized_child",
        "diagnostic_tool",
    )
    .expect("Should resolve bare $SOURCE_DATA to child intermediate output");

    assert_eq!(bare_res["current_state"], "INTERMEDIATE_OUTPUT_CHILD_V2");

    // 3. Inverse: unauthorized child MUST NOT access parent's original telemetry merely because reference was inherited
    let unauth_err = dereference_json_value_with_policy(
        &qualified_req,
        &child_source_data,
        &child_inherited_data,
        None,
        None,
        Some(&policy),
        "unauthorized_child",
        "diagnostic_tool",
    )
    .unwrap_err();

    assert!(unauth_err.contains("DataPlanePolicyViolationError"));
    assert!(unauth_err.contains("unauthorized_child"));
    assert!(unauth_err.contains("cannot access register 'fetch_telemetry'"));
}

struct MockUnfoldableTool {
    name: String,
    unfoldable: bool,
    strategy: Option<String>,
    call_log: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
}

#[async_trait]
impl ToolBackend for MockUnfoldableTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "Mock unfoldable tool"
    }
    async fn call(&self, arguments: serde_json::Value) -> Result<String, String> {
        self.call_log.lock().push(arguments.clone());
        if let Some(s) = arguments.get("fail") {
            if s.as_bool().unwrap_or(false) {
                return Err("Simulated child failure".to_string());
            }
        }
        Ok(format!("Executed: {}", arguments))
    }
    fn schema_json(&self) -> Option<serde_json::Value> {
        let mut s = serde_json::json!({
            "type": "object",
            "properties": {
                "item": { "type": "string" },
                "qty": { "type": "integer" }
            }
        });
        if self.unfoldable {
            s["x-ish-unfoldable"] = serde_json::Value::Bool(true);
        }
        if let Some(ref strat) = self.strategy {
            s["x-ish-unfold-strategy"] = serde_json::Value::String(strat.clone());
        }
        Some(s)
    }
}

fn make_mock_resp(content: Option<&str>, tool_calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        content: content.map(|s| s.to_string()),
        tool_calls,
        prompt_tokens: 10,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 10,
        reasoning_tokens: 0,
        total_tokens: 20,
        latency_ms: 1.0,
        provider: None,
        model: None,
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }
}

#[tokio::test]
async fn test_phase4_tool_normalization_and_parallel_unfolding() {
    let call_log = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let tool = Arc::new(MockUnfoldableTool {
        name: "process_item".to_string(),
        unfoldable: true,
        strategy: None,
        call_log: call_log.clone(),
    });

    // 1. Successful Parallel Unfolding
    let model = Arc::new(MockModel::new(vec![
        make_mock_resp(
            Some("Calling tool"),
            vec![ToolCall {
                id: "call_parent_100".to_string(),
                name: "process_item".to_string(),
                arguments: serde_json::json!({
                    "item": ["apple", "banana", "cherry"],
                    "static_arg": "const_val"
                }),
            }],
        ),
        make_mock_resp(Some("Finished processing"), vec![]),
    ]));

    let runner = CoreRunner::new(
        model,
        vec![tool.clone()],
        5,
        ArtifactBarrierConfig::default(),
    );
    let result = runner
        .run("tr_unfold_1".to_string(), None, "Start".to_string())
        .await
        .unwrap();

    assert_eq!(call_log.lock().len(), 3);
    assert_eq!(call_log.lock()[0]["item"], "apple");
    assert_eq!(call_log.lock()[1]["item"], "banana");
    assert_eq!(call_log.lock()[2]["item"], "cherry");

    // The tool response recorded in history is a composite JSON preserving all children
    let tool_msg = result.history.iter().find(|m| m.role == "tool").unwrap();
    let composite: serde_json::Value =
        serde_json::from_str(tool_msg.content.as_deref().unwrap()).unwrap();
    assert_eq!(composite["unfolded"], true);
    assert_eq!(composite["parent_call_id"], "call_parent_100");
    assert_eq!(composite["total_calls"], 3);
    assert_eq!(composite["successful_calls"], 3);
    assert_eq!(composite["failed_calls"], 0);
    assert_eq!(
        composite["results"][0]["child_call_id"],
        "call_parent_100_0"
    );
    assert_eq!(
        composite["results"][1]["child_call_id"],
        "call_parent_100_1"
    );
    assert_eq!(
        composite["results"][2]["child_call_id"],
        "call_parent_100_2"
    );

    // 2. Empty Array Boundary -> Fails closed with SchemaValidationError
    let model_empty = Arc::new(MockModel::new(vec![make_mock_resp(
        Some("Calling tool with empty array"),
        vec![ToolCall {
            id: "call_parent_empty".to_string(),
            name: "process_item".to_string(),
            arguments: serde_json::json!({
                "item": []
            }),
        }],
    )]));
    let runner_empty = CoreRunner::new(
        model_empty,
        vec![tool.clone()],
        5,
        ArtifactBarrierConfig::default(),
    );
    let err_empty = runner_empty
        .run("tr_empty".to_string(), None, "Start".to_string())
        .await
        .unwrap_err();
    assert!(err_empty.contains("SchemaValidationError"));
    assert!(err_empty.contains("Cannot unfold empty array argument"));

    // 3. Multiple Arrays without strategy -> SchemaValidationError
    let model_multi = Arc::new(MockModel::new(vec![make_mock_resp(
        Some("Calling tool with multiple arrays"),
        vec![ToolCall {
            id: "call_parent_multi".to_string(),
            name: "process_item".to_string(),
            arguments: serde_json::json!({
                "item": ["apple", "banana"],
                "qty": [10, 20]
            }),
        }],
    )]));
    let runner_multi = CoreRunner::new(
        model_multi,
        vec![tool.clone()],
        5,
        ArtifactBarrierConfig::default(),
    );
    let err_multi = runner_multi
        .run("tr_multi".to_string(), None, "Start".to_string())
        .await
        .unwrap_err();
    assert!(err_multi.contains("SchemaValidationError"));
    assert!(err_multi.contains("Multiple array arguments detected"));

    // 4. Multiple Arrays WITH "zip" strategy -> Success
    let zip_tool = Arc::new(MockUnfoldableTool {
        name: "zip_tool".to_string(),
        unfoldable: true,
        strategy: Some("zip".to_string()),
        call_log: Arc::new(parking_lot::Mutex::new(Vec::new())),
    });
    let model_zip = Arc::new(MockModel::new(vec![
        make_mock_resp(
            Some("Calling zip tool"),
            vec![ToolCall {
                id: "call_zip_1".to_string(),
                name: "zip_tool".to_string(),
                arguments: serde_json::json!({
                    "item": ["apple", "banana"],
                    "qty": [10, 20]
                }),
            }],
        ),
        make_mock_resp(Some("Done"), vec![]),
    ]));
    let runner_zip = CoreRunner::new(
        model_zip,
        vec![zip_tool.clone()],
        5,
        ArtifactBarrierConfig::default(),
    );
    let res_zip = runner_zip
        .run("tr_zip".to_string(), None, "Start".to_string())
        .await
        .unwrap();
    let zip_msg = res_zip.history.iter().find(|m| m.role == "tool").unwrap();
    let zip_comp: serde_json::Value =
        serde_json::from_str(zip_msg.content.as_deref().unwrap()).unwrap();
    assert_eq!(zip_comp["total_calls"], 2);
    assert_eq!(
        zip_tool.call_log.lock()[0],
        serde_json::json!({"item": "apple", "qty": 10})
    );
    assert_eq!(
        zip_tool.call_log.lock()[1],
        serde_json::json!({"item": "banana", "qty": 20})
    );

    // 5. Fan-Out Limit Boundary: max_unfolded_calls = 2
    let fan_out_cfg = ish_core::runner::RunnerConfig {
        max_unfolded_calls: 2,
        ..Default::default()
    };
    let model_overflow = Arc::new(MockModel::new(vec![make_mock_resp(
        Some("Overflow calls"),
        vec![ToolCall {
            id: "call_overflow_1".to_string(),
            name: "process_item".to_string(),
            arguments: serde_json::json!({
                "item": ["a", "b", "c", "d"] // 4 > 2
            }),
        }],
    )]));
    let runner_overflow = CoreRunner::with_config(
        model_overflow,
        vec![tool.clone()],
        5,
        ArtifactBarrierConfig::default(),
        fan_out_cfg,
    );
    let err_overflow = runner_overflow
        .run("tr_over".to_string(), None, "Start".to_string())
        .await
        .unwrap_err();
    assert!(err_overflow.contains("FanOutLimitExceededError"));
    assert!(err_overflow.contains("exceeds limit of 2"));

    // 6. Partial Failure: 1 child succeeds, 1 child fails -> Composite retains both!
    let model_partial = Arc::new(MockModel::new(vec![
        make_mock_resp(
            Some("Partial failure test"),
            vec![ToolCall {
                id: "call_part_1".to_string(),
                name: "process_item".to_string(),
                arguments: serde_json::json!({
                    "item": ["ok_item", "bad_item"],
                    "fail": [false, true]
                }),
            }],
        ),
        make_mock_resp(Some("Done partial"), vec![]),
    ]));
    let partial_tool = Arc::new(MockUnfoldableTool {
        name: "process_item".to_string(),
        unfoldable: true,
        strategy: Some("zip".to_string()),
        call_log: Arc::new(parking_lot::Mutex::new(Vec::new())),
    });
    let runner_partial = CoreRunner::new(
        model_partial,
        vec![partial_tool.clone()],
        5,
        ArtifactBarrierConfig::default(),
    );
    let res_partial = runner_partial
        .run("tr_partial".to_string(), None, "Start".to_string())
        .await
        .unwrap();
    let partial_msg = res_partial
        .history
        .iter()
        .find(|m| m.role == "tool")
        .unwrap();
    let partial_comp: serde_json::Value =
        serde_json::from_str(partial_msg.content.as_deref().unwrap()).unwrap();
    assert_eq!(partial_comp["successful_calls"], 1);
    assert_eq!(partial_comp["failed_calls"], 1);
    assert_eq!(partial_comp["results"][0]["status"], "success");
    assert_eq!(partial_comp["results"][1]["status"], "error");
    assert!(partial_comp["results"][1]["error"]
        .as_str()
        .unwrap()
        .contains("Simulated child failure"));
}

#[tokio::test]
async fn test_phase5_bounded_backpressure_and_safe_cancellation() {
    use ish_core::events::{
        BackpressureError, BoundedMailbox, EventOverflowPolicy, FlowControlQuota, MessageClass,
    };

    // 1. Quota bounding: max_message_bytes enforcement
    let quota = FlowControlQuota {
        max_queue_messages: 5,
        max_queue_bytes: 100,
        max_message_bytes: 30,
        max_tenant_backlog_bytes: 500,
    };
    let mailbox = BoundedMailbox::new(quota, EventOverflowPolicy::DropOldest);

    // Message larger than 30 bytes fails immediately
    let large_payload = "a".repeat(35);
    let err_large = mailbox
        .send(
            MessageClass::OrdinaryNotifications,
            "test.topic",
            &large_payload,
        )
        .unwrap_err();
    assert!(matches!(
        err_large,
        BackpressureError::MessageBytesExceeded {
            size: 35,
            limit: 30
        }
    ));

    // 2. BestEffortTelemetry: Drops oldest and emits delivery_gap event
    let s1 = mailbox
        .send(
            MessageClass::BestEffortTelemetry,
            "telemetry.cpu",
            "cpu_10%",
        )
        .unwrap();
    let _s2 = mailbox
        .send(
            MessageClass::BestEffortTelemetry,
            "telemetry.cpu",
            "cpu_20%",
        )
        .unwrap();
    let _s3 = mailbox
        .send(
            MessageClass::BestEffortTelemetry,
            "telemetry.cpu",
            "cpu_30%",
        )
        .unwrap();
    let _s4 = mailbox
        .send(
            MessageClass::BestEffortTelemetry,
            "telemetry.cpu",
            "cpu_40%",
        )
        .unwrap();
    let _s5 = mailbox
        .send(
            MessageClass::BestEffortTelemetry,
            "telemetry.cpu",
            "cpu_50%",
        )
        .unwrap();
    assert_eq!(mailbox.len(), 5);

    // 6th message drops oldest (s1) and records delivery_gap
    let s6 = mailbox
        .send(
            MessageClass::BestEffortTelemetry,
            "telemetry.cpu",
            "cpu_60%",
        )
        .unwrap();
    assert_eq!(mailbox.len(), 5);
    assert_eq!(s6, 6);

    let gaps = mailbox.drain_delivery_gaps();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].topic, "telemetry.cpu");
    assert_eq!(gaps[0].first_missing_sequence, s1);
    assert_eq!(gaps[0].last_missing_sequence, s1);
    assert_eq!(gaps[0].gap_count, 1);

    // 3. OrdinaryNotifications: Rejects on overflow
    let mailbox_reject = BoundedMailbox::new(
        FlowControlQuota {
            max_queue_messages: 2,
            max_queue_bytes: 100,
            max_message_bytes: 50,
            max_tenant_backlog_bytes: 200,
        },
        EventOverflowPolicy::Reject,
    );
    mailbox_reject
        .send(MessageClass::OrdinaryNotifications, "notif", "msg1")
        .unwrap();
    mailbox_reject
        .send(MessageClass::OrdinaryNotifications, "notif", "msg2")
        .unwrap();
    let err_notif = mailbox_reject
        .send(MessageClass::OrdinaryNotifications, "notif", "msg3")
        .unwrap_err();
    assert!(matches!(
        err_notif,
        BackpressureError::QueueFull { count: 2, .. }
    ));

    // 4. WorkflowStateTransitions: NEVER dropped silently; fails closed
    let mailbox_wf = BoundedMailbox::new(
        FlowControlQuota {
            max_queue_messages: 1,
            max_queue_bytes: 100,
            max_message_bytes: 50,
            max_tenant_backlog_bytes: 200,
        },
        EventOverflowPolicy::DropOldest, // even if policy is DropOldest, workflow transitions must not be dropped!
    );
    mailbox_wf
        .send(
            MessageClass::WorkflowStateTransitions,
            "wf.state",
            "step_1_completed",
        )
        .unwrap();
    let err_wf = mailbox_wf
        .send(
            MessageClass::WorkflowStateTransitions,
            "wf.state",
            "step_2_completed",
        )
        .unwrap_err();
    assert!(matches!(
        err_wf,
        BackpressureError::WorkflowTransitionRejected { .. }
    ));

    // 5. DurableMailboxMessages: fail closed in the in-memory mailbox.
    let mailbox_durable = BoundedMailbox::new(
        FlowControlQuota {
            max_queue_messages: 1,
            max_queue_bytes: 100,
            max_message_bytes: 50,
            max_tenant_backlog_bytes: 200,
        },
        EventOverflowPolicy::DropOldest,
    );
    let err_durable = mailbox_durable
        .send(
            MessageClass::DurableMailboxMessages,
            "agent.inbox",
            "order_submit",
        )
        .unwrap_err();
    assert!(matches!(
        err_durable,
        BackpressureError::DurablePersistenceRequired(..)
    ));
    assert_eq!(mailbox_durable.len(), 0);

    // 6. Low-Cardinality Telemetry Static Tags Invariant
    let tags = BoundedMailbox::static_telemetry_tags(MessageClass::BestEffortTelemetry, "gap");
    assert_eq!(tags[0], ("event_class", "telemetry"));
    assert_eq!(tags[1], ("status", "gap"));
    for (_k, v) in tags {
        assert!(!v.contains("secret"));
        assert!(!v.contains("tenant"));
        assert!(!v.contains("session"));
    }
}
