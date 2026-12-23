//! Streamed `token` and `reasoning` events carry the attempt of their model call (`StreamEvent::attempt`).

use crate::barrier::ArtifactBarrierConfig;
use crate::models::{ModelBackend, ModelCallOptions, ModelError, ModelEvent, ModelReply};
use crate::types::{ChatMessage, ModelResponse, StreamEvent};
use crate::{CoreRunner, RunnerConfig};
use serde_json::{json, Value};
use std::sync::Arc;

/// A model whose first attempt is overloaded mid-stream and whose retry answers.
struct OverloadedOnce;

#[async_trait::async_trait]
impl ModelBackend for OverloadedOnce {
    async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
        Err("the model answers through `call`".into())
    }

    async fn call(
        &self,
        _history: &[ChatMessage],
        _tools: &[Value],
        _schema: Option<&Value>,
        _options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        on_event(ModelEvent::Reasoning {
            attempt: 0,
            text: "thinking".into(),
        });
        on_event(ModelEvent::Text {
            attempt: 0,
            text: "half an ans".into(),
        });
        on_event(ModelEvent::Retry {
            attempt: 1,
            reason: "overloaded".into(),
            status: Some(529),
            delay_ms: 0,
            usage: None,
        });
        on_event(ModelEvent::Text {
            attempt: 1,
            text: "the answer".into(),
        });
        let response: ModelResponse = serde_json::from_value(json!({
            "content": "the answer", "tool_calls": [],
            "prompt_tokens": 10, "cached_prompt_tokens": 0, "cache_write_tokens": 0,
            "completion_tokens": 5, "reasoning_tokens": 0, "total_tokens": 15,
            "latency_ms": 0.0, "provider": "mock", "model": "mock",
            "estimated_cost_usd": null
        }))
        .unwrap();
        let mut reply = ModelReply::from_response(response);
        reply.attempt = 1;
        Ok(reply)
    }
}

async fn stream(config: RunnerConfig) -> Vec<(String, Value, Option<u32>)> {
    let runner = CoreRunner::with_config(
        Arc::new(OverloadedOnce),
        vec![],
        3,
        ArtifactBarrierConfig::default(),
        config,
    );
    let mut events: Vec<StreamEvent> = Vec::new();
    let mut on_event = |event: StreamEvent| events.push(event);
    runner
        .run_with_history_streaming("t".into(), None, "go".into(), None, &mut on_event)
        .await
        .unwrap();
    events
        .into_iter()
        .filter(|e| {
            matches!(
                e.event_type.as_str(),
                "token" | "reasoning" | "stream_retry"
            )
        })
        .map(|e| (e.event_type, e.data, e.attempt))
        .collect()
}

#[tokio::test]
async fn token_and_reasoning_events_carry_their_attempt_from_one() {
    assert_eq!(
        stream(RunnerConfig::default()).await,
        vec![
            ("reasoning".to_string(), json!("thinking"), Some(1)),
            ("token".to_string(), json!("half an ans"), Some(1)),
            (
                "stream_retry".to_string(),
                json!({"attempt": 2, "reason": "overloaded", "status": 529, "delay_ms": 0}),
                None
            ),
            ("token".to_string(), json!("the answer"), Some(2)),
        ]
    );
}

#[tokio::test]
async fn guarded_tokens_sent_after_the_reply_carry_the_final_attempt() {
    let mut config = RunnerConfig::default();
    config
        .guardrails
        .output
        .push(crate::interceptors::GuardrailChecker::new(
            vec![],
            vec!["never-said".into()],
        ));
    let events = stream(config).await;
    let tokens: Vec<_> = events.iter().filter(|e| e.0 == "token").collect();
    assert_eq!(
        tokens,
        vec![&("token".to_string(), json!("the answer"), Some(2))]
    );
}

#[test]
fn a_chunk_numbered_by_the_loop_keeps_its_attempt_in_the_session_numbering() {
    let mut attempts = crate::turn_loop::ChunkAttempts::default();
    let numbered = attempts.number(StreamEvent {
        event_type: "token".into(),
        data: json!("x"),
        attempt: Some(3),
        ..Default::default()
    });
    assert_eq!(numbered.data, json!({"text": "x", "attempt": 3}));
}
