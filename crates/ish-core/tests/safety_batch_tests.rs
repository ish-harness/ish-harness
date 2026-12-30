#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use async_trait::async_trait;
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use ish_core::{
    barrier::ArtifactBarrierConfig,
    interceptors::GuardrailChecker,
    types::{ModelResponse, ToolCall},
};
use ish_engine::{CoreRunner, GuardrailStages, RunnerConfig, ToolBackend};
use ish_models::{MockModel, ModelBackend};

struct ReadOnlyFixtureTool {
    name: &'static str,
    calls: Arc<AtomicUsize>,
    result: &'static str,
}

#[async_trait]
impl ToolBackend for ReadOnlyFixtureTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "A deterministic read-only test tool"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.result.to_string())
    }
}

fn two_read_only_calls(arguments: serde_json::Value) -> ModelResponse {
    ModelResponse {
        content: None,
        tool_calls: ["read_a", "read_b"]
            .into_iter()
            .map(|name| ToolCall {
                id: format!("call-{name}"),
                name: name.to_string(),
                arguments: arguments.clone(),
            })
            .collect(),
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: Some("fixture".into()),
        model: Some("fixture".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }
}

fn fixture_tools(calls: Arc<AtomicUsize>, result: &'static str) -> Vec<Arc<dyn ToolBackend>> {
    ["read_a", "read_b"]
        .into_iter()
        .map(|name| {
            Arc::new(ReadOnlyFixtureTool {
                name,
                calls: calls.clone(),
                result,
            }) as Arc<dyn ToolBackend>
        })
        .collect()
}

#[tokio::test]
async fn batched_read_only_calls_are_blocked_by_tool_input_guardrails_before_dispatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let runner = CoreRunner::with_config(
        Arc::new(MockModel::new(vec![two_read_only_calls(json!({
            "query": "forbidden-term"
        }))])) as Arc<dyn ModelBackend>,
        fixture_tools(calls.clone(), "safe result"),
        2,
        ArtifactBarrierConfig::default(),
        RunnerConfig {
            guardrails: GuardrailStages {
                tool_input: vec![GuardrailChecker::new(vec![], vec!["forbidden-term".into()])],
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let error = runner
        .run(
            "tr_batch_input_guardrail".into(),
            None,
            "read safely".into(),
        )
        .await
        .unwrap_err();

    assert!(error.starts_with("GuardrailViolationError: tool_input:"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn batched_read_only_results_are_blocked_by_tool_output_guardrails() {
    let calls = Arc::new(AtomicUsize::new(0));
    let runner = CoreRunner::with_config(
        Arc::new(MockModel::new(vec![two_read_only_calls(
            json!({"query": "safe"}),
        )])) as Arc<dyn ModelBackend>,
        fixture_tools(calls.clone(), "forbidden-output"),
        2,
        ArtifactBarrierConfig::default(),
        RunnerConfig {
            guardrails: GuardrailStages {
                tool_output: vec![GuardrailChecker::new(
                    vec![],
                    vec!["forbidden-output".into()],
                )],
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let error = runner
        .run(
            "tr_batch_output_guardrail".into(),
            None,
            "read safely".into(),
        )
        .await
        .unwrap_err();

    assert!(error.starts_with("GuardrailViolationError: tool_output:"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}
