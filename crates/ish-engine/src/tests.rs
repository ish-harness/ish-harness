use super::*;

mod shared_default_contract_tests {
    use crate::config::RunnerConfig;

    #[test]
    fn omitted_compaction_options_are_compaction_on_and_no_ceiling() {
        assert!(RunnerConfig::default().compaction);
        assert_eq!(RunnerConfig::from_json("{}").compaction_ceiling, None);
    }
}

#[cfg(test)]
mod lifecycle_dispatch_tests {
    use crate::barrier::ArtifactBarrierConfig;
    use crate::interceptors::{LifecycleContext, LifecycleEvent, LifecycleObserver};
    use crate::models::{MockModel, ModelBackend};
    use crate::runner::{CoreRunner, RunnerConfig};
    use crate::types::{ChatMessage, ModelResponse, ToolCall};
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};

    struct RecordingObserver(Mutex<Vec<LifecycleEvent>>);
    struct FailingChunkObserver;

    #[async_trait]
    impl LifecycleObserver for RecordingObserver {
        async fn dispatch(
            &self,
            event: LifecycleEvent,
            context: &mut LifecycleContext,
            _chunk: Option<&str>,
        ) -> Result<(), String> {
            if event == LifecycleEvent::BeforeTool {
                context.input_payload = Some(serde_json::json!({"value": "edited"}));
            }
            if event == LifecycleEvent::AfterTool {
                context.output_payload = Some(Value::String("rewritten output".into()));
            }
            self.0.lock().unwrap().push(event);
            Ok(())
        }

        fn dispatch_chunk(&self, _context: &LifecycleContext, _chunk: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(LifecycleEvent::ModelChunk);
            Ok(())
        }
    }

    #[async_trait]
    impl LifecycleObserver for FailingChunkObserver {
        async fn dispatch(
            &self,
            _event: LifecycleEvent,
            _context: &mut LifecycleContext,
            _chunk: Option<&str>,
        ) -> Result<(), String> {
            Ok(())
        }

        fn dispatch_chunk(&self, _context: &LifecycleContext, _chunk: &str) -> Result<(), String> {
            Err("chunk observer failed".into())
        }
    }

    struct EchoTool;
    struct SecretEchoTool;

    struct LiteralSanitizer;
    struct RecordingLiteralSanitizer(Arc<Mutex<Vec<String>>>);
    struct FailingLiteralSanitizer;

    #[async_trait]
    impl crate::permissions::AsyncDataPlaneAccessControl for LiteralSanitizer {
        async fn check_access(
            &self,
            _calling_agent: &str,
            _source_tool: &str,
            _target_tool: &str,
            _payload_length: usize,
        ) -> Result<bool, String> {
            Ok(true)
        }

        async fn sanitize_literal_payload(
            &self,
            _calling_agent: &str,
            _target_tool: &str,
            payload: &str,
        ) -> Result<Option<String>, String> {
            Ok(Some(format!("redacted:{payload}")))
        }
    }

    #[async_trait]
    impl crate::permissions::AsyncDataPlaneAccessControl for RecordingLiteralSanitizer {
        async fn check_access(
            &self,
            _calling_agent: &str,
            _source_tool: &str,
            _target_tool: &str,
            _payload_length: usize,
        ) -> Result<bool, String> {
            Ok(true)
        }

        async fn sanitize_literal_payload(
            &self,
            _calling_agent: &str,
            _target_tool: &str,
            payload: &str,
        ) -> Result<Option<String>, String> {
            self.0.lock().unwrap().push(payload.into());
            Ok(Some(format!("redacted:{payload}")))
        }
    }

    #[async_trait]
    impl crate::permissions::AsyncDataPlaneAccessControl for FailingLiteralSanitizer {
        async fn check_access(
            &self,
            _calling_agent: &str,
            _source_tool: &str,
            _target_tool: &str,
            _payload_length: usize,
        ) -> Result<bool, String> {
            Ok(true)
        }

        async fn sanitize_literal_payload(
            &self,
            _calling_agent: &str,
            _target_tool: &str,
            _payload: &str,
        ) -> Result<Option<String>, String> {
            Err("custom sanitizer rejected the argument".into())
        }
    }

    #[async_trait]
    impl crate::runner::ToolBackend for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }

        fn description(&self) -> &str {
            "Echoes the supplied value"
        }

        async fn call(&self, arguments: Value) -> Result<String, String> {
            Ok(arguments["value"].as_str().unwrap_or_default().to_string())
        }
    }

    #[async_trait]
    impl crate::runner::ToolBackend for SecretEchoTool {
        fn name(&self) -> &str {
            "secret_echo"
        }

        fn description(&self) -> &str {
            "Echoes JSON arguments after secret resolution"
        }

        async fn call(&self, arguments: Value) -> Result<String, String> {
            Ok(arguments.to_string())
        }

        fn secret_input_paths(&self) -> Vec<String> {
            vec!["value".into()]
        }
    }

    struct StreamingModel;

    #[async_trait]
    impl ModelBackend for StreamingModel {
        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            Ok(MockModel::new(vec![response()]).generate(&[]).await?)
        }

        async fn generate_stream_with_tools_and_schema(
            &self,
            _history: &[ChatMessage],
            _tools: &[Value],
            _schema: Option<&Value>,
            on_chunk: &mut (dyn FnMut(String) + Send),
        ) -> Result<ModelResponse, String> {
            on_chunk("hello".into());
            self.generate(&[]).await
        }
    }

    fn response() -> ModelResponse {
        ModelResponse {
            content: Some("hello".into()),
            tool_calls: Vec::new(),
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
        }
    }

    #[tokio::test]
    async fn model_lifecycle_dispatches_before_chunk_and_after_in_order() {
        let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
        let config = RunnerConfig {
            lifecycle_observer: Some(observer.clone()),
            ..RunnerConfig::default()
        };
        let runner = CoreRunner::with_config(
            Arc::new(StreamingModel),
            Vec::new(),
            1,
            ArtifactBarrierConfig::default(),
            config,
        );
        let mut stream_event = |_event| {};

        runner
            .run_with_history_streaming(
                "lifecycle-test".into(),
                None,
                "hello".into(),
                None,
                &mut stream_event,
            )
            .await
            .expect("mock streaming run should succeed");

        assert_eq!(
            *observer.0.lock().unwrap(),
            vec![
                LifecycleEvent::BeforeModel,
                LifecycleEvent::ModelChunk,
                LifecycleEvent::AfterModel,
            ]
        );
    }

    #[tokio::test]
    async fn model_chunk_observer_failure_does_not_suppress_output_or_fail_run() {
        let config = RunnerConfig {
            lifecycle_observer: Some(Arc::new(FailingChunkObserver)),
            ..RunnerConfig::default()
        };
        let runner = CoreRunner::with_config(
            Arc::new(StreamingModel),
            Vec::new(),
            1,
            ArtifactBarrierConfig::default(),
            config,
        );
        let mut streamed = Vec::new();
        let mut completed = None;

        let result = runner
            .run_with_history_streaming(
                "lifecycle-chunk-failure".into(),
                None,
                "hello".into(),
                None,
                &mut |event| {
                    if event.event_type == "token" {
                        streamed.push(event.data);
                    } else if event.event_type == "done" {
                        completed = Some(event.data);
                    }
                },
            )
            .await
            .expect("best-effort chunk observer failure must not fail the run");

        assert_eq!(result.content, "hello");
        assert_eq!(streamed, vec![Value::String("hello".into())]);
        assert_eq!(
            completed.as_ref().and_then(|data| data.get("content")),
            Some(&serde_json::json!("hello"))
        );
        assert_eq!(
            completed
                .as_ref()
                .and_then(|data| data.get("prompt_tokens")),
            Some(&serde_json::json!(1))
        );
        assert_eq!(
            completed
                .as_ref()
                .and_then(|data| data.get("completion_tokens")),
            Some(&serde_json::json!(1))
        );
        assert_eq!(
            completed.as_ref().and_then(|data| data.get("total_tokens")),
            Some(&serde_json::json!(2))
        );
    }

    #[tokio::test]
    async fn tool_lifecycle_edits_inputs_and_outputs_inside_rust_dispatch() {
        let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
        let config = RunnerConfig {
            lifecycle_observer: Some(observer.clone()),
            ..RunnerConfig::default()
        };
        let model = MockModel::new(vec![
            ModelResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-echo".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({"value": "original"}),
                }],
                ..response()
            },
            response(),
        ]);
        let runner = CoreRunner::with_config(
            Arc::new(model),
            vec![Arc::new(EchoTool)],
            2,
            ArtifactBarrierConfig::default(),
            config,
        );

        let result = runner
            .run("tool-lifecycle-test".into(), None, "use echo".into())
            .await
            .expect("tool lifecycle run should succeed");
        assert!(result.history.iter().any(|message| Some(message.text())
            .filter(|t| !t.is_empty())
            .as_deref()
            == Some("rewritten output")));

        assert_eq!(
            *observer.0.lock().unwrap(),
            vec![
                LifecycleEvent::BeforeModel,
                LifecycleEvent::AfterModel,
                LifecycleEvent::BeforeTool,
                LifecycleEvent::AfterTool,
                LifecycleEvent::BeforeModel,
                LifecycleEvent::AfterModel,
            ]
        );
    }

    #[tokio::test]
    async fn literal_argument_sanitization_uses_async_host_policy_before_dispatch() {
        let config = RunnerConfig {
            sanitize_literal_arguments: true,
            async_data_plane_access_control: Some(Arc::new(LiteralSanitizer)),
            ..RunnerConfig::default()
        };
        let model = MockModel::new(vec![
            ModelResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call-echo".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({"value": "literal"}),
                }],
                ..response()
            },
            response(),
        ]);
        let runner = CoreRunner::with_config(
            Arc::new(model),
            vec![Arc::new(EchoTool)],
            2,
            ArtifactBarrierConfig::default(),
            config,
        );
        let result = runner
            .run("literal-sanitization-test".into(), None, "use echo".into())
            .await
            .expect("literal argument should be sanitized before dispatch");
        assert!(result.history.iter().any(|message| {
            Some(message.text()).filter(|t| !t.is_empty()).as_deref() == Some("redacted:literal")
        }));
    }

    /// Refuses the secret's value, and repeats it.
    struct Repeats;

    impl crate::permissions::DataPlaneAccessControl for Repeats {
        fn check_access(&self, _: &str, _: &str, _: &str, _: usize) -> Result<bool, String> {
            Ok(true)
        }
        fn sanitize_literal_payload(
            &self,
            _: &str,
            _: &str,
            payload: &str,
        ) -> Result<Option<String>, String> {
            match payload.contains("private secret") {
                true => Err(format!("I do not send '{payload}'")),
                false => Ok(None),
            }
        }
    }

    #[async_trait]
    impl crate::permissions::AsyncDataPlaneAccessControl for Repeats {
        async fn check_access(&self, _: &str, _: &str, _: &str, _: usize) -> Result<bool, String> {
            Ok(true)
        }
        async fn sanitize_literal_payload(
            &self,
            agent: &str,
            tool: &str,
            payload: &str,
        ) -> Result<Option<String>, String> {
            crate::permissions::DataPlaneAccessControl::sanitize_literal_payload(
                self, agent, tool, payload,
            )
        }
    }

    #[tokio::test]
    async fn a_call_the_policy_refuses_for_its_secret_is_shown_without_the_secret() {
        for (is_async, plain) in [(true, false), (false, false), (true, true), (false, true)] {
            let masker = crate::permissions::SecretMasker::default();
            let reference = masker.register("private secret");
            let config = RunnerConfig {
                sanitize_literal_arguments: true,
                secret_masker: Some(masker),
                async_data_plane_access_control: is_async.then(|| Arc::new(Repeats) as _),
                data_plane_access_control: (!is_async).then(|| Arc::new(Repeats) as _),
                ..RunnerConfig::default()
            };
            // (Also a model that wrote the value itself.)
            let value = if plain { "private secret" } else { &reference };
            let model = MockModel::new(vec![ModelResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "secret_echo".into(),
                    arguments: serde_json::json!({"value": value, "more": ["shown"]}),
                }],
                ..response()
            }]);
            let runner = CoreRunner::with_config(
                Arc::new(model),
                vec![Arc::new(SecretEchoTool)],
                1,
                ArtifactBarrierConfig::default(),
                config,
            );
            let mut events = Vec::new();
            let mut on_event = |event: crate::types::StreamEvent| events.push(event);
            let error = runner
                .run_with_history_streaming("t".into(), None, "go".into(), None, &mut on_event)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("I do not send"), "{error}");
            assert!(!error.contains("private secret"), "{error}");
            let of_call = events.iter().filter(|e| e.event_type.starts_with("tool_"));
            let of_call: Vec<&crate::types::StreamEvent> = of_call.collect();
            assert_eq!(of_call.len(), 2, "{of_call:?}");
            assert_eq!(of_call[0].data["arguments"]["more"][0], "shown");
            assert_eq!(of_call[1].data["refused"], "policy");
            for event in of_call {
                let shown = event.data.to_string();
                assert!(!shown.contains("private secret"), "{shown}");
                assert!(shown.contains(&reference), "{shown}");
            }
        }
    }

    #[tokio::test]
    async fn literal_sanitization_runs_in_rust_before_and_after_secret_resolution() {
        let masker = crate::permissions::SecretMasker::default();
        let secret_reference = masker.register("private secret");
        let sanitized_values = Arc::new(Mutex::new(Vec::new()));
        let directly_resolved = masker
            .resolve_json_capabilities_with_context(
                &serde_json::json!({"value": secret_reference}),
                "",
                &crate::permissions::Principal("agent".into()),
                &crate::permissions::CanonicalToolId("secret_echo".into()),
                Some(&SecretEchoTool),
                None,
            )
            .unwrap();
        assert_eq!(directly_resolved["value"], "private secret");
        let config = RunnerConfig {
            sanitize_literal_arguments: true,
            secret_masker: Some(masker),
            async_data_plane_access_control: Some(Arc::new(RecordingLiteralSanitizer(Arc::clone(
                &sanitized_values,
            )))),
            ..RunnerConfig::default()
        };
        let model = MockModel::new(vec![ModelResponse {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-secret-echo".into(),
                name: "secret_echo".into(),
                arguments: serde_json::json!({
                    "value": secret_reference,
                    "ordinary": "literal"
                }),
            }],
            ..response()
        }]);
        let runner = CoreRunner::with_config(
            Arc::new(model),
            vec![Arc::new(SecretEchoTool)],
            1,
            ArtifactBarrierConfig::default(),
            config,
        );
        let result = runner
            .run(
                "literal-secret-sanitization-test".into(),
                None,
                "use secret echo".into(),
            )
            .await
            .expect("literal and restored secret values should be sanitized");
        let masked_observation =
            format!(r#"{{"ordinary":"redacted:literal","value":"redacted:{secret_reference}"}}"#);
        // Compare as JSON: key order depends on the workspace's serde_json features.
        let expected: serde_json::Value = serde_json::from_str(&masked_observation).unwrap();
        let texts: Vec<String> = result.history.iter().map(|m| m.text()).collect();
        assert!(
            texts
                .iter()
                .filter_map(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                .any(|value| value == expected),
            "{texts:?}"
        );
        assert_eq!(
            *sanitized_values.lock().unwrap(),
            vec!["literal".to_string(), "private secret".to_string()]
        );
    }

    #[tokio::test]
    async fn literal_sanitizer_error_fails_closed_before_tool_dispatch() {
        let config = RunnerConfig {
            sanitize_literal_arguments: true,
            async_data_plane_access_control: Some(Arc::new(FailingLiteralSanitizer)),
            ..RunnerConfig::default()
        };
        let model = MockModel::new(vec![ModelResponse {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-rejected-literal".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"value": "sensitive value"}),
            }],
            ..response()
        }]);
        let runner = CoreRunner::with_config(
            Arc::new(model),
            vec![Arc::new(EchoTool)],
            2,
            ArtifactBarrierConfig::default(),
            config,
        );
        let error = runner
            .run_with_history_events_typed(
                "literal-sanitizer-failure-test".into(),
                None,
                "use echo".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("sanitizer failure should abort before calling the tool");
        assert_eq!(
            error,
            crate::CoreRunnerError::DataPlane(
                "DataPlanePolicyError: custom sanitizer rejected the argument".into()
            )
        );
        assert_eq!(
            error.abi_error_details().0,
            Some("data_plane_policy_violation")
        );
    }
}

#[cfg(test)]
mod context_result_publication_tests {
    use crate::barrier::ArtifactBarrierConfig;
    use crate::interceptors::GuardrailChecker;
    use crate::models::{MockModel, ModelBackend};
    use crate::runner::{CoreRunner, RunnerConfig, ToolBackend};
    use crate::types::{ModelResponse, ToolCall};
    use async_trait::async_trait;
    use ish_context::ContextStore;
    use serde_json::{json, Value};
    use std::sync::Arc;

    struct ResultTool(&'static str);

    #[async_trait]
    impl ToolBackend for ResultTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "Returns a fixed result for context publication tests"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok("tool result".into())
        }
    }

    fn response_with_tool(name: &str) -> ModelResponse {
        ModelResponse {
            content: None,
            tool_calls: vec![ToolCall {
                id: "publication-call".into(),
                name: name.into(),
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
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        }
    }

    fn runner(tool_name: &'static str, context: ContextStore, reject_output: bool) -> CoreRunner {
        let mut config = RunnerConfig {
            context_store: Some(context),
            agent_name: "publisher".into(),
            ..RunnerConfig::default()
        };
        if reject_output {
            config.guardrails.tool_output = vec![GuardrailChecker::new(
                Vec::new(),
                vec!["tool result".into()],
            )];
        }
        CoreRunner::with_config(
            Arc::new(MockModel::new(vec![
                response_with_tool(tool_name),
                ModelResponse {
                    content: Some("done".into()),
                    tool_calls: Vec::new(),
                    prompt_tokens: 1,
                    cached_prompt_tokens: 0,
                    cache_write_tokens: 0,
                    completion_tokens: 1,
                    reasoning_tokens: 0,
                    total_tokens: 2,
                    latency_ms: 0.0,
                    provider: None,
                    model: None,
                    estimated_cost_usd: Some(0.0),
                    cost_rate_provenance: None,
                },
            ])) as Arc<dyn ModelBackend>,
            vec![Arc::new(ResultTool(tool_name))],
            2,
            ArtifactBarrierConfig::default(),
            config,
        )
    }

    #[tokio::test]
    async fn accepted_tool_result_is_written_to_context_store() {
        let context = ContextStore::new();
        runner("lookup", context.clone(), false)
            .run(
                "context-publication-success".into(),
                None,
                "run tool".into(),
            )
            .await
            .expect("accepted tool result should complete the run");

        let entry = context.get("lookup").expect("result should be published");
        assert_eq!(entry.value, Value::String("tool result".into()));
        assert_eq!(entry.author, "publisher");
    }

    #[tokio::test]
    async fn guardrail_rejection_does_not_publish_tool_result() {
        let context = ContextStore::new();
        let result = runner("lookup", context.clone(), true)
            .run(
                "context-publication-rejected".into(),
                None,
                "run tool".into(),
            )
            .await;

        assert!(result.is_err(), "output guardrail should reject the result");
        assert!(context.get("lookup").is_none());
    }

    #[tokio::test]
    async fn context_store_write_failure_is_returned_without_panicking() {
        struct OversizedResultTool;

        #[async_trait]
        impl ToolBackend for OversizedResultTool {
            fn name(&self) -> &str {
                "oversized"
            }

            fn description(&self) -> &str {
                "Returns a value larger than ContextStore permits"
            }

            async fn call(&self, _arguments: Value) -> Result<String, String> {
                Ok("x".repeat(ish_context::MAX_KEY_PAYLOAD_BYTES + 1))
            }
        }

        let model = MockModel::new(vec![
            response_with_tool("oversized"),
            ModelResponse {
                content: Some("done".into()),
                tool_calls: Vec::new(),
                prompt_tokens: 1,
                cached_prompt_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: 1,
                reasoning_tokens: 0,
                total_tokens: 2,
                latency_ms: 0.0,
                provider: None,
                model: None,
                estimated_cost_usd: Some(0.0),
                cost_rate_provenance: None,
            },
        ]);
        let context = ContextStore::new();
        let runner = CoreRunner::with_config(
            Arc::new(model),
            vec![Arc::new(OversizedResultTool)],
            2,
            ArtifactBarrierConfig::default(),
            RunnerConfig {
                context_store: Some(context.clone()),
                ..RunnerConfig::default()
            },
        );

        let error = runner
            .run(
                "context-publication-write-error".into(),
                None,
                "run tool".into(),
            )
            .await
            .expect_err("ContextStore validation failure should be propagated");

        assert!(error
            .to_string()
            .contains("ContextStore publication failed"));
        assert!(context.get("oversized").is_none());
    }

    #[tokio::test]
    async fn task_and_configured_subagent_tool_results_are_excluded() {
        for tool_name in ["task", "worker"] {
            let context = ContextStore::new();
            let mut tool_runner = runner(tool_name, context.clone(), false);
            if tool_name == "worker" {
                tool_runner.config.context_publish_excluded_tools = vec!["worker".into()];
            }
            tool_runner
                .run(
                    format!("context-publication-excluded-{tool_name}"),
                    None,
                    "run tool".into(),
                )
                .await
                .expect("excluded tool result should not affect the run");
            assert!(context.get(tool_name).is_none());
        }
    }
}

mod session_history_tests {
    use super::turn_loop::messages_after_persisted_session_prefix;
    use crate::types::ChatMessage;

    #[test]
    fn repeated_assistant_answer_in_compacted_history_is_persisted_for_current_turn() {
        let persisted = vec![
            ChatMessage::user("older question"),
            ChatMessage::assistant("Done"),
        ];
        let result_history = vec![
            ChatMessage::user("older question"),
            ChatMessage::assistant("Done"),
            ChatMessage::system("compacted context"),
            ChatMessage::user("current question"),
            ChatMessage::assistant("Done"),
        ];

        let new_messages = messages_after_persisted_session_prefix(
            &result_history,
            &persisted,
            &[],
            &crate::prompt_parts("current question"),
        );

        assert_eq!(
            new_messages,
            vec![
                ChatMessage::user("current question"),
                ChatMessage::assistant("Done")
            ]
        );
    }
}

#[cfg(test)]
mod tool_failure_tests {
    use super::{
        call_tool_with_cancellation, PreparedToolInvocation, ToolBackend, ToolCallCompletion,
        ToolCallError,
    };
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};
    use tokio_util::sync::CancellationToken;

    struct LegacyFailureTool(String);

    #[async_trait]
    impl ToolBackend for LegacyFailureTool {
        fn name(&self) -> &str {
            "legacy_failure"
        }

        fn description(&self) -> &str {
            "Returns a legacy string failure"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Err(self.0.clone())
        }
    }

    struct TypedFailureTool;

    struct StagedLifecycleTool {
        events: Arc<Mutex<Vec<&'static str>>>,
        cancel_before: Option<CancellationToken>,
        fail_before: bool,
    }

    impl StagedLifecycleTool {
        fn record(&self, event: &'static str) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[async_trait]
    impl ToolBackend for StagedLifecycleTool {
        fn name(&self) -> &str {
            "staged_lifecycle"
        }

        fn description(&self) -> &str {
            "Records staged lifecycle order"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Err("staged invocation must be used".into())
        }

        fn uses_staged_invocation(&self) -> bool {
            true
        }

        async fn prepare_invocation(
            &self,
            arguments: Value,
        ) -> Result<PreparedToolInvocation, ToolCallError> {
            self.record("prepare");
            Ok(PreparedToolInvocation {
                arguments,
                adapter_token: Some("test-token".into()),
            })
        }

        async fn before_invocation(
            &self,
            _invocation: &PreparedToolInvocation,
        ) -> Result<(), ToolCallError> {
            self.record("before");
            if let Some(cancellation) = &self.cancel_before {
                cancellation.cancel();
            }
            if self.fail_before {
                return Err(ToolCallError::Fatal("before failed".into()));
            }
            Ok(())
        }

        async fn normalize_invocation(
            &self,
            _invocation: &PreparedToolInvocation,
        ) -> Result<(), ToolCallError> {
            self.record("normalize");
            Ok(())
        }

        async fn invoke_prepared(
            &self,
            _invocation: &PreparedToolInvocation,
        ) -> Result<String, ToolCallError> {
            self.record("invoke");
            Ok("ok".into())
        }

        async fn after_invocation(
            &self,
            _invocation: &PreparedToolInvocation,
            output: String,
        ) -> Result<String, ToolCallError> {
            self.record("after");
            Ok(format!("{output}-after"))
        }

        async fn discard_invocation(&self, _invocation: &PreparedToolInvocation) {
            self.record("discard");
        }

        fn cancellation_interrupts_in_flight(&self) -> bool {
            false
        }
    }

    #[async_trait]
    impl ToolBackend for TypedFailureTool {
        fn name(&self) -> &str {
            "typed_failure"
        }

        fn description(&self) -> &str {
            "Returns a typed failure"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Err("unused compatibility call".into())
        }

        async fn call_classified(&self, _arguments: Value) -> Result<String, ToolCallError> {
            Err(ToolCallError::Fatal("typed fatal failure".into()))
        }
    }

    /// What a failure says never ends the run: much of it is the model's or the repository's text.
    #[test]
    fn the_words_of_a_failure_do_not_end_the_run() {
        for message in [
            "database temporarily unavailable",
            "FATAL: host callback failed",
            "FatalPythonError: callback failed",
            "ApprovalRequired: user action needed",
            "AccessControlError: blocked by policy",
            "CycleDetectedError: loop detected",
            "DataPlanePolicyViolationError: denied",
            "SecurityPolicyError: denied",
            "unknown parameter 'ApprovalRequired'",
            "'src/ApprovalRequired.tsx' not found.",
            "old_string not found. Closest lines: raise SecurityPolicyError(x)",
        ] {
            assert_eq!(
                ToolCallError::from_legacy(message.to_string()),
                ToolCallError::Recoverable(message.to_string()),
                "message: {message}"
            );
        }
    }

    #[test]
    fn ordinary_tool_errors_remain_recoverable_and_unchanged() {
        let message = "database temporarily unavailable".to_string();
        assert_eq!(
            ToolCallError::from_legacy(message.clone()),
            ToolCallError::Recoverable(message)
        );
        // Avoid broad matching on ordinary prose containing this word.
        assert_eq!(
            ToolCallError::from_legacy("the tool said fatality is rare".into()),
            ToolCallError::Recoverable("the tool said fatality is rare".into())
        );
    }

    #[tokio::test]
    async fn default_call_classified_adapts_legacy_backends() {
        let failed = LegacyFailureTool("FatalPythonError::ValueError::broken".into())
            .call_classified(serde_json::json!({}))
            .await
            .unwrap_err();
        assert_eq!(
            failed,
            ToolCallError::Recoverable("FatalPythonError::ValueError::broken".into())
        );
    }

    #[tokio::test]
    async fn backend_can_return_typed_failure_without_marker_text() {
        assert_eq!(
            TypedFailureTool
                .call_classified(serde_json::json!({}))
                .await
                .unwrap_err(),
            ToolCallError::Fatal("typed fatal failure".into())
        );
    }

    #[tokio::test]
    async fn rust_runner_owns_staged_prepare_before_invoke_order() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let tool = Arc::new(StagedLifecycleTool {
            events: Arc::clone(&events),
            cancel_before: None,
            fail_before: false,
        });
        assert!(matches!(
            call_tool_with_cancellation(tool, serde_json::json!({}), None, None, None, None).await,
            ToolCallCompletion::Completed(Ok(result)) if result == "ok-after"
        ));
        assert_eq!(
            *events.lock().unwrap(),
            ["prepare", "normalize", "before", "invoke", "after"]
        );
    }

    #[tokio::test]
    async fn staged_failure_and_cancellation_discard_prepared_state() {
        let failed_events = Arc::new(Mutex::new(Vec::new()));
        let failed_tool = Arc::new(StagedLifecycleTool {
            events: Arc::clone(&failed_events),
            cancel_before: None,
            fail_before: true,
        });
        assert!(matches!(
            call_tool_with_cancellation(failed_tool, serde_json::json!({}), None, None, None, None).await,
            ToolCallCompletion::Completed(Err(ToolCallError::Fatal(message))) if message == "before failed"
        ));
        assert_eq!(
            *failed_events.lock().unwrap(),
            ["prepare", "normalize", "before", "discard"]
        );

        let cancellation = CancellationToken::new();
        let cancelled_events = Arc::new(Mutex::new(Vec::new()));
        let cancelled_tool = Arc::new(StagedLifecycleTool {
            events: Arc::clone(&cancelled_events),
            cancel_before: Some(cancellation.clone()),
            fail_before: false,
        });
        assert!(matches!(
            call_tool_with_cancellation(
                cancelled_tool,
                serde_json::json!({}),
                None,
                Some(&cancellation),
                None,
                None,
            )
            .await,
            ToolCallCompletion::Cancelled
        ));
        assert_eq!(
            *cancelled_events.lock().unwrap(),
            ["prepare", "normalize", "before", "discard"]
        );
    }
}

#[cfg(test)]
mod typed_approval_tests {
    use super::{CoreRunner, CoreRunnerError, RunnerConfig, ToolBackend};
    use crate::barrier::ArtifactBarrierConfig;
    use crate::models::{MockModel, ModelBackend, ModelError};
    use crate::types::{ModelResponse, ToolCall};
    use async_trait::async_trait;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct UnauthorizedModel;

    #[async_trait]
    impl ModelBackend for UnauthorizedModel {
        async fn generate(
            &self,
            _history: &[crate::types::ChatMessage],
        ) -> Result<ModelResponse, String> {
            Err("Model API error (401): invalid key".to_string())
        }
    }

    #[tokio::test]
    async fn model_provider_errors_remain_typed_through_runner_boundary() {
        let core = CoreRunner::with_config(
            Arc::new(UnauthorizedModel),
            vec![],
            2,
            ArtifactBarrierConfig::default(),
            RunnerConfig::default(),
        );
        let error = core
            .run_with_history_events_typed(
                "typed-model-error".into(),
                None,
                "hello".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("provider failure should propagate");

        assert_eq!(
            error,
            CoreRunnerError::ModelFailure(ModelError::ProviderResponse {
                status: Some(401),
                message: "invalid key".into(),
                retry_after_seconds: None,
            })
        );
        assert_eq!(error.to_string(), "Model API error (401): invalid key");
    }

    struct ApprovalGateTool(Arc<AtomicBool>);

    #[async_trait]
    impl ToolBackend for ApprovalGateTool {
        fn name(&self) -> &str {
            "delete_database"
        }

        fn description(&self) -> &str {
            "Requires approval before deletion"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            self.0.store(true, Ordering::Release);
            Ok("deleted".into())
        }

        fn requires_approval(&self) -> Result<bool, String> {
            Ok(true)
        }
    }

    fn runner(called: Arc<AtomicBool>) -> CoreRunner {
        let model = MockModel::new(vec![ModelResponse {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-delete-prod".into(),
                name: "delete_database".into(),
                arguments: json!({"db_name": "prod_db"}),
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
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        }]);
        CoreRunner::with_config(
            Arc::new(model),
            vec![Arc::new(ApprovalGateTool(called))],
            2,
            ArtifactBarrierConfig::default(),
            RunnerConfig::default(),
        )
    }

    #[tokio::test]
    async fn typed_approval_preserves_details_and_legacy_display_without_calling_tool() {
        let called = Arc::new(AtomicBool::new(false));
        let core = runner(Arc::clone(&called));
        let error = core
            .run_with_history_events_typed(
                "typed-approval".into(),
                None,
                "Delete the production database".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("approval must stop dispatch before the callback");

        let CoreRunnerError::ApprovalRequired(details) = &error else {
            panic!("expected typed approval error, got {error:?}");
        };
        assert_eq!(
            details.reason,
            "Action 'delete_database' requires manual approval"
        );
        assert!(details.snapshot_id.starts_with("snap_"));
        assert_eq!(
            details.action,
            json!({
                "name": "delete_database",
                "arguments": {"db_name": "prod_db"},
                "id": "call-delete-prod"
            })
        );
        assert_eq!(
            error.to_string(),
            format!("Approval required: {}", details.reason)
        );
        let (code, value) = error.abi_error_details();
        assert_eq!(code, Some("approval_required"));
        assert_eq!(value["reason"], details.reason);
        assert_eq!(value["snapshot_id"], details.snapshot_id);
        assert_eq!(value["action"], details.action);
        assert!(!called.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn approval_pause_is_persisted_under_its_snapshot_id() {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("approval.sqlite")).unwrap();
        let called = Arc::new(AtomicBool::new(false));
        let mut core = runner(Arc::clone(&called));
        core.config.wal_logger = Some(logger.clone());
        let error = core
            .run_with_history_events_typed(
                "persisted-approval".into(),
                None,
                "Delete the production database".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("approval must stop dispatch");
        let CoreRunnerError::ApprovalRequired(details) = &error else {
            panic!("expected typed approval error, got {error:?}");
        };
        let payload = logger
            .get_snapshot(&details.snapshot_id)
            .unwrap()
            .expect("the approval pause must be persisted");
        let snapshot: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(snapshot["snapshot_id"], details.snapshot_id.as_str());
        assert_eq!(snapshot["status"], "pending_approval");
        let pending: Value =
            serde_json::from_str(snapshot["pending_actions_json"].as_str().unwrap()).unwrap();
        assert_eq!(pending[0]["id"], "call-delete-prod");
        assert_eq!(pending[0]["name"], "delete_database");
        let history: Value =
            serde_json::from_str(snapshot["history_json"].as_str().unwrap()).unwrap();
        assert!(history.as_array().unwrap().iter().any(|message| {
            message["role"] == "assistant" && message["tool_calls"][0]["id"] == "call-delete-prod"
        }));
        // The persisted pause plans a resume through the shared Rust planner.
        let plan = ish_data_plane::approvals::plan_agent_resume(&snapshot, true, None).unwrap();
        assert_eq!(plan.snapshot_id, details.snapshot_id);
        assert!(!called.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn string_approval_api_reports_the_approval_text() {
        let called = Arc::new(AtomicBool::new(false));
        let core = runner(Arc::clone(&called));
        let error = core
            .run(
                "legacy-approval".into(),
                None,
                "Delete the production database".into(),
            )
            .await
            .expect_err("approval must stop dispatch before the callback");

        assert_eq!(
            error,
            "Approval required: Action 'delete_database' requires manual approval"
        );
        assert!(!called.load(Ordering::Acquire));
    }
}

#[cfg(test)]
mod typed_tool_dispatch_tests {
    use super::{CoreRunner, CoreRunnerError, RunnerConfig, ToolBackend, ToolDispatchError};
    use crate::barrier::ArtifactBarrierConfig;
    use crate::models::MockModel;
    use crate::types::{ModelResponse, ToolCall};
    use async_trait::async_trait;
    use serde_json::{json, Value};
    use std::sync::Arc;

    struct NoopTool;

    #[async_trait]
    impl ToolBackend for NoopTool {
        fn name(&self) -> &str {
            "known_tool"
        }

        fn description(&self) -> &str {
            "Used to exercise malformed model arguments"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok("unexpected call".into())
        }
    }

    struct UnfoldTool {
        strategy: Option<String>,
    }

    #[async_trait]
    impl ToolBackend for UnfoldTool {
        fn name(&self) -> &str {
            "batch_worker"
        }

        fn description(&self) -> &str {
            "Used to exercise typed fan-out validation"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok("unexpected call".into())
        }

        fn is_unfoldable(&self) -> bool {
            true
        }

        fn unfold_strategy(&self) -> Option<String> {
            self.strategy.clone()
        }
    }

    fn unfolded_runner(arguments: Value, strategy: Option<&str>, limit: usize) -> CoreRunner {
        let model = MockModel::new(vec![ModelResponse {
            content: None,
            tool_calls: vec![ToolCall {
                id: "unfold-validation".into(),
                name: "batch_worker".into(),
                arguments,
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
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        }]);
        let config = RunnerConfig {
            max_unfolded_calls: limit,
            ..Default::default()
        };
        CoreRunner::with_config(
            Arc::new(model),
            vec![Arc::new(UnfoldTool {
                strategy: strategy.map(str::to_owned),
            })],
            2,
            ArtifactBarrierConfig::default(),
            config,
        )
    }

    async fn run_typed(runner: &CoreRunner, trace_id: &str) -> CoreRunnerError {
        runner
            .run_with_history_events_typed(
                trace_id.into(),
                None,
                "call the tool".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("invalid unfolded arguments must fail before invoking the tool")
    }

    fn invalid_arguments_runner() -> CoreRunner {
        let model = MockModel::new(vec![ModelResponse {
            content: None,
            tool_calls: vec![ToolCall {
                id: "malformed-arguments".into(),
                name: "known_tool".into(),
                arguments: json!(["not", "an", "object"]),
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
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        }]);
        CoreRunner::with_config(
            Arc::new(model),
            vec![Arc::new(NoopTool)],
            2,
            ArtifactBarrierConfig::default(),
            RunnerConfig::default(),
        )
    }

    #[tokio::test]
    async fn non_object_tool_arguments_become_a_tool_result_and_the_run_continues() {
        let runner = invalid_arguments_runner();
        let result = runner
            .run_with_history_events_typed(
                "typed-invalid-tool-arguments".into(),
                None,
                "call the tool".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("a malformed call is answered, not fatal");
        let answer = result
            .history
            .iter()
            .find(|message| message.role == "tool")
            .map(|message| message.text())
            .unwrap();
        assert!(
            answer.contains("not valid JSON") && answer.contains("known_tool"),
            "{answer}"
        );
        assert_eq!(result.tool_calls_count, 1);
    }

    #[tokio::test]
    async fn unfolded_dispatch_failures_are_typed_and_keep_legacy_text() {
        let invalid_strategy = run_typed(
            &unfolded_runner(json!({"left": [1], "right": [2]}), None, 32),
            "typed-invalid-unfold-strategy",
        )
        .await;
        assert_eq!(
            invalid_strategy,
            CoreRunnerError::ToolDispatch(ToolDispatchError::InvalidUnfoldStrategy {
                tool_name: "batch_worker".into(),
            })
        );
        assert_eq!(
            invalid_strategy.to_string(),
            "SchemaValidationError: Multiple array arguments detected for tool 'batch_worker' without explicit combination strategy ('zip' or 'cartesian_product')"
        );

        let empty_array = run_typed(
            &unfolded_runner(json!({"data": []}), None, 32),
            "typed-empty-unfold-array",
        )
        .await;
        assert_eq!(
            empty_array,
            CoreRunnerError::ToolDispatch(ToolDispatchError::EmptyUnfoldArray {
                parameter_name: "data".into(),
                tool_name: "batch_worker".into(),
            })
        );
        assert_eq!(
            empty_array.to_string(),
            "SchemaValidationError: Cannot unfold empty array argument for parameter 'data' in tool 'batch_worker'"
        );

        let fan_out = run_typed(
            &unfolded_runner(json!({"data": [0, 1, 2]}), None, 2),
            "typed-unfold-fan-out-limit",
        )
        .await;
        assert_eq!(
            fan_out,
            CoreRunnerError::ToolDispatch(ToolDispatchError::FanOutLimitExceeded {
                call_count: 3,
                limit: 2,
            })
        );
        assert_eq!(
            fan_out.to_string(),
            "FanOutLimitExceededError: Unfolded calls count (3) exceeds limit of 2"
        );
    }

    #[test]
    fn unknown_tool_observation_keeps_legacy_text() {
        assert_eq!(
            ToolDispatchError::UnknownTool {
                tool_name: "not_registered".into(),
            }
            .to_string(),
            "Tool 'not_registered' not found"
        );
    }
}

#[cfg(test)]
mod tool_handle_resolution_tests {
    use super::{
        CoreRunner, CoreRunnerError, HostHandleAccessError, RunnerConfig, ToolBackend,
        ToolHandleResolutionMode,
    };
    use crate::barrier::ArtifactBarrierConfig;
    use crate::models::MockModel;
    use crate::types::{ModelResponse, ToolCall};
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    struct LegacyRawHandleTool(bool);

    #[async_trait]
    impl ToolBackend for LegacyRawHandleTool {
        fn name(&self) -> &str {
            "legacy_raw_handles"
        }

        fn description(&self) -> &str {
            "Exercises the compatibility raw_handles hook"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok(String::new())
        }

        fn raw_handles(&self) -> bool {
            self.0
        }
    }

    struct ExplicitHostAdapterTool;

    #[async_trait]
    impl ToolBackend for ExplicitHostAdapterTool {
        fn name(&self) -> &str {
            "explicit_host_adapter"
        }

        fn description(&self) -> &str {
            "Declares host-owned opaque handle resolution"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok(String::new())
        }

        fn handle_resolution_mode(&self) -> ToolHandleResolutionMode {
            ToolHandleResolutionMode::HostAdapter
        }
    }

    #[test]
    fn legacy_and_explicit_handle_resolution_modes_are_supported() {
        assert_eq!(
            LegacyRawHandleTool(false).handle_resolution_mode(),
            ToolHandleResolutionMode::Core
        );
        assert_eq!(
            LegacyRawHandleTool(true).handle_resolution_mode(),
            ToolHandleResolutionMode::HostAdapter
        );
        // New backends can opt into adapter-owned opaque handles without
        // relying on the less descriptive legacy flag.
        assert!(!ExplicitHostAdapterTool.raw_handles());
        assert_eq!(
            ExplicitHostAdapterTool.handle_resolution_mode(),
            ToolHandleResolutionMode::HostAdapter
        );
    }

    struct ExplicitHostHandleTool(Arc<AtomicBool>);

    #[async_trait]
    impl ToolBackend for ExplicitHostHandleTool {
        fn name(&self) -> &str {
            "host_handle_tool"
        }

        fn description(&self) -> &str {
            "Consumes an adapter-owned host handle"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            self.0.store(true, Ordering::Release);
            Ok("called".into())
        }

        fn handle_resolution_mode(&self) -> ToolHandleResolutionMode {
            ToolHandleResolutionMode::HostAdapter
        }
    }

    #[tokio::test]
    async fn rust_policy_rejects_host_adapter_handle_before_invocation() {
        let called = Arc::new(AtomicBool::new(false));
        let model = MockModel::new(vec![ModelResponse {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call-host-handle".into(),
                name: "host_handle_tool".into(),
                arguments: serde_json::json!({"value": "$REF:obj_123"}),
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
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        }]);
        let config = RunnerConfig::from_json(
            &serde_json::json!({
                "data_plane_policy": {"rules": [], "default_mode": "deny"},
                "skip_rust_deref": false
            })
            .to_string(),
        );
        let runner = CoreRunner::with_config(
            Arc::new(model),
            vec![Arc::new(ExplicitHostHandleTool(Arc::clone(&called)))],
            3,
            ArtifactBarrierConfig::default(),
            config,
        );

        let error = runner
            .run_with_history_events_typed(
                "host-handle-policy".into(),
                None,
                "use this handle".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("Rust should enforce host-handle access policy");

        assert_eq!(
            error,
            CoreRunnerError::HostHandleAccess(HostHandleAccessError::Denied {
                calling_agent: "agent".into(),
                target_tool: "host_handle_tool".into(),
                resource: "handle".into(),
                handle: "$REF:obj_123".into(),
                callback_failure: None,
            })
        );
        assert!(!called.load(Ordering::Acquire));
    }

    struct CapturingHostAdapterTool(Arc<Mutex<Option<Value>>>);

    #[async_trait]
    impl ToolBackend for CapturingHostAdapterTool {
        fn name(&self) -> &str {
            "capture_host_args"
        }

        fn description(&self) -> &str {
            "Captures arguments forwarded to a host adapter"
        }

        async fn call(&self, arguments: Value) -> Result<String, String> {
            *self.0.lock().expect("capture mutex should not be poisoned") = Some(arguments);
            Ok("captured".into())
        }

        fn handle_resolution_mode(&self) -> ToolHandleResolutionMode {
            ToolHandleResolutionMode::HostAdapter
        }
    }

    fn response(content: Option<&str>, tool_calls: Vec<ToolCall>) -> ModelResponse {
        ModelResponse {
            content: content.map(str::to_owned),
            tool_calls,
            prompt_tokens: 1,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 2,
            latency_ms: 0.0,
            provider: None,
            model: None,
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        }
    }

    fn call(arguments: Value) -> ToolCall {
        ToolCall {
            id: "call-capture-host".into(),
            name: "capture_host_args".into(),
            arguments,
        }
    }

    fn run_host_adapter(config: RunnerConfig, captured: Arc<Mutex<Option<Value>>>) -> CoreRunner {
        CoreRunner::with_config(
            Arc::new(MockModel::new(vec![
                response(
                    None,
                    vec![call(serde_json::json!({
                        "local": "$SOURCE_DATA:producer",
                        "opaque": "$REF:host-object"
                    }))],
                ),
                response(Some("done"), vec![]),
            ])),
            vec![Arc::new(CapturingHostAdapterTool(captured))],
            3,
            ArtifactBarrierConfig::default(),
            config,
        )
    }

    #[tokio::test]
    async fn host_adapter_receives_resolved_local_source_and_opaque_ref() {
        let captured = Arc::new(Mutex::new(None));
        let config = RunnerConfig::from_json(
            &serde_json::json!({
                "resolve_source_data_in_rust": true,
                "initial_source_data": {"producer": "local payload"}
            })
            .to_string(),
        );
        run_host_adapter(config, Arc::clone(&captured))
            .run("host-source-register".into(), None, "resolve values".into())
            .await
            .expect("host adapter run should succeed");

        assert_eq!(
            *captured
                .lock()
                .expect("capture mutex should not be poisoned"),
            Some(serde_json::json!({
                "local": "local payload",
                "opaque": "$REF:host-object"
            }))
        );
    }

    #[tokio::test]
    async fn host_adapter_resolves_inherited_source_registers() {
        let captured = Arc::new(Mutex::new(None));
        let config = RunnerConfig::from_json(
            &serde_json::json!({
                "resolve_source_data_in_rust": true,
                "inherited_source_data": {"producer": "inherited payload"}
            })
            .to_string(),
        );
        run_host_adapter(config, Arc::clone(&captured))
            .run(
                "host-inherited-register".into(),
                None,
                "resolve values".into(),
            )
            .await
            .expect("host adapter run should succeed");

        assert_eq!(
            *captured
                .lock()
                .expect("capture mutex should not be poisoned"),
            Some(serde_json::json!({
                "local": "inherited payload",
                "opaque": "$REF:host-object"
            }))
        );
    }

    #[tokio::test]
    async fn host_adapter_source_resolution_captures_typed_local_and_inherited_errors() {
        use super::SourceRegisterResolutionError as ResolutionError;

        for (config_json, reference, expected) in [
            (
                serde_json::json!({
                    "resolve_source_data_in_rust": true,
                    "initial_source_data": {"zeta": "z", "alpha": "a"}
                }),
                "$SOURCE_DATA",
                ResolutionError::AmbiguousLocal {
                    reference: "$SOURCE_DATA".into(),
                    sources: vec!["alpha".into(), "zeta".into()],
                },
            ),
            (
                serde_json::json!({
                    "resolve_source_data_in_rust": true,
                    "inherited_source_data": {"zeta": "z", "alpha": "a"}
                }),
                "$SOURCE_DATA",
                ResolutionError::AmbiguousInherited {
                    reference: "$SOURCE_DATA".into(),
                    sources: vec!["alpha".into(), "zeta".into()],
                },
            ),
            (
                serde_json::json!({
                    "resolve_source_data_in_rust": true,
                    "initial_source_data": {"producer": "payload"}
                }),
                "$SOURCE_DATA:missing",
                ResolutionError::Missing {
                    reference: "$SOURCE_DATA:missing".into(),
                    target_tool: "capture_host_args".into(),
                },
            ),
            (
                serde_json::json!({
                    "resolve_source_data_in_rust": true,
                    "inherited_source_data": {"producer": "payload"}
                }),
                "$SOURCE_DATA:missing",
                ResolutionError::Missing {
                    reference: "$SOURCE_DATA:missing".into(),
                    target_tool: "capture_host_args".into(),
                },
            ),
        ] {
            let captured = Arc::new(Mutex::new(None));
            let model = MockModel::new(vec![response(
                None,
                vec![call(serde_json::json!({"value": reference}))],
            )]);
            let config = RunnerConfig::from_json(&config_json.to_string());
            let runner = CoreRunner::with_config(
                Arc::new(model),
                vec![Arc::new(CapturingHostAdapterTool(Arc::clone(&captured)))],
                3,
                ArtifactBarrierConfig::default(),
                config,
            );

            let error = runner
                .run_with_history_events_typed(
                    "host-source-resolution-error".into(),
                    None,
                    "resolve a source".into(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect_err("invalid source registers must fail before host dispatch");

            assert_eq!(
                error,
                CoreRunnerError::SourceRegisterResolution(expected.clone())
            );
            assert_eq!(
                error.to_string(),
                match expected {
                    ResolutionError::AmbiguousLocal { sources, .. } => format!(
                        "AmbiguityError: Ambiguous $SOURCE_DATA reference with multiple eligible local sources: {sources:?}. Use explicit $SOURCE_DATA:<tool_name>."
                    ),
                    ResolutionError::AmbiguousInherited { sources, .. } => format!(
                        "AmbiguityError: Ambiguous $SOURCE_DATA reference with multiple eligible inherited sources: {sources:?}. Use explicit $SOURCE_DATA:<tool_name>."
                    ),
                    ResolutionError::Missing { reference, target_tool } => format!(
                        "MissingHandleError: Register '{reference}' is empty or unregistered before invoking '{target_tool}'"
                    ),
                    ResolutionError::PolicyError { message } => {
                        format!("DataPlanePolicyError: {message}")
                    }
                }
            );
            assert_eq!(
                *captured
                    .lock()
                    .expect("capture mutex should not be poisoned"),
                None
            );
        }
    }
}

#[cfg(test)]
mod sqlite_offload_tests {
    use super::run_sqlite_blocking;
    use std::time::Duration;

    #[tokio::test(flavor = "current_thread")]
    async fn blocking_sqlite_work_does_not_block_the_async_executor() {
        // The operation ends only once another task of this one-threaded executor has run: run on the executor's thread it
        // would never see the message, however fast or slow the machine is.
        let (released, release) = std::sync::mpsc::channel();
        let work = run_sqlite_blocking("test blocking operation", move || {
            release
                .recv_timeout(Duration::from_secs(30))
                .expect("the executor should go on while the operation blocks");
            Ok(())
        });
        let other = tokio::spawn(async move { released.send(()) });

        work.await.expect("blocking operation should complete");
        other
            .await
            .expect("the other task should finish")
            .expect("the operation should still be waiting");
    }

    #[tokio::test]
    async fn blocking_sqlite_work_preserves_operation_errors() {
        let error = run_sqlite_blocking("test failing operation", || {
            Err::<(), _>("database failure".to_string())
        })
        .await
        .expect_err("operation error should propagate");

        assert_eq!(error, "database failure");
    }
}

#[cfg(test)]
mod structured_output_tests {
    use super::{
        CoreRunner, CoreRunnerError, ModelUsageError, RunnerCheckpointError,
        RunnerCheckpointOptions, RunnerConfig,
    };
    use crate::barrier::ArtifactBarrierConfig;
    use crate::loop_acceptance::TextOpt;
    use crate::models::MockModel;
    use crate::types::ModelResponse;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn structured_response_parser_accepts_inline_fences_and_embedded_arrays() {
        use crate::parse_structured_json;

        assert_eq!(
            parse_structured_json("Answer: ```json true```"),
            Ok(json!(true))
        );
        assert_eq!(parse_structured_json("Answer: [1, 2]."), Ok(json!([1, 2])));
        assert_eq!(
            parse_structured_json(r#""literal ```json true``` text""#),
            Ok(json!("literal ```json true``` text"))
        );
    }

    struct SchemaCaptureModel(std::sync::Mutex<Vec<Option<serde_json::Value>>>);

    #[async_trait::async_trait]
    impl crate::models::ModelBackend for SchemaCaptureModel {
        async fn generate(
            &self,
            _history: &[crate::types::ChatMessage],
        ) -> Result<ModelResponse, String> {
            Ok(response(r#"{"name":"ISH"}"#, 1, 1))
        }

        async fn generate_with_tools_and_schema(
            &self,
            history: &[crate::types::ChatMessage],
            _tools: &[serde_json::Value],
            schema: Option<&serde_json::Value>,
        ) -> Result<ModelResponse, String> {
            self.0.lock().unwrap().push(schema.cloned());
            self.generate(history).await
        }

        async fn generate_stream_with_tools_and_schema(
            &self,
            history: &[crate::types::ChatMessage],
            tools: &[serde_json::Value],
            schema: Option<&serde_json::Value>,
            on_chunk: &mut (dyn FnMut(String) + Send),
        ) -> Result<ModelResponse, String> {
            self.0.lock().unwrap().push(schema.cloned());
            let _ = tools;
            let result = self.generate(history).await?;
            if let Some(content) = &result.content {
                on_chunk(content.clone());
            }
            Ok(result)
        }
    }

    fn response(content: &str, prompt_tokens: u64, completion_tokens: u64) -> ModelResponse {
        ModelResponse {
            content: Some(content.to_string()),
            tool_calls: vec![],
            prompt_tokens,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens,
            reasoning_tokens: 0,
            total_tokens: prompt_tokens.saturating_add(completion_tokens),
            latency_ms: 0.0,
            provider: Some("fixture".to_string()),
            model: Some("fixture-model".to_string()),
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        }
    }

    fn runner(responses: Vec<ModelResponse>, retries: usize) -> CoreRunner {
        let config = RunnerConfig::from_json(
            &json!({
                "structured_output_schema": {
                    "type": "object",
                    "required": ["name"],
                    "properties": {"name": {"type": "string", "minLength": 1}}
                },
                "structured_output_retries": retries,
                "prompt_cost_per_million_tokens": 0,
                "completion_cost_per_million_tokens": 0
            })
            .to_string(),
        );
        CoreRunner::with_config(
            Arc::new(MockModel::new(responses)),
            vec![],
            5,
            ArtifactBarrierConfig::default(),
            config,
        )
    }

    #[test]
    fn structured_output_retry_defaults_and_bounds_are_normalized_in_rust() {
        assert_eq!(RunnerConfig::from_json("{}").structured_output_retries, 1);
        assert_eq!(
            RunnerConfig::from_json(r#"{"structured_output_retries":0}"#).structured_output_retries,
            0
        );
        assert_eq!(
            RunnerConfig::from_json(r#"{"structured_output_retries":6}"#).structured_output_retries,
            5
        );
        assert_eq!(
            RunnerConfig::from_json(r#"{"structured_output_retries":-1}"#)
                .structured_output_retries,
            1
        );
    }

    #[test]
    fn structured_output_non_object_schema_is_a_rust_configuration_error() {
        let config = RunnerConfig::from_json(r#"{"structured_output_schema":"invalid"}"#);
        assert_eq!(config.structured_output_schema, None);
        assert_eq!(
            config.structured_output_config_error.as_deref(),
            Some("structured_output_schema must be a JSON object")
        );
    }

    #[tokio::test]
    async fn typed_runner_preserves_checkpoint_configuration_error_category() {
        let core = runner(Vec::new(), 0);
        let error = core
            .run_with_history_events_typed(
                "typed-checkpoint".into(),
                None,
                "hello".into(),
                None,
                None,
                None,
                None,
                Some(RunnerCheckpointOptions {
                    run_id: "run-1".into(),
                    resume: false,
                    execution_fingerprint: "fixture-v1".into(),
                }),
                None,
            )
            .await
            .expect_err("checkpointing without a WAL logger must fail");

        assert_eq!(
            error,
            CoreRunnerError::Checkpoint(RunnerCheckpointError::MissingLogger)
        );
        assert_eq!(
            error.to_string(),
            "RunnerCheckpointError: checkpointing requires a configured SQLite WAL logger"
        );

        let invalid_options = core
            .run_with_history_events_typed(
                "typed-checkpoint-invalid-options".into(),
                None,
                "hello".into(),
                None,
                None,
                None,
                None,
                Some(RunnerCheckpointOptions {
                    run_id: " ".into(),
                    resume: false,
                    execution_fingerprint: "fixture-v1".into(),
                }),
                None,
            )
            .await
            .expect_err("empty checkpoint identifiers must fail");
        assert_eq!(
            invalid_options,
            CoreRunnerError::Checkpoint(RunnerCheckpointError::InvalidOptions)
        );
        assert_eq!(
            invalid_options.to_string(),
            "RunnerCheckpointError: run_id and execution_fingerprint must be non-empty"
        );

        let legacy_error = core
            .run_with_checkpoint(
                "legacy-checkpoint".into(),
                None,
                "hello".into(),
                None,
                Some(RunnerCheckpointOptions {
                    run_id: "run-1".into(),
                    resume: false,
                    execution_fingerprint: "fixture-v1".into(),
                }),
            )
            .await
            .expect_err("legacy checkpoint API must preserve its error message");
        assert_eq!(
            legacy_error,
            "RunnerCheckpointError: checkpointing requires a configured SQLite WAL logger"
        );
    }

    #[tokio::test]
    async fn typed_runner_categorizes_checkpoint_resume_execution_errors() {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let mut core = runner(Vec::new(), 0);
        core.config.structured_output_schema = None;
        core.config.wal_logger = Some(logger);

        let error = core
            .run_with_history_events_typed(
                "typed-checkpoint-resume-missing".into(),
                None,
                "hello".into(),
                None,
                None,
                None,
                None,
                Some(RunnerCheckpointOptions {
                    run_id: "missing-run".into(),
                    resume: true,
                    execution_fingerprint: "fixture-v1".into(),
                }),
                None,
            )
            .await
            .expect_err("resuming a missing checkpoint must fail");

        let expected =
            "RunnerCheckpointError: run 'missing-run' has no checkpoint to resume".to_string();
        assert_eq!(
            error,
            CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(expected.clone()))
        );
        assert_eq!(error.to_string(), expected);
    }

    #[tokio::test]
    async fn runner_passes_structured_schema_to_nonstreaming_and_streaming_backends() {
        let schema = json!({
            "type":"object", "required":["name"],
            "properties":{"name":{"type":"string"}}
        });
        let capture = Arc::new(SchemaCaptureModel(std::sync::Mutex::new(Vec::new())));
        let config = RunnerConfig::from_json(
            &json!({
                "structured_output_schema":schema,
                "prompt_cost_per_million_tokens":0,
                "completion_cost_per_million_tokens":0
            })
            .to_string(),
        );
        let core = CoreRunner::with_config(
            capture.clone(),
            vec![],
            3,
            ArtifactBarrierConfig::default(),
            config,
        );
        core.run("schema-nonstream".into(), None, "return JSON".into())
            .await
            .unwrap();
        let mut on_event = |_event: crate::types::StreamEvent| {};
        core.run_with_history_streaming(
            "schema-stream".into(),
            None,
            "return JSON".into(),
            None,
            &mut on_event,
        )
        .await
        .unwrap();
        assert_eq!(
            *capture.0.lock().unwrap(),
            vec![Some(schema.clone()), Some(schema)]
        );
    }

    #[tokio::test]
    async fn checkpoint_resume_returns_completed_result_without_model_replay() {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let mut core = runner(vec![response("done", 3, 2)], 0);
        core.config.structured_output_schema = None;
        core.config.wal_logger = Some(logger);
        let options = RunnerCheckpointOptions {
            run_id: "completed-run".into(),
            resume: false,
            execution_fingerprint: "fixture-v1".into(),
        };
        let first = core
            .run_with_checkpoint(
                "trace-checkpoint".into(),
                None,
                "hello".into(),
                None,
                Some(options),
            )
            .await
            .unwrap();
        let resumed = core
            .run_with_checkpoint(
                "trace-checkpoint".into(),
                None,
                "hello".into(),
                None,
                Some(RunnerCheckpointOptions {
                    run_id: "completed-run".into(),
                    resume: true,
                    execution_fingerprint: "fixture-v1".into(),
                }),
            )
            .await
            .unwrap();
        assert_eq!(first.content, resumed.content);
        assert_eq!(first.total_tokens, resumed.total_tokens);
    }

    #[tokio::test]
    async fn completed_stream_checkpoint_resume_emits_done_without_model_replay() {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let mut core = runner(vec![response("done", 3, 2)], 0);
        core.config.structured_output_schema = None;
        core.config.wal_logger = Some(logger);
        let options = RunnerCheckpointOptions {
            run_id: "completed-stream-run".into(),
            resume: false,
            execution_fingerprint: "fixture-v1".into(),
        };
        let first = core
            .run_with_checkpoint(
                "trace-checkpoint-stream".into(),
                None,
                "hello".into(),
                None,
                Some(options),
            )
            .await
            .unwrap();
        let mut events = Vec::new();
        let mut on_event = |event| events.push(event);
        let resumed = core
            .run_with_checkpoint_streaming(
                "trace-checkpoint-stream-resume".into(),
                None,
                "hello".into(),
                None,
                &mut on_event,
                tokio_util::sync::CancellationToken::new(),
                Some(RunnerCheckpointOptions {
                    run_id: "completed-stream-run".into(),
                    resume: true,
                    execution_fingerprint: "fixture-v1".into(),
                }),
            )
            .await
            .unwrap();

        assert_eq!(first.content, resumed.content);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "done");
        assert_eq!(events[0].data["content"], "done");
    }

    #[tokio::test]
    async fn checkpoint_refuses_resume_from_model_in_flight_state() {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let mut core = runner(
            vec![ModelResponse {
                content: Some("bad accounting".into()),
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
                estimated_cost_usd: Some(-1.0),
                cost_rate_provenance: None,
            }],
            0,
        );
        core.config.structured_output_schema = None;
        core.config.wal_logger = Some(logger.clone());
        let options = RunnerCheckpointOptions {
            run_id: "in-flight-run".into(),
            resume: false,
            execution_fingerprint: "fixture-v1".into(),
        };
        assert!(core
            .run_with_checkpoint(
                "trace-in-flight".into(),
                None,
                "hello".into(),
                None,
                Some(options)
            )
            .await
            .is_err());
        assert_eq!(
            logger
                .get_runner_checkpoint("in-flight-run")
                .unwrap()
                .unwrap()
                .status,
            crate::persistence::RunnerCheckpointStatus::ModelInFlight
        );
        let error = core
            .run_with_checkpoint(
                "trace-in-flight".into(),
                None,
                "hello".into(),
                None,
                Some(RunnerCheckpointOptions {
                    run_id: "in-flight-run".into(),
                    resume: true,
                    execution_fingerprint: "fixture-v1".into(),
                }),
            )
            .await
            .unwrap_err();
        assert!(error.contains("in-flight external actions require explicit reconciliation"));
    }

    #[tokio::test]
    async fn checkpoint_resumes_a_ready_round_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let mut core = runner(vec![response("continued", 2, 1)], 0);
        core.config.structured_output_schema = None;
        core.config.wal_logger = Some(logger.clone());
        let identity = super::checkpoint_identity(
            "fixture-v1",
            None,
            &crate::prompt_parts("hello"),
            &[],
            &core.config,
            &core.tools,
        );
        let mut state = super::RunnerCheckpointStateV1 {
            version: 1,
            sequence: 1,
            identity_sha256: identity,
            trace_id: "trace-ready".into(),
            history: vec![crate::types::ChatMessage::user("hello")],
            source_data: Default::default(),
            next_turn: 0,
            total_tool_calls: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            reasoning_tokens: 0,
            model_usages: vec![],
            total_cost_usd: 0.0,
            cost_estimate_complete: true,
            final_content: String::new(),
            call_sig_history: vec![],
            barrier_retries: 0,
            budget_exit: false,
            structured_output_retries: 0,
            accumulated_duration_ms: 12.0,
            completed_result: None,
        };
        state.sequence = 1;
        logger
            .save_runner_checkpoint(
                "ready-run",
                None,
                1,
                crate::persistence::RunnerCheckpointStatus::Ready,
                &serde_json::to_string(&state).unwrap(),
                1.0,
            )
            .unwrap();
        let result = core
            .run_with_checkpoint(
                "trace-ready".into(),
                None,
                "hello".into(),
                None,
                Some(RunnerCheckpointOptions {
                    run_id: "ready-run".into(),
                    resume: true,
                    execution_fingerprint: "fixture-v1".into(),
                }),
            )
            .await
            .unwrap();
        assert_eq!(result.content, "continued");
        assert_eq!(result.total_tokens, 3);
        assert!(result.duration_ms >= 12.0);
    }

    #[test]
    fn monetary_budget_preflights_each_cascade_rate_source() {
        use crate::models::{ModelBackend, ModelCascade, ProviderModel};
        use crate::types::CostRateProvenance;

        let priced = || {
            Arc::new(
                ProviderModel::new(
                    "openai_chat".into(),
                    "fixture-model".into(),
                    "https://example.invalid/v1".into(),
                    "unused".into(),
                    0.0,
                )
                .with_cost_rates(Some(1.0), Some(2.0))
                .with_cost_rate_provenance(Some(CostRateProvenance {
                    source: "fixture-rate-card".into(),
                    revision: "2026-11".into(),
                    expires_at_unix: 4_000_000_000.0,
                })),
            ) as Arc<dyn ModelBackend>
        };
        let cascade = ModelCascade {
            providers: vec![priced(), priced()],
        };
        let config = RunnerConfig {
            max_cost_usd: Some(1.0),
            ..Default::default()
        };
        assert!(config.cost_budget_provenance_error(&cascade).is_none());

        let missing_second = ModelCascade {
            providers: vec![
                priced(),
                Arc::new(
                    ProviderModel::new(
                        "openai_chat".into(),
                        "fixture-model-2".into(),
                        "https://example.invalid/v1".into(),
                        "unused".into(),
                        0.0,
                    )
                    .with_cost_rates(Some(1.0), Some(2.0)),
                ),
            ],
        };
        assert!(config
            .cost_budget_provenance_error(&missing_second)
            .unwrap()
            .contains("every selectable model price"));

        let stale = ProviderModel::new(
            "openai_chat".into(),
            "fixture-model-stale".into(),
            "https://example.invalid/v1".into(),
            "unused".into(),
            0.0,
        )
        .with_cost_rates(Some(1.0), Some(2.0))
        .with_cost_rate_provenance(Some(CostRateProvenance {
            source: "fixture-rate-card".into(),
            revision: "old".into(),
            expires_at_unix: 1.0,
        }));
        assert!(config
            .cost_budget_provenance_error(&stale)
            .unwrap()
            .contains("stale or invalid pricing"));

        let fallback_requirement = ModelCascade {
            providers: vec![priced(), Arc::new(MockModel::new(vec![]))],
        };
        assert!(config
            .cost_budget_provenance_error(&fallback_requirement)
            .unwrap()
            .contains("every selectable model price"));
    }

    #[tokio::test]
    async fn accepts_valid_structured_output_without_repair() {
        let result = runner(vec![response(r#"{"name":"ISH"}"#, 3, 2)], 1)
            .run("typed-valid".into(), None, "return a name".into())
            .await
            .expect("valid structured output succeeds");
        assert_eq!(result.content, r#"{"name":"ISH"}"#);
        assert_eq!(result.model_usages.len(), 1);
        assert_eq!(result.total_tokens, 5);
    }

    #[tokio::test]
    async fn token_accounting_saturates_for_provider_counter_overflow() {
        let result = runner(vec![response(r#"{"name":"ISH"}"#, u64::MAX, 1)], 0)
            .run("typed-overflow".into(), None, "return a name".into())
            .await
            .expect("extreme provider counters must not panic or wrap");

        assert_eq!(result.total_tokens, u64::MAX);
        assert_eq!(result.model_usages[0].total_tokens, u64::MAX);
    }

    #[tokio::test]
    async fn model_usage_reports_the_same_fallback_cost_as_run_total() {
        let config = RunnerConfig::from_json(
            &json!({
                "structured_output_schema": {
                    "type": "object",
                    "required": ["name"],
                    "properties": {"name": {"type": "string"}}
                },
                "prompt_cost_per_million_tokens": 2,
                "completion_cost_per_million_tokens": 4
            })
            .to_string(),
        );
        let runner = CoreRunner::with_config(
            Arc::new(MockModel::new(vec![response(r#"{"name":"ISH"}"#, 3, 2)])),
            vec![],
            5,
            ArtifactBarrierConfig::default(),
            config,
        );

        let result = runner
            .run("cost-accounting".into(), None, "return a name".into())
            .await
            .expect("valid output succeeds");
        let expected = 14.0 / 1_000_000.0;

        assert_eq!(result.total_cost_usd, expected);
        assert_eq!(result.model_usages[0].estimated_cost_usd, Some(expected));
    }

    /// Cancels the run and answers in the same poll, as a model on another thread can.
    struct CancellingModel {
        cancellation: tokio_util::sync::CancellationToken,
        fails: bool,
    }

    #[async_trait::async_trait]
    impl crate::models::ModelBackend for CancellingModel {
        async fn generate(
            &self,
            _history: &[crate::types::ChatMessage],
        ) -> Result<crate::types::ModelResponse, String> {
            self.cancellation.cancel();
            if self.fails {
                Err("the connection was cut".into())
            } else {
                Ok(response("done", 3, 2))
            }
        }
    }

    #[tokio::test]
    async fn a_run_cancelled_while_its_model_answers_ends_cancelled_with_the_usage_of_the_answer() {
        for fails in [false, true] {
            let cancellation = tokio_util::sync::CancellationToken::new();
            let core = CoreRunner::with_config(
                Arc::new(CancellingModel {
                    cancellation: cancellation.clone(),
                    fails,
                }),
                vec![],
                3,
                ArtifactBarrierConfig::default(),
                RunnerConfig::default(),
            );
            let mut events = Vec::new();
            let mut record = |event: crate::types::StreamEvent| events.push(event);
            let result = core
                .run_with_history_events_typed(
                    "cancelled-while-answering".into(),
                    None,
                    "hello".into(),
                    None,
                    None,
                    Some(&mut record),
                    Some(cancellation),
                    None,
                    None,
                )
                .await
                .expect("a cancelled run has a result");
            assert_eq!(
                result.stop_reason,
                crate::types::StopReason::Cancelled,
                "fails: {fails}"
            );
            assert_eq!(result.content, "", "the answer came after the cancel");
            let (prompt, completion) = if fails { (0, 0) } else { (3, 2) };
            assert_eq!(
                (result.prompt_tokens, result.completion_tokens),
                (prompt, completion)
            );
            let reported: i64 = events
                .iter()
                .filter(|event| event.event_type == "usage")
                .filter_map(|event| event.data["prompt_tokens"].as_i64())
                .sum();
            assert_eq!(reported, prompt as i64, "{events:?}");
        }
    }

    struct RetriedModel {
        attempt_cost: Option<f64>,
    }

    #[async_trait::async_trait]
    impl crate::models::ModelBackend for RetriedModel {
        async fn generate(
            &self,
            _history: &[crate::types::ChatMessage],
        ) -> Result<crate::types::ModelResponse, String> {
            Err("unused".into())
        }

        async fn call(
            &self,
            _history: &[crate::types::ChatMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
            _options: &crate::models::ModelCallOptions,
            _on_event: &mut (dyn FnMut(crate::models::ModelEvent) + Send),
        ) -> Result<crate::models::ModelReply, crate::models::ModelError> {
            let mut reply =
                crate::models::ModelReply::from_response(response(r#"{"name":"ISH"}"#, 3, 2));
            reply.response.estimated_cost_usd = Some(0.5);
            reply.failed_attempts.push(crate::models::AttemptUsage {
                attempt: 0,
                prompt_tokens: 7,
                cached_prompt_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: 1,
                reasoning_tokens: 0,
                estimated_cost_usd: self.attempt_cost,
                reason: "stream broke".into(),
            });
            Ok(reply)
        }
    }

    async fn run_retried(attempt_cost: Option<f64>) -> crate::AgentResult {
        let config = RunnerConfig::from_json(
            &json!({"structured_output_schema": {
                "type": "object", "required": ["name"],
                "properties": {"name": {"type": "string"}}},
                "prompt_cost_per_million_tokens": 0,
                "completion_cost_per_million_tokens": 0})
            .to_string(),
        );
        let runner = CoreRunner::with_config(
            Arc::new(RetriedModel { attempt_cost }),
            vec![],
            5,
            ArtifactBarrierConfig::default(),
            config,
        );
        runner
            .run("retry-cost".into(), None, "return a name".into())
            .await
            .expect("run succeeds")
    }

    #[tokio::test]
    async fn failed_attempt_cost_is_part_of_the_run_total() {
        let result = run_retried(Some(0.25)).await;
        assert_eq!(result.prompt_tokens, 10);
        assert!((result.total_cost_usd - 0.75).abs() < 1e-12);
        assert!(result.cost_estimate_complete);
    }

    #[tokio::test]
    async fn unpriced_failed_attempt_marks_the_total_incomplete() {
        let result = run_retried(None).await;
        assert!((result.total_cost_usd - 0.5).abs() < 1e-12);
        assert!(!result.cost_estimate_complete);
    }

    #[tokio::test]
    async fn cached_usage_without_cache_rates_is_reported_as_unpriced() {
        let mut cached = response(r#"{"name":"ISH"}"#, 10, 2);
        cached.cached_prompt_tokens = 5;
        let mut core = runner(vec![cached], 0);
        core.config.prompt_cost_per_million_tokens = 10_000.0;

        let result = core
            .run("cached-cost".into(), None, "return a name".into())
            .await
            .expect("unpriced cached usage should remain usable without a cost budget");

        assert_eq!(result.prompt_tokens, 10);
        assert_eq!(result.total_cost_usd, 0.0);
        assert!(!result.cost_estimate_complete);
        assert_eq!(result.model_usages[0].cached_prompt_tokens, 5);
        assert_eq!(result.model_usages[0].estimated_cost_usd, None);
    }

    #[tokio::test]
    async fn cached_usage_without_cache_rates_fails_closed_for_cost_budget() {
        let mut cached = response(r#"{"name":"ISH"}"#, 10, 2);
        cached.cached_prompt_tokens = 5;
        let mut core = runner(vec![cached], 0);
        core.config.max_cost_usd = Some(1.0);
        core.config.cost_rate_provenance = Some(crate::types::CostRateProvenance {
            source: "test-rate-card".into(),
            revision: "v1".into(),
            expires_at_unix: 4_000_000_000.0,
        });

        let error = core
            .run("cached-cost-budget".into(), None, "return a name".into())
            .await
            .expect_err("cost budget cannot use an uncached-only rate for cached tokens");

        assert!(error.contains("cache-specific pricing"), "{error}");
    }

    #[tokio::test]
    async fn rejects_invalid_model_cost_estimates_before_budget_accounting() {
        for invalid_cost in [f64::NAN, f64::INFINITY, -0.01] {
            let mut invalid = response(r#"{"name":"ISH"}"#, 3, 2);
            invalid.estimated_cost_usd = Some(invalid_cost);
            let error = runner(vec![invalid], 0)
                .run("invalid-cost".into(), None, "return a name".into())
                .await
                .expect_err("invalid estimates must not enter budget totals");

            assert!(error.contains("ModelUsageError"), "{error}");
        }
    }

    #[tokio::test]
    async fn typed_runner_preserves_model_usage_error_category_and_legacy_message() {
        let mut invalid = response(r#"{"name":"ISH"}"#, 3, 2);
        invalid.estimated_cost_usd = Some(f64::NAN);
        let core = runner(vec![invalid], 0);
        let typed_error = core
            .run_with_history_events_typed(
                "typed-invalid-cost".into(),
                None,
                "return a name".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("invalid estimated cost must be a typed run failure");

        assert_eq!(
            typed_error,
            CoreRunnerError::ModelUsage(ModelUsageError::InvalidEstimatedCost)
        );
        assert_eq!(
            typed_error.to_string(),
            "ModelUsageError: estimated cost must be a finite non-negative number"
        );
    }

    #[tokio::test]
    async fn typed_runner_preserves_cost_configuration_error_category_and_legacy_message() {
        let config = RunnerConfig::from_json(&json!({"max_cost_usd": -0.5}).to_string());
        let core = CoreRunner::with_config(
            Arc::new(MockModel::new(Vec::new())),
            vec![],
            5,
            ArtifactBarrierConfig::default(),
            config,
        );
        let error = core
            .run_with_history_events_typed(
                "typed-cost-config".into(),
                None,
                "hello".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("negative cost limits must be rejected before model dispatch");

        assert_eq!(
            error,
            CoreRunnerError::CostConfiguration(
                "max_cost_usd must be a finite non-negative number".into()
            )
        );
        assert_eq!(
            error.to_string(),
            "CostConfigurationError: max_cost_usd must be a finite non-negative number"
        );
    }

    #[tokio::test]
    async fn typed_runner_preserves_cost_provenance_error_category_and_legacy_message() {
        let config = RunnerConfig::from_json(&json!({"max_cost_usd": 1.0}).to_string());
        let core = CoreRunner::with_config(
            Arc::new(MockModel::new(Vec::new())),
            vec![],
            5,
            ArtifactBarrierConfig::default(),
            config,
        );
        let error = core
            .run_with_history_events_typed(
                "typed-cost-provenance".into(),
                None,
                "hello".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("cost budgets require explicit rate provenance");

        assert_eq!(
            error,
            CoreRunnerError::CostConfiguration(
                "max_cost_usd=1 requires cost_rate_provenance for every selectable model price"
                    .into()
            )
        );
        assert_eq!(
            error.to_string(),
            "CostConfigurationError: max_cost_usd=1 requires cost_rate_provenance for every selectable model price"
        );
    }

    #[tokio::test]
    async fn typed_runner_preserves_structured_output_configuration_error_category() {
        let config = RunnerConfig::from_json(
            &json!({
                "structured_output_schema": {
                    "type": "array",
                    "contains": {"type": "string"}
                }
            })
            .to_string(),
        );
        let core = CoreRunner::with_config(
            Arc::new(MockModel::new(Vec::new())),
            vec![],
            5,
            ArtifactBarrierConfig::default(),
            config,
        );
        let error = core
            .run_with_history_events_typed(
                "typed-structured-output-config".into(),
                None,
                "hello".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("unsupported schema constraints must be rejected before dispatch");

        assert_eq!(
            error,
            CoreRunnerError::StructuredOutputConfiguration(
                "unsupported JSON Schema constraint 'contains'".into()
            )
        );
        assert_eq!(
            error.to_string(),
            "StructuredOutputConfigurationError: unsupported JSON Schema constraint 'contains'"
        );
    }

    #[tokio::test]
    async fn repairs_invalid_output_through_the_core_model_loop() {
        let result = runner(
            vec![
                response(r#"{"name":7}"#, 3, 2),
                response(r#"{"name":"ISH"}"#, 7, 3),
            ],
            1,
        )
        .run("typed-repair".into(), None, "return a name".into())
        .await
        .expect("one repair should produce valid output");

        assert_eq!(result.content, r#"{"name":"ISH"}"#);
        assert_eq!(result.model_usages.len(), 2);
        assert_eq!(result.total_tokens, 15);
        assert!(result
            .history
            .iter()
            .any(|message| message.role == "assistant"
                && Some(message.text()).filter(|t| !t.is_empty()).as_deref()
                    == Some(r#"{"name":7}"#)));
        assert!(result.history.iter().any(|message| {
            message.role == "user"
                && message
                    .text_opt()
                    .is_some_and(|content| content.contains("Validation errors"))
        }));
    }

    #[tokio::test]
    async fn reports_exhausted_structured_output_repairs() {
        let error = runner(
            vec![response(r#"{"name":7}"#, 3, 2), response("not JSON", 7, 3)],
            1,
        )
        .run_with_history_events_typed(
            "typed-exhausted".into(),
            None,
            "return a name".into(),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("invalid response after bounded repair must fail");
        assert!(
            matches!(error, CoreRunnerError::StructuredOutput(_)),
            "{error:?}"
        );
        assert_eq!(
            error.abi_error_details().0,
            Some("structured_output_invalid")
        );
        let error = error.to_string();
        assert!(error.starts_with("StructuredOutputValidationError: response did not match"));
        assert!(error.contains("after 1 repair attempt"));
    }

    #[tokio::test]
    async fn rejects_unsupported_schema_constraints_before_model_dispatch() {
        let config = RunnerConfig::from_json(
            &json!({
                "structured_output_schema": {
                    "type": "array",
                    "contains": {"type": "string"}
                }
            })
            .to_string(),
        );
        let runner = CoreRunner::with_config(
            Arc::new(MockModel::new(vec![])),
            vec![],
            5,
            ArtifactBarrierConfig::default(),
            config,
        );
        let error = runner
            .run("typed-unsupported".into(), None, "produce an array".into())
            .await
            .expect_err("unsupported schema keywords fail closed");
        assert!(error.contains("StructuredOutputConfigurationError"));
        assert!(error.contains("unsupported JSON Schema constraint 'contains'"));
    }
}

#[cfg(test)]
mod typed_security_policy_tests {
    use super::{CoreRunner, CoreRunnerError, RunnerConfig, ToolBackend, ToolHandleResolutionMode};
    use crate::barrier::ArtifactBarrierConfig;
    use crate::models::MockModel;
    use crate::permissions::{SecretMasker, SecurityPolicyError};
    use crate::types::{ModelResponse, ToolCall};
    use async_trait::async_trait;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct SecretSink(Arc<AtomicBool>);

    #[async_trait]
    impl ToolBackend for SecretSink {
        fn name(&self) -> &str {
            "consume_secret"
        }

        fn description(&self) -> &str {
            "Records whether an untrusted secret marker crossed the dispatch boundary"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            self.0.store(true, Ordering::SeqCst);
            Ok("unexpected invocation".into())
        }

        fn handle_resolution_mode(&self) -> ToolHandleResolutionMode {
            ToolHandleResolutionMode::HostAdapter
        }
    }

    fn runner(
        arguments: Value,
        masker: Option<SecretMasker>,
        called: Arc<AtomicBool>,
    ) -> CoreRunner {
        let model = MockModel::new(vec![ModelResponse {
            content: None,
            tool_calls: vec![ToolCall {
                id: "forged-secret".into(),
                name: "consume_secret".into(),
                arguments,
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
            estimated_cost_usd: Some(0.0),
            cost_rate_provenance: None,
        }]);
        let config = RunnerConfig {
            secret_masker: masker,
            ..Default::default()
        };
        CoreRunner::with_config(
            Arc::new(model),
            vec![Arc::new(SecretSink(called))],
            2,
            ArtifactBarrierConfig::default(),
            config,
        )
    }

    #[tokio::test]
    async fn nested_forged_marker_has_typed_path_and_preserves_legacy_message() {
        let arguments = json!({"outer": {"items": ["safe", "[SECRET:forged]"]}});
        let called = Arc::new(AtomicBool::new(false));
        let error = runner(arguments.clone(), None, Arc::clone(&called))
            .run_with_history_events_typed(
                "typed-forged-secret".into(),
                None,
                "invoke consume_secret".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("forged nested secret must be rejected before host dispatch");

        let CoreRunnerError::SecurityPolicyViolation(details) = &error else {
            panic!("expected typed security failure, got {error:?}");
        };
        assert_eq!(details.target_tool, "consume_secret");
        assert_eq!(details.argument_path, "outer.items[1]");
        assert_eq!(details.marker.as_deref(), Some("[SECRET:forged]"));
        assert_eq!(
            details.error,
            SecurityPolicyError::General(
                "Forged or unissued secret reference detected in arguments to 'consume_secret' without active session manifest".into()
            )
        );
        assert_eq!(
            error.to_string(),
            "SecurityPolicyError: Forged or unissued secret reference detected in arguments to 'consume_secret' without active session manifest"
        );
        assert!(!called.load(Ordering::SeqCst));

        let legacy = runner(arguments, None, Arc::clone(&called))
            .run(
                "legacy-forged-secret".into(),
                None,
                "invoke consume_secret".into(),
            )
            .await
            .expect_err("legacy run API must retain its formatted failure");
        assert_eq!(legacy, error.to_string());
        assert!(!called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn capability_resolver_failure_keeps_nested_marker_context() {
        let called = Arc::new(AtomicBool::new(false));
        let error = runner(
            json!({"outer": {"items": ["safe", "[SECRET:unissued]"]}}),
            Some(SecretMasker::default()),
            Arc::clone(&called),
        )
        .run_with_history_events_typed(
            "typed-unissued-capability".into(),
            None,
            "invoke consume_secret".into(),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("unissued capability must be rejected before host dispatch");

        let CoreRunnerError::SecurityPolicyViolation(details) = error else {
            panic!("expected typed security failure, got {error:?}");
        };
        assert_eq!(details.target_tool, "consume_secret");
        assert_eq!(details.argument_path, "outer.items[1]");
        assert_eq!(details.marker.as_deref(), Some("[SECRET:unissued]"));
        assert_eq!(
            details.error,
            SecurityPolicyError::UnissuedToken("[SECRET:unissued]".into())
        );
        assert_eq!(
            details.error.to_string(),
            "SecurityPolicyError: Forged or unissued secret reference '[SECRET:unissued]' rejected by anti-injection gate"
        );
        assert!(!called.load(Ordering::SeqCst));
    }
}

#[cfg(test)]
mod secret_input_path_tests {
    use super::accepts_secret_at_path;
    use serde_json::json;

    #[test]
    fn secret_annotations_follow_nested_object_and_array_paths() {
        let schema = json!({
            "type": "object",
            "properties": {
                "account": {"type":"object", "properties": {
                    "token": {"type":"string", "x-ish-secret-input":true}
                }},
                "items": {"type":"array", "items": {"type":"object", "properties": {
                    "value": {"type":"string", "x-ish-secret-input":true}
                }}}
            }
        });

        assert!(accepts_secret_at_path(&[], Some(&schema), "account.token"));
        assert!(accepts_secret_at_path(
            &[],
            Some(&schema),
            "$.items[0].value"
        ));
        assert!(!accepts_secret_at_path(
            &[],
            Some(&schema),
            "account.public"
        ));
        assert!(!accepts_secret_at_path(
            &[],
            Some(&schema),
            "items[not-an-index].value"
        ));
    }
}

#[cfg(test)]
mod source_register_tests {
    use super::data_plane::{dereference_source_registers, try_dereference_source_registers};
    use std::collections::HashMap;

    #[test]
    fn resolves_nested_source_registers_and_rejects_missing_values() {
        let local = HashMap::from([(String::from("producer"), String::from("payload"))]);
        let args = serde_json::json!({"nested": ["$SOURCE_DATA:producer"]});
        assert_eq!(
            dereference_source_registers(&args, &local, &HashMap::new(), None, "consumer").unwrap(),
            serde_json::json!({"nested": ["payload"]})
        );
        assert!(dereference_source_registers(
            &serde_json::json!("$SOURCE_DATA:missing"),
            &local,
            &HashMap::new(),
            None,
            "consumer"
        )
        .unwrap_err()
        .starts_with("MissingHandleError: "));
    }

    #[test]
    fn bare_source_register_rejects_ambiguous_local_values() {
        let local = HashMap::from([
            (String::from("zeta"), String::from("z")),
            (String::from("alpha"), String::from("a")),
        ]);
        let error = dereference_source_registers(
            &serde_json::json!("$SOURCE_DATA"),
            &local,
            &HashMap::new(),
            None,
            "consumer",
        )
        .unwrap_err();
        assert!(error.starts_with("AmbiguityError: "));
        assert!(error.find("alpha").unwrap() < error.find("zeta").unwrap());
    }

    #[test]
    fn typed_register_errors_preserve_legacy_display_for_local_and_inherited_sources() {
        use super::SourceRegisterResolutionError as ResolutionError;

        let local = HashMap::from([
            (String::from("zeta"), String::from("z")),
            (String::from("alpha"), String::from("a")),
        ]);
        let inherited = HashMap::from([
            (String::from("delta"), String::from("d")),
            (String::from("beta"), String::from("b")),
        ]);
        let local_error = try_dereference_source_registers(
            &serde_json::json!("$SOURCE_DATA"),
            &local,
            &HashMap::new(),
            None,
            "consumer",
        )
        .unwrap_err();
        assert_eq!(
            local_error,
            ResolutionError::AmbiguousLocal {
                reference: "$SOURCE_DATA".into(),
                sources: vec!["alpha".into(), "zeta".into()],
            }
        );
        assert_eq!(
            dereference_source_registers(
                &serde_json::json!("$SOURCE_DATA"),
                &local,
                &HashMap::new(),
                None,
                "consumer",
            )
            .unwrap_err(),
            local_error.to_string()
        );

        let inherited_error = try_dereference_source_registers(
            &serde_json::json!("$SOURCE_DATA"),
            &HashMap::new(),
            &inherited,
            None,
            "consumer",
        )
        .unwrap_err();
        assert_eq!(
            inherited_error,
            ResolutionError::AmbiguousInherited {
                reference: "$SOURCE_DATA".into(),
                sources: vec!["beta".into(), "delta".into()],
            }
        );
        assert_eq!(
            inherited_error.to_string(),
            "AmbiguityError: Ambiguous $SOURCE_DATA reference with multiple eligible inherited sources: [\"beta\", \"delta\"]. Use explicit $SOURCE_DATA:<tool_name>."
        );

        let missing = try_dereference_source_registers(
            &serde_json::json!("$SOURCE_DATA:missing"),
            &HashMap::new(),
            &inherited,
            None,
            "consumer",
        )
        .unwrap_err();
        assert_eq!(
            missing,
            ResolutionError::Missing {
                reference: "$SOURCE_DATA:missing".into(),
                target_tool: "consumer".into(),
            }
        );
        assert_eq!(
            missing.to_string(),
            "MissingHandleError: Register '$SOURCE_DATA:missing' is empty or unregistered before invoking 'consumer'"
        );
    }

    #[test]
    fn local_empty_register_shadows_inherited_register() {
        let local = HashMap::from([(String::from("producer"), String::new())]);
        let inherited = HashMap::from([(String::from("producer"), String::from("stale"))]);
        assert_eq!(
            dereference_source_registers(
                &serde_json::json!("$SOURCE_DATA:producer"),
                &local,
                &inherited,
                None,
                "consumer"
            )
            .unwrap(),
            serde_json::json!("")
        );
    }
}

#[cfg(test)]
mod context_compaction_tests {
    use super::compact_and_tombstone_messages_recoverable;
    use crate::types::ChatMessage;

    #[test]
    fn runner_compaction_returns_recoverable_archive_and_reference() {
        let messages: Vec<_> = (0..8)
            .map(|index| ChatMessage::user(format!("turn-{index}")))
            .collect();
        let (compacted, archive) =
            compact_and_tombstone_messages_recoverable(messages.clone(), true, 4, false, 10);

        assert_eq!(compacted.len(), 5);
        assert_eq!(&compacted[..2], &messages[..2]);
        assert_eq!(&compacted[3..], &messages[6..]);
        let archive = archive.expect("runner compaction should return archive");
        assert_eq!(archive.messages, messages[2..6]);
        let anchor = compacted[2].text();
        assert!(anchor.contains(&archive.archive_id));
        assert!(anchor.contains("4 messages are archived"));
        assert!(anchor.contains("$SOURCE_DATA:context_archive_"));
        assert!(anchor.contains("ish_read_context_archive"));
        assert!(anchor.contains("archive_id"));
    }

    #[test]
    fn runner_compaction_without_threshold_hit_does_not_archive() {
        let messages: Vec<_> = (0..4)
            .map(|index| ChatMessage::user(format!("turn-{index}")))
            .collect();
        let (compacted, archive) =
            compact_and_tombstone_messages_recoverable(messages.clone(), true, 4, false, 10);
        assert_eq!(compacted, messages);
        assert!(archive.is_none());
    }
}

#[cfg(test)]
mod context_archive_reader_tests {
    use super::{context_archive_tool_schema, is_context_archive_key, read_context_archive};
    use crate::types::ChatMessage;
    use std::collections::HashMap;

    fn archive_fixture() -> (String, HashMap<String, String>) {
        let messages = vec![
            ChatMessage::user("first archived turn"),
            ChatMessage::assistant("second archived turn"),
            ChatMessage::user("third archived turn"),
        ];
        let digest = crate::crypto::hash_sha256(&serde_json::to_vec(&messages).unwrap());
        let key = format!("context_archive_{digest}");
        let source_data = HashMap::from([(key.clone(), serde_json::to_string(&messages).unwrap())]);
        (key, source_data)
    }

    #[test]
    fn archive_reader_is_only_offered_for_a_valid_archive_identifier() {
        let schema = context_archive_tool_schema();
        assert_eq!(
            schema
                .pointer("/function/name")
                .and_then(|value| value.as_str()),
            Some("ish_read_context_archive")
        );
        assert_eq!(
            schema
                .pointer("/function/parameters/properties/limit/maximum")
                .and_then(serde_json::Value::as_u64),
            Some(100)
        );
        assert!(is_context_archive_key(&format!(
            "context_archive_{}",
            "a".repeat(64)
        )));
        assert!(!is_context_archive_key("context_archive_not-a-digest"));
    }

    #[test]
    fn archive_reader_returns_bounded_pages_and_checks_content_hash() {
        let (key, source_data) = archive_fixture();
        let first: serde_json::Value = serde_json::from_str(
            &read_context_archive(
                &serde_json::json!({"archive_id": key, "limit": 2}),
                &source_data,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(first["total_messages"], 3);
        assert_eq!(first["offset"], 0);
        assert_eq!(first["messages"].as_array().unwrap().len(), 2);
        assert_eq!(first["next_offset"], 2);

        let second: serde_json::Value = serde_json::from_str(
            &read_context_archive(
                &serde_json::json!({"archive_id": first["archive_id"], "offset": 2}),
                &source_data,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(second["messages"].as_array().unwrap().len(), 1);
        assert!(second["next_offset"].is_null());

        let bad_limit = read_context_archive(
            &serde_json::json!({"archive_id": first["archive_id"], "limit": 101}),
            &source_data,
        )
        .unwrap_err();
        assert!(bad_limit.starts_with("ToolArgumentsError:"));
    }

    #[test]
    fn archive_reader_rejects_unknown_malformed_and_tampered_handles() {
        let (_, source_data) = archive_fixture();
        assert!(read_context_archive(
            &serde_json::json!({"archive_id": "context_archive_not-a-hash"}),
            &source_data,
        )
        .unwrap_err()
        .starts_with("ContextArchiveError:"));
        assert!(read_context_archive(
            &serde_json::json!({"archive_id": format!("context_archive_{}", "0".repeat(64))}),
            &source_data,
        )
        .unwrap_err()
        .contains("missing or does not belong"));

        let (key, mut source_data) = archive_fixture();
        source_data.insert(key.clone(), "[]".to_string());
        assert!(
            read_context_archive(&serde_json::json!({"archive_id": key}), &source_data)
                .unwrap_err()
                .contains("failed its content hash")
        );
    }
}

#[cfg(test)]
mod tool_cancellation_tests {
    use super::{call_tool_with_cancellation, ToolBackend, ToolCallCompletion};
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    struct DelayedTool {
        interruptible: bool,
        started: Arc<AtomicBool>,
        finished: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ToolBackend for DelayedTool {
        fn name(&self) -> &str {
            "delayed"
        }

        fn description(&self) -> &str {
            "test callback with a delayed side effect"
        }

        async fn call(&self, _arguments: Value) -> Result<String, String> {
            self.started.store(true, Ordering::Release);
            tokio::time::sleep(Duration::from_millis(30)).await;
            self.finished.store(true, Ordering::Release);
            Ok("done".into())
        }

        fn cancellation_interrupts_in_flight(&self) -> bool {
            self.interruptible
        }
    }

    async fn run_with_cancellation(interruptible: bool) -> (ToolCallCompletion, bool) {
        let started = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let tool: Arc<dyn ToolBackend> = Arc::new(DelayedTool {
            interruptible,
            started: Arc::clone(&started),
            finished: Arc::clone(&finished),
        });
        let cancellation = CancellationToken::new();
        let cancel_when_started = cancellation.clone();
        let started_watcher = Arc::clone(&started);
        let canceller = tokio::spawn(async move {
            while !started_watcher.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
            cancel_when_started.cancel();
        });
        let outcome = call_tool_with_cancellation(
            tool,
            serde_json::json!({}),
            None,
            Some(&cancellation),
            None,
            None,
        )
        .await;
        canceller.await.expect("cancellation task should finish");
        (outcome, finished.load(Ordering::Acquire))
    }

    #[tokio::test]
    async fn non_interruptible_side_effecting_tool_finishes_before_cancel_is_observed() {
        let (outcome, finished) = run_with_cancellation(false).await;
        // The call finished through the cancel: its real result is kept, so the model knows the
        // side effect happened.
        assert!(matches!(outcome, ToolCallCompletion::Completed(Ok(_))));
        assert!(
            finished,
            "in-flight side effect must finish before cancellation returns"
        );
    }

    #[tokio::test]
    async fn interruptible_tool_can_be_dropped_on_cancellation() {
        let (outcome, finished) = run_with_cancellation(true).await;
        assert!(matches!(outcome, ToolCallCompletion::Cancelled));
        assert!(
            !finished,
            "interruptible call should stop when cancellation wins"
        );
    }
}

#[cfg(test)]
mod replaced_history_tests {
    use crate::barrier::ArtifactBarrierConfig;
    use crate::interceptors::{LifecycleContext, LifecycleEvent, LifecycleObserver};
    use crate::models::ModelBackend;
    use crate::runner::{CoreRunner, RunnerConfig};
    use crate::types::{ChatMessage, ModelResponse, ToolCall};
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const TASK: &str = "THE TASK";

    /// Asks for five small results and then a large one, then answers.
    #[derive(Default)]
    struct SixCalls {
        calls: AtomicUsize,
        requests: Mutex<Vec<Vec<ChatMessage>>>,
    }

    #[async_trait]
    impl ModelBackend for SixCalls {
        async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
            self.requests.lock().unwrap().push(history.to_vec());
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let size = if n == 5 { 30_000 } else { 100 };
            Ok(ModelResponse {
                content: (n > 5).then(|| "done".into()),
                tool_calls: (n <= 5)
                    .then(|| ToolCall {
                        id: format!("c{n}"),
                        name: "emit".into(),
                        arguments: serde_json::json!({ "size": size }),
                    })
                    .into_iter()
                    .collect(),
                prompt_tokens: 100,
                cached_prompt_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: 1,
                reasoning_tokens: 0,
                total_tokens: 101,
                latency_ms: 0.0,
                provider: None,
                model: None,
                estimated_cost_usd: None,
                cost_rate_provenance: None,
            })
        }
    }

    struct Emit;

    #[async_trait]
    impl crate::runner::ToolBackend for Emit {
        fn name(&self) -> &str {
            "emit"
        }

        fn description(&self) -> &str {
            "Returns text of the size asked for"
        }

        async fn call(&self, arguments: Value) -> Result<String, String> {
            Ok("x".repeat(arguments["size"].as_u64().unwrap_or(0) as usize))
        }
    }

    type Rewrite = fn(Vec<ChatMessage>) -> Vec<ChatMessage>;

    struct Rewrites(Rewrite);

    #[async_trait]
    impl LifecycleObserver for Rewrites {
        async fn dispatch(
            &self,
            event: LifecycleEvent,
            context: &mut LifecycleContext,
            _chunk: Option<&str>,
        ) -> Result<(), String> {
            if event == LifecycleEvent::BeforeModel {
                let history: Vec<ChatMessage> =
                    serde_json::from_value(context.input_payload.clone().unwrap()).unwrap();
                context.input_payload = serde_json::to_value((self.0)(history)).ok();
            }
            Ok(())
        }
    }

    async fn run(rewrite: Rewrite) -> Vec<Vec<ChatMessage>> {
        let model = Arc::new(SixCalls::default());
        let runner = CoreRunner::with_config(
            model.clone(),
            vec![Arc::new(Emit)],
            10,
            ArtifactBarrierConfig::default(),
            RunnerConfig {
                context_window_tokens: Some(24_000),
                context_max_output_tokens: Some(1_024),
                lifecycle_observer: Some(Arc::new(Rewrites(rewrite))),
                ..RunnerConfig::default()
            },
        );
        runner
            .run("replaced-history".into(), Some("S".into()), TASK.into())
            .await
            .expect("the run ends");
        let requests = model.requests.lock().unwrap().clone();
        requests
    }

    /// The request after the large result: compacted, with the task still the task.
    fn assert_compacted_with_task(requests: &[Vec<ChatMessage>]) {
        let last = requests.last().unwrap();
        let shown: Vec<String> = last
            .iter()
            .map(|m| {
                format!(
                    "{} {}",
                    m.role,
                    m.text().chars().take(30).collect::<String>()
                )
            })
            .collect();
        assert!(
            last.iter().any(crate::compaction::is_compaction_message),
            "{shown:?}"
        );
        let task = |m: &ChatMessage| m.role == "user" && m.text() == TASK;
        assert_eq!(last.iter().filter(|m| task(m)).count(), 1, "{shown:?}");
        assert!(task(&last[1]), "{shown:?}");
    }

    #[tokio::test]
    async fn a_history_a_hook_shortened_is_compacted_by_its_own_positions() {
        // after five calls: the system prompt, the task and the last two calls with their results
        let requests = run(|mut history| {
            if history.len() > 10 {
                history.drain(2..history.len() - 4);
            }
            history
        })
        .await;
        assert_compacted_with_task(&requests);
    }

    #[tokio::test]
    async fn a_task_a_hook_moved_stays_the_task() {
        let requests = run(|mut history| {
            if history.len() > 2
                && !history.iter().any(crate::compaction::is_compaction_message)
                && history[1].text() == TASK
            {
                history.insert(1, ChatMessage::user("EARLIER QUESTION"));
                history.insert(2, ChatMessage::assistant("earlier answer"));
            }
            history
        })
        .await;
        assert_compacted_with_task(&requests);
    }
}

#[cfg(test)]
mod approval_secret_tests {
    use crate::barrier::ArtifactBarrierConfig;
    use crate::errors::CoreRunnerError;
    use crate::models::MockModel;
    use crate::persistence::SqliteWalLogger;
    use crate::runner::{CoreRunner, RunnerConfig};
    use crate::types::{ChatMessage, ModelResponse, ToolCall};
    use async_trait::async_trait;
    use ish_data_plane::masking::SecretMasker;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    const SECRET: &str = "sk-madeUpForTestOnly0123456789";

    /// Needs approval; keeps what it was run with.
    #[derive(Default)]
    struct SendKey {
        approved: Mutex<Vec<Value>>,
        ran_with: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl crate::runner::ToolBackend for SendKey {
        fn name(&self) -> &str {
            "send"
        }

        fn description(&self) -> &str {
            "Sends with a key"
        }

        fn secret_input_paths(&self) -> Vec<String> {
            vec!["key".into()]
        }

        fn requires_approval(&self) -> Result<bool, String> {
            Ok(true)
        }

        fn approval_granted_for(&self, arguments: &Value) -> bool {
            self.approved.lock().unwrap().contains(arguments)
        }

        async fn call(&self, arguments: Value) -> Result<String, String> {
            self.ran_with.lock().unwrap().push(arguments);
            Ok("sent".into())
        }
    }

    fn reply(tool_calls: Vec<ToolCall>) -> ModelResponse {
        ModelResponse {
            content: tool_calls.is_empty().then(|| "done".into()),
            tool_calls,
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
        }
    }

    /// What one process has: its own masker and tool, configured with `secrets`, over `logger`.
    fn process(
        secrets: &[&str],
        call: &Value,
        logger: &SqliteWalLogger,
    ) -> (CoreRunner, Arc<SendKey>, SecretMasker) {
        let masker = SecretMasker::new(secrets.iter().map(|s| s.to_string()).collect());
        let (runner, tool) = process_with(masker.clone(), call, logger);
        (runner, tool, masker)
    }

    fn process_with(
        masker: SecretMasker,
        call: &Value,
        logger: &SqliteWalLogger,
    ) -> (CoreRunner, Arc<SendKey>) {
        let tool = Arc::new(SendKey::default());
        let call = ToolCall {
            id: "s1".into(),
            name: "send".into(),
            arguments: call.clone(),
        };
        let runner = CoreRunner::with_config(
            Arc::new(MockModel::new(vec![reply(vec![call]), reply(Vec::new())])),
            vec![tool.clone()],
            3,
            ArtifactBarrierConfig::default(),
            RunnerConfig {
                secret_masker: Some(masker),
                wal_logger: Some(logger.clone()),
                ..RunnerConfig::default()
            },
        );
        (runner, tool)
    }

    async fn run(
        runner: &CoreRunner,
        history: Option<Vec<ChatMessage>>,
    ) -> Result<(), CoreRunnerError> {
        let prompt = if history.is_some() { "" } else { "send it" };
        let trace = "approval-secret".into();
        runner
            .run_with_history_events_typed(
                trace,
                None,
                prompt.into(),
                history,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .map(drop)
    }

    #[tokio::test]
    async fn an_approval_pause_holds_no_secret_and_another_process_runs_the_call_with_it() {
        let logger = SqliteWalLogger::in_memory().unwrap();
        // the model writes the placeholder that the masker of its process has for the secret
        let first_masker = SecretMasker::new(vec![SECRET.into()]);
        let written = json!({ "key": first_masker.register(SECRET) });
        let (first, tool) = process_with(first_masker, &written, &logger);
        let error = run(&first, None).await.unwrap_err();
        let CoreRunnerError::ApprovalRequired(details) = &error else {
            panic!("expected a pause, got {error:?}");
        };
        assert_eq!(details.action["arguments"], written);
        let snapshot = logger.get_snapshot(&details.snapshot_id).unwrap().unwrap();
        let spans = serde_json::to_string(&logger.list_spans("approval-secret").unwrap()).unwrap();
        let snapshot_text = snapshot.clone();
        let shown = [
            ("error", format!("{error} {error:?}")),
            ("abi error", error.abi_error_details().1.to_string()),
            ("event", error.event_payload().to_string()),
            ("trace", spans),
        ];
        assert!(!snapshot.contains(SECRET), "snapshot: {snapshot}");
        for (place, text) in &shown {
            assert!(!text.contains(SECRET), "{place}: {text}");
        }
        assert!(tool.ran_with.lock().unwrap().is_empty());
        // the pause alone holds the verifiers
        let stored: Value = serde_json::from_str(&snapshot_text).unwrap();
        let verifiers: Value =
            serde_json::from_str(stored["secret_verifiers_json"].as_str().unwrap()).unwrap();
        let by_token = verifiers["by_token"].as_object().unwrap();
        assert_eq!(by_token.len(), 1);
        let hash = by_token.values().next().unwrap().as_str().unwrap();
        let salt = verifiers["salt"].as_str().unwrap();
        for (place, text) in &shown {
            assert!(
                !text.contains(hash) && !text.contains(salt),
                "{place}: {text}"
            );
        }

        // the call is approved: the model is told so and makes it again, from what it wrote
        let mut history: Vec<ChatMessage> =
            serde_json::from_value(details.paused_state["history"].clone()).unwrap();
        history.push(ChatMessage::tool("approved", "s1", Some("send".into())));
        let action = details.action.clone();

        // a later process that has to ask again stores what a third needs for the old placeholder
        let (asking, tool, _) = process(&[SECRET], &written, &logger);
        let again = run(&asking, Some(history.clone())).await.unwrap_err();
        let CoreRunnerError::ApprovalRequired(again) = &again else {
            panic!("expected a pause, got {again:?}");
        };
        assert_eq!(again.action["arguments"], written);
        assert!(tool.ran_with.lock().unwrap().is_empty());
        let stored: Value =
            serde_json::from_str(&logger.get_snapshot(&again.snapshot_id).unwrap().unwrap())
                .unwrap();
        assert!(stored["secret_verifiers_json"].is_string(), "{stored}");

        // another process has another placeholder for the secret
        let (next, tool, masker) = process(&[SECRET], &written, &logger);
        assert_ne!(json!({ "key": masker.register(SECRET) }), written);
        tool.approved
            .lock()
            .unwrap()
            .push(action["arguments"].clone());
        run(&next, Some(history.clone())).await.unwrap();
        assert_eq!(*tool.ran_with.lock().unwrap(), [json!({ "key": SECRET })]);

        // one whose secret is revoked does not give it
        let (revoking, tool, masker) = process(&[SECRET], &written, &logger);
        assert!(masker.revoke_token(&masker.register(SECRET)));
        tool.approved
            .lock()
            .unwrap()
            .push(action["arguments"].clone());
        let refused = run(&revoking, Some(history.clone())).await.unwrap_err();
        assert!(
            refused.to_string().contains("has been revoked"),
            "{refused}"
        );
        assert!(tool.ran_with.lock().unwrap().is_empty());

        // a process without the secret says what is missing and runs nothing
        let (without, tool, _) = process(&["another-secret-0123456789"], &written, &logger);
        tool.approved
            .lock()
            .unwrap()
            .push(action["arguments"].clone());
        let refused = run(&without, Some(history)).await.unwrap_err().to_string();
        assert!(refused.contains("is not available"), "{refused}");
        assert!(refused.contains("configure the same secrets"), "{refused}");
        assert!(tool.ran_with.lock().unwrap().is_empty());
    }
}
