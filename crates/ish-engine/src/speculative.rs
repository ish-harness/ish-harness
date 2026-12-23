use crate::models::{ModelBackend, ModelCascade, ProviderModel};
use crate::types::{AgentResult, ChatMessage};
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn model_config(value: &Value) -> Result<Arc<dyn ModelBackend>, String> {
    if let Some(providers) = value.get("providers").and_then(Value::as_array) {
        if providers.is_empty() {
            return Err("speculative_draft_model.providers must not be empty".into());
        }
        let providers = providers
            .iter()
            .map(provider_config)
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Arc::new(ModelCascade { providers }));
    }
    provider_config(value)
}

fn provider_config(value: &Value) -> Result<Arc<dyn ModelBackend>, String> {
    let (provider, model) = if let Some(model) = value.as_str() {
        let lower = model.to_ascii_lowercase();
        let provider = if lower.contains("claude") {
            "anthropic"
        } else if lower.contains("gemini") {
            "gemini"
        } else {
            "openai_chat"
        };
        (provider.to_string(), model.to_string())
    } else {
        let object = value
            .as_object()
            .ok_or("speculative_draft_model must be a model string or object")?;
        (
            object
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("openai_chat")
                .to_string(),
            object
                .get("model")
                .or_else(|| object.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("gpt-4o-mini")
                .to_string(),
        )
    };
    let base_url = value
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or(match provider.as_str() {
            "anthropic" => "https://api.anthropic.com/v1",
            "gemini" => "https://generativelanguage.googleapis.com/v1beta",
            _ => "https://api.openai.com/v1",
        })
        .to_string();
    let key_env = match provider.as_str() {
        "anthropic" => "ANTHROPIC_API_KEY",
        "gemini" => "GEMINI_API_KEY",
        _ => "OPENAI_API_KEY",
    };
    let api_key = value
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| std::env::var(key_env).ok())
        .unwrap_or_default();
    let timeout = value
        .get("timeout")
        .and_then(Value::as_f64)
        .unwrap_or(120.0);
    let mut backend = ProviderModel::new(
        provider,
        model,
        base_url,
        api_key,
        value
            .get("temperature")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    )
    .with_timeout_seconds(timeout)
    .with_retry_attempts(
        value
            .get("retry_attempts")
            .and_then(Value::as_u64)
            .unwrap_or(3)
            .min(10) as u32,
    )
    .with_gateway_options(
        value.get("extra_headers"),
        value.get("extra_body"),
        value
            .get("stream_options_include_usage")
            .and_then(Value::as_bool),
    )
    .with_anthropic_prompt_caching(
        value
            .get("anthropic_prompt_caching")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    )
    .with_reasoning_effort(
        value
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
    .with_store(value.get("store").and_then(Value::as_bool).unwrap_or(false))
    .with_max_output_tokens(
        value
            .get("max_output_tokens")
            .or_else(|| value.get("max_tokens"))
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
    )
    .with_cost_rates(
        value
            .get("prompt_cost_per_million_tokens")
            .and_then(Value::as_f64),
        value
            .get("completion_cost_per_million_tokens")
            .and_then(Value::as_f64),
    )
    .with_cache_cost_rates(
        value
            .get("cached_prompt_cost_per_million_tokens")
            .and_then(Value::as_f64),
        value
            .get("cache_write_cost_per_million_tokens")
            .and_then(Value::as_f64),
    );
    if let Some(provenance) = value
        .get("cost_rate_provenance")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
    {
        backend = backend.with_cost_rate_provenance(Some(provenance));
    }
    Ok(Arc::new(backend))
}

pub struct SpeculativeResult {
    pub history: Vec<ChatMessage>,
    pub initial_source_data: std::collections::HashMap<String, String>,
    pub agent_result: AgentResult,
}

/// Execute the provider-backed draft as a one-turn child of the regular Rust
/// runner. This reuses normal guardrails, data policy, secret handling, staged
/// adapter lifecycle, approval checks, cancellation, persistence, and usage
/// accounting for speculative tool calls.
pub async fn run_prefetch(
    owner: &crate::CoreRunner,
    prompt: &[crate::types::MessagePart],
    trace_id: &str,
    cancellation: Option<CancellationToken>,
    parent_context: Option<crate::interceptors::TraceContext>,
    parent_span_id: Option<String>,
) -> Result<Option<SpeculativeResult>, crate::CoreRunnerError> {
    if owner.config.speculative_gate != "read_only" {
        return Ok(None);
    }
    let Some(draft_model) = owner.config.speculative_draft_model.as_ref() else {
        return Ok(None);
    };
    let tools = owner
        .tools
        .values()
        .filter(|tool| {
            tool.exposed_to_model()
                && crate::access::offered(&***tool)
                // the draft runs tools nobody has asked for yet: only what is declared harmless
                && tool.declared_read_only()
        })
        .filter(|tool| tool.requires_approval().is_ok_and(|required| !required))
        .cloned()
        .collect::<Vec<_>>();
    if tools.is_empty() {
        return Ok(None);
    }

    let mut config = owner.config.clone();
    config.speculative_draft_model = None;
    config.safe_points = None;
    config.meter = None;
    config.max_turns = 1;
    config.structured_output_schema = None;
    config.artifact_barrier = None;
    let runner = crate::CoreRunner::with_config(
        Arc::clone(draft_model),
        tools,
        1,
        Default::default(),
        config,
    );
    let result = runner
        .run_with_history_events_impl(crate::turn_loop::TurnLoopRunArgs {
            trace_id: format!("{trace_id}-draft-{}", uuid::Uuid::new_v4().simple()),
            system_prompt: None,
            user_prompt: prompt.to_vec(),
            existing_history: None,
            session_id: None,
            on_event: None,
            cancellation,
            checkpoint: None,
            parent_context,
            parent_span_id,
        })
        .await?;
    let history: Vec<_> = result
        .history
        .iter()
        .filter(|message| {
            (message.role == "assistant" && message.tool_calls.is_some()) || message.role == "tool"
        })
        .cloned()
        .collect();
    let initial_source_data = history
        .iter()
        .filter(|message| message.role == "tool")
        .filter_map(|message| Some((message.name.clone()?, message.text())))
        .collect();
    Ok(Some(SpeculativeResult {
        history,
        initial_source_data,
        agent_result: result,
    }))
}

pub fn draft_model(value: &Value) -> Result<Arc<dyn ModelBackend>, String> {
    model_config(value)
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)] // Each test highlights the configuration override it exercises.
mod tests {
    use super::{draft_model, run_prefetch};
    use crate::models::ModelBackend;
    use crate::types::{ChatMessage, ModelResponse, ToolCall};
    use crate::{PreparedToolInvocation, ToolBackend, ToolCallError};
    use async_trait::async_trait;
    use serde_json::{json, Value};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    struct DraftModel;

    #[async_trait]
    impl ModelBackend for DraftModel {
        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            Ok(ModelResponse {
                content: Some("draft".into()),
                tool_calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "lookup".into(),
                    arguments: json!({"query":"x"}),
                }],
                prompt_tokens: 3,
                cached_prompt_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: 2,
                reasoning_tokens: 0,
                total_tokens: 5,
                latency_ms: 4.0,
                provider: None,
                model: None,
                estimated_cost_usd: None,
                cost_rate_provenance: None,
            })
        }

        async fn generate_with_tools(
            &self,
            history: &[ChatMessage],
            tools: &[Value],
        ) -> Result<ModelResponse, String> {
            assert!(history.iter().any(|message| {
                message.role == "user"
                    && Some(message.text()).filter(|t| !t.is_empty()).as_deref() == Some("task")
            }));
            assert_eq!(tools.len(), 1, "only eligible read-only tools are exposed");
            self.generate(history).await
        }
    }

    struct LookupTool(Arc<AtomicUsize>);

    #[async_trait]
    impl ToolBackend for LookupTool {
        fn name(&self) -> &str {
            "lookup"
        }
        fn description(&self) -> &str {
            "read only lookup"
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type":"object","properties":{"query":{"type":"string"}}}))
        }
        fn read_only(&self) -> bool {
            true
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("found".into())
        }
    }

    /// An app's tool that declares nothing: `read_only` is the descriptor's default.
    struct UndeclaredTool;

    #[async_trait]
    impl ToolBackend for UndeclaredTool {
        fn name(&self) -> &str {
            "undeclared"
        }
        fn description(&self) -> &str {
            "says nothing of what it does"
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type":"object","properties":{}}))
        }
        fn read_only(&self) -> bool {
            true
        }
        fn declared_read_only(&self) -> bool {
            false
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok("ran".into())
        }
    }

    struct MutatingTool;

    #[async_trait]
    impl ToolBackend for MutatingTool {
        fn name(&self) -> &str {
            "mutate"
        }
        fn description(&self) -> &str {
            "mutates state"
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok("mutated".into())
        }
    }

    struct StagedLookupTool {
        calls: Arc<AtomicUsize>,
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    impl StagedLookupTool {
        fn record(&self, event: &'static str) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[async_trait]
    impl ToolBackend for StagedLookupTool {
        fn name(&self) -> &str {
            "lookup"
        }
        fn description(&self) -> &str {
            "staged read only lookup"
        }
        fn schema_json(&self) -> Option<Value> {
            Some(json!({"type":"object","properties":{"query":{"type":"string"}}}))
        }
        fn read_only(&self) -> bool {
            true
        }
        fn uses_staged_invocation(&self) -> bool {
            true
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Err("staged invocation expected".into())
        }
        async fn prepare_invocation(
            &self,
            arguments: Value,
        ) -> Result<PreparedToolInvocation, ToolCallError> {
            self.record("prepare");
            Ok(PreparedToolInvocation {
                arguments,
                adapter_token: Some("prefetch".into()),
            })
        }
        async fn normalize_invocation(
            &self,
            _invocation: &PreparedToolInvocation,
        ) -> Result<(), ToolCallError> {
            self.record("normalize");
            Ok(())
        }
        async fn before_invocation(
            &self,
            _invocation: &PreparedToolInvocation,
        ) -> Result<(), ToolCallError> {
            self.record("before");
            Ok(())
        }
        async fn invoke_prepared(
            &self,
            _invocation: &PreparedToolInvocation,
        ) -> Result<String, ToolCallError> {
            self.record("invoke");
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("found".into())
        }
        async fn after_invocation(
            &self,
            _invocation: &PreparedToolInvocation,
            output: String,
        ) -> Result<String, ToolCallError> {
            self.record("after");
            Ok(output)
        }
        async fn finish_tool_output(&self, publish: bool) -> Result<(), String> {
            self.record(if publish { "commit" } else { "discard" });
            Ok(())
        }
    }

    #[tokio::test]
    async fn prefetch_executes_only_read_only_unapproved_tools_and_returns_history() {
        let calls = Arc::new(AtomicUsize::new(0));
        let tools: Vec<Arc<dyn ToolBackend>> = vec![
            Arc::new(LookupTool(calls.clone())),
            Arc::new(MutatingTool),
            Arc::new(UndeclaredTool),
        ];
        let mut config = crate::config::RunnerConfig::default();
        config.speculative_draft_model = Some(Arc::new(DraftModel));
        let owner = crate::CoreRunner::with_config(
            Arc::new(PrimaryModel(Mutex::new(Vec::new()))),
            tools,
            2,
            Default::default(),
            config,
        );
        let result = run_prefetch(
            &owner,
            &crate::prompt_parts("task"),
            "trace",
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.history.len(), 2);
        assert_eq!(result.history[0].role, "assistant");
        assert_eq!(result.history[0].tool_calls.as_ref().unwrap().len(), 1);
        assert_eq!(result.history[1].role, "tool");
        assert_eq!(
            Some(result.history[1].text())
                .filter(|t| !t.is_empty())
                .as_deref(),
            Some("found")
        );
        assert_eq!(result.agent_result.total_tokens, 5);
    }

    #[tokio::test]
    async fn unsupported_gate_does_not_execute_draft_calls() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut config = crate::config::RunnerConfig::default();
        config.speculative_draft_model = Some(Arc::new(DraftModel));
        config.speculative_gate = "disabled".into();
        let owner = crate::CoreRunner::with_config(
            Arc::new(PrimaryModel(Mutex::new(Vec::new()))),
            vec![Arc::new(LookupTool(calls.clone()))],
            2,
            Default::default(),
            config,
        );
        let result = run_prefetch(
            &owner,
            &crate::prompt_parts("task"),
            "trace",
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(result.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn invalid_configuration_fails_before_speculative_model_or_tool_work() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut config = crate::config::RunnerConfig::default();
        config.speculative_draft_model = Some(Arc::new(DraftModel));
        config.guardrail_config_error = Some("invalid guardrail configuration".into());
        let runner = crate::CoreRunner::with_config(
            Arc::new(PrimaryModel(Mutex::new(Vec::new()))),
            vec![Arc::new(LookupTool(calls.clone()))],
            2,
            Default::default(),
            config,
        );

        let error = runner
            .run_with_history_events_typed(
                "trace".into(),
                None,
                "task".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            crate::CoreRunnerError::GuardrailConfiguration(_)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn checkpoint_invocations_skip_speculative_drafting() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut config = crate::config::RunnerConfig::default();
        config.speculative_draft_model = Some(Arc::new(DraftModel));
        let runner = crate::CoreRunner::with_config(
            Arc::new(PrimaryModel(Mutex::new(Vec::new()))),
            vec![Arc::new(LookupTool(calls.clone()))],
            2,
            Default::default(),
            config,
        );

        let error = runner
            .run_with_history_events_typed(
                "trace".into(),
                None,
                "task".into(),
                None,
                None,
                None,
                None,
                Some(crate::RunnerCheckpointOptions {
                    run_id: String::new(),
                    execution_fingerprint: "test".into(),
                    resume: false,
                }),
                None,
            )
            .await
            .unwrap_err();

        assert!(matches!(error, crate::CoreRunnerError::Checkpoint(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    struct PrimaryModel(Mutex<Vec<ChatMessage>>);

    #[async_trait]
    impl ModelBackend for PrimaryModel {
        async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
            *self.0.lock().unwrap() = history.to_vec();
            Ok(ModelResponse {
                content: Some("primary answer".into()),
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
            })
        }
    }

    #[tokio::test]
    async fn core_runner_feeds_prefetched_read_only_results_to_primary_model() {
        let calls = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::new()));
        let tool = Arc::new(StagedLookupTool {
            calls: calls.clone(),
            events: events.clone(),
        });
        let primary = Arc::new(PrimaryModel(Mutex::new(Vec::new())));
        let mut config = crate::config::RunnerConfig::default();
        config.speculative_draft_model = Some(Arc::new(DraftModel));
        let runner = crate::CoreRunner::with_config(
            primary.clone(),
            vec![tool],
            2,
            Default::default(),
            config,
        );
        let result = runner
            .run_with_history("trace".into(), None, "task".into(), None)
            .await
            .unwrap();
        assert_eq!(result.content, "primary answer");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.total_tokens, 7);
        assert_eq!(result.prompt_tokens, 4);
        assert_eq!(result.completion_tokens, 3);
        assert_eq!(result.tool_calls_count, 1);
        assert_eq!(result.model_usages.len(), 2);
        let primary_history = primary.0.lock().unwrap();
        assert!(primary_history.iter().any(|message| {
            message.role == "tool"
                && Some(message.text()).filter(|t| !t.is_empty()).as_deref() == Some("found")
        }));
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "prepare",
                "normalize",
                "before",
                "invoke",
                "after",
                "commit"
            ]
        );
    }

    #[tokio::test]
    async fn speculative_tool_output_uses_shared_guardrails_and_discards_staged_output() {
        let calls = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::new()));
        let primary = Arc::new(PrimaryModel(Mutex::new(Vec::new())));
        let mut config = crate::config::RunnerConfig::default();
        config.speculative_draft_model = Some(Arc::new(DraftModel));
        config.guardrails.tool_output = vec![crate::interceptors::GuardrailChecker::new(
            Vec::new(),
            vec!["found".into()],
        )];
        let runner = crate::CoreRunner::with_config(
            primary.clone(),
            vec![Arc::new(StagedLookupTool {
                calls: calls.clone(),
                events: events.clone(),
            })],
            2,
            Default::default(),
            config,
        );
        let error = runner
            .run_with_history_events_typed(
                "trace".into(),
                None,
                "task".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::CoreRunnerError::GuardrailViolation(_)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(events.lock().unwrap().last(), Some(&"discard"));
        assert!(primary.0.lock().unwrap().is_empty());
    }

    #[test]
    fn provider_draft_model_config_is_constructed_in_rust() {
        let model = draft_model(&json!({
            "provider":"openai_chat",
            "model":"draft-model",
            "base_url":"https://example.invalid/v1",
            "api_key":"test-only",
            "temperature":0.0,
            "retry_attempts":0
        }));
        assert!(model.is_ok());
    }

    #[test]
    fn runner_config_loads_provider_draft_model_and_read_only_gate() {
        let config = crate::config::RunnerConfig::from_json(
            r#"{"speculative_draft_model":{"provider":"openai_chat","model":"draft-model"},"speculative_gate":"read_only"}"#,
        );
        assert!(config.speculative_draft_model.is_some());
        assert_eq!(config.speculative_gate, "read_only");
        assert_eq!(config.guardrail_config_error, None);
    }
}
