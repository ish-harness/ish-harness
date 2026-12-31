use crate::models::ModelBackend;
use crate::types::{AgentResult, ChatMessage};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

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
                && crate::access::offered(tool)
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

/// Whether a `model` of a draft or of a sub-agent says nothing: it is read as not given.
pub fn unset_model(model: &Value) -> bool {
    model.is_null() || model.as_str() == Some("")
}

/// The model of a draft or of a sub-agent: a model string (`provider:name`, or a name the provider is inferred
/// from) or a model configuration, read as every model configuration is. A configuration, or a member of its
/// cascade, that sets no `timeout` takes `run_timeout`, the run's model's.
pub fn draft_model(
    value: &Value,
    run_timeout: Option<f64>,
) -> Result<Arc<dyn ModelBackend>, String> {
    let mut config = match value {
        Value::String(model) => {
            let (provider, name) = crate::models::config::parse_model_string(model, None)?;
            if name.len() == model.len() {
                json!({ "name": name })
            } else {
                json!({ "name": name, "provider": provider })
            }
        }
        Value::Object(object) => {
            let mut object = object.clone();
            // Read as a configuration, `{"host": true}` would name the default model of the default provider.
            match object.remove("host") {
                None | Some(Value::Null | Value::Bool(false)) => {}
                Some(_) => return Err("speculative_draft_model {\"host\": true} is a model the host serves: it needs the host's function".into()),
            }
            Value::Object(object)
        }
        _ => return Err("a model must be a model string or object".into()),
    };
    match config.get_mut("providers") {
        Some(Value::Array(members)) => {
            for member in members.iter_mut().filter_map(Value::as_object_mut) {
                take_timeout(member, run_timeout);
            }
        }
        _ => {
            if let Some(object) = config.as_object_mut() {
                take_timeout(object, run_timeout);
            }
        }
    }
    crate::models::model_backend_from_config(&config, None)
}

fn take_timeout(model: &mut serde_json::Map<String, Value>, run_timeout: Option<f64>) {
    let unset = model.get("timeout").is_none_or(Value::is_null);
    if let Some(seconds) = run_timeout.filter(|_| unset) {
        model.insert("timeout".into(), json!(seconds));
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)] // Each test highlights the configuration override it exercises.
mod tests {
    use super::{draft_model, run_prefetch};

    #[test]
    fn a_host_draft_read_as_a_configuration_is_refused() {
        let host = serde_json::json!({"host": true});
        let said = draft_model(&host, None).err().unwrap();
        assert!(said.contains("the host"), "{said}");
        let config =
            crate::config::RunnerConfig::from_json(r#"{"speculative_draft_model":{"host":true}}"#);
        assert!(config.speculative_draft_model.is_none());
        assert!(config.request_config_error.is_some());
        let own = serde_json::json!({"host": false, "name": "gpt-4o-mini", "api_key": "k"});
        assert!(draft_model(&own, None).is_ok());
    }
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
        config.request_config_error = Some("invalid request configuration".into());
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
            crate::CoreRunnerError::RequestConfiguration(_)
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
    fn a_draft_or_subagent_model_is_read_as_every_model_configuration_is() {
        let named = |value: serde_json::Value| {
            let settings = draft_model(&value, None).unwrap().settings();
            let settings = serde_json::to_value(settings).unwrap();
            (settings[0]["provider"].clone(), settings[0]["name"].clone())
        };
        let claude = (json!("anthropic"), json!("claude-x"));
        assert_eq!(named(json!("anthropic:claude-x")), claude);
        assert_eq!(named(json!("claude-x")), claude);
        assert_eq!(named(json!({"name": "claude-x"})), claude);
        for wrong in [
            json!(123),
            json!({"model": 123}),
            json!({"name": "m", "provider": 5}),
            json!({"providers": "bad"}),
            json!({"providers": ["m"]}),
            json!({"providers": [{"providers": []}]}),
            json!({"name": "m", "max_output_tokens": "many"}),
        ] {
            assert!(draft_model(&wrong, None).is_err(), "{wrong} was taken");
        }
    }

    #[test]
    fn a_draft_or_subagent_member_keeps_its_limit_and_takes_the_runs_timeout() {
        let read = |value: serde_json::Value, run: Option<f64>| {
            let settings = draft_model(&value, run).unwrap().settings();
            let settings = serde_json::to_value(settings).unwrap();
            settings
                .as_array()
                .unwrap()
                .iter()
                .map(|one| {
                    (
                        one["max_output_tokens"].clone(),
                        one["timeouts"]["total"].clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let cascade = json!({"providers": [{"name": "a", "max_output_tokens": 200}, {"name": "b", "timeout": 9}]});
        let got = read(cascade, Some(7.0));
        assert_eq!(got[0], (json!(200), json!(7.0)));
        assert_eq!(got[1].1, json!(9.0));
        assert_eq!(read(json!("a"), Some(7.0))[0].1, json!(7.0));
        assert_eq!(read(json!({"name": "a"}), None)[0].1, json!(null));
        for wrong in [
            json!({"providers": [{"name": "a"}], "max_output_tokens": 200}),
            json!({"providers": [{"name": "a"}], "timeout": 5}),
        ] {
            assert!(draft_model(&wrong, None).is_err(), "{wrong} was taken");
        }
    }

    #[test]
    fn provider_draft_model_config_is_constructed_in_rust() {
        let model = draft_model(
            &json!({
                "provider":"openai_chat",
                "model":"draft-model",
                "base_url":"https://example.invalid/v1",
                "api_key":"test-only",
                "temperature":0.0,
                "retry_attempts":0
            }),
            None,
        );
        assert!(model.is_ok());
    }

    #[test]
    fn runner_config_loads_provider_draft_model_and_read_only_gate() {
        let config = crate::config::RunnerConfig::from_json(
            r#"{"speculative_draft_model":{"provider":"openai_chat","model":"draft-model"},"speculative_gate":"read_only"}"#,
        );
        assert!(config.speculative_draft_model.is_some());
        assert_eq!(config.speculative_gate, "read_only");
        assert_eq!(config.request_config_error, None);
    }
}
