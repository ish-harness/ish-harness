//! Shared fixtures: the scripted stub server, per-provider SSE bodies and model builders.
#![allow(dead_code)]

#[path = "../../../ish-testkit/src/stub_server.rs"]
pub mod stub_server;

use ish_models::{
    ModelCallOptions, ModelEvent, ModelReply, ProviderModel, RetryClock, TransportOptions,
};
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
pub use stub_server::{sse_frame, Reply, StubServer};

/// A clock that records sleeps instead of waiting; jitter is fixed.
#[derive(Debug)]
pub struct FakeClock {
    pub sleeps: Mutex<Vec<Duration>>,
    pub now: SystemTime,
    pub jitter: f64,
}

impl FakeClock {
    pub fn new(jitter: f64) -> Arc<Self> {
        Arc::new(Self {
            sleeps: Mutex::new(Vec::new()),
            now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            jitter,
        })
    }

    pub fn recorded(&self) -> Vec<f64> {
        self.sleeps
            .lock()
            .unwrap()
            .iter()
            .map(Duration::as_secs_f64)
            .collect()
    }
}

impl RetryClock for FakeClock {
    fn now(&self) -> SystemTime {
        self.now
    }
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.sleeps.lock().unwrap().push(duration);
        Box::pin(async {})
    }
    fn jitter(&self) -> f64 {
        self.jitter
    }
}

pub fn model(provider: &str, name: &str, server: &StubServer) -> ProviderModel {
    let base = match provider {
        "openai_chat" | "openai_responses" => format!("{}/v1", server.url()),
        "anthropic" => format!("{}/v1", server.url()),
        _ => format!("{}/v1beta", server.url()),
    };
    ProviderModel::new(provider.into(), name.into(), base, "test-key".into(), None)
}

pub fn with_clock(model: ProviderModel, clock: &Arc<FakeClock>) -> ProviderModel {
    model.with_transport_options(TransportOptions::default().with_clock(clock.clone()))
}

pub async fn run(
    model: &ProviderModel,
    history: &[ish_data_plane::types::ChatMessage],
    tools: &[Value],
    options: &ModelCallOptions,
) -> (Result<ModelReply, ish_models::ModelError>, Vec<ModelEvent>) {
    use ish_models::ModelBackend;
    let mut events = Vec::new();
    let result = model
        .call(history, tools, None, options, &mut |event| {
            events.push(event)
        })
        .await;
    (result, events)
}

pub fn user(text: &str) -> ish_data_plane::types::ChatMessage {
    ish_data_plane::types::ChatMessage::user(text)
}

pub fn tool_def(name: &str) -> Value {
    json!({"type":"function","function":{"name":name,"description":"d","parameters":{"type":"object","properties":{"x":{"type":"string"}}}}})
}

// ----- per-provider SSE bodies -----

pub fn chat_stop(text: &str) -> Reply {
    Reply::sse(vec![
        sse_frame(
            None,
            &json!({"choices":[{"delta":{"content":text}}]}).to_string(),
        ),
        sse_frame(
            None,
            &json!({"choices":[{"delta":{},"finish_reason":"stop"}]}).to_string(),
        ),
        sse_frame(
            None,
            &json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":3}}).to_string(),
        ),
        sse_frame(None, "[DONE]"),
    ])
}

pub fn chat_chunks(deltas: Vec<Value>, finish: &str, usage: Option<Value>) -> Reply {
    let mut frames: Vec<Vec<u8>> = deltas
        .into_iter()
        .map(|delta| sse_frame(None, &json!({"choices":[{"delta":delta}]}).to_string()))
        .collect();
    frames.push(sse_frame(
        None,
        &json!({"choices":[{"delta":{},"finish_reason":finish}]}).to_string(),
    ));
    if let Some(usage) = usage {
        frames.push(sse_frame(
            None,
            &json!({"choices":[],"usage":usage}).to_string(),
        ));
    }
    frames.push(sse_frame(None, "[DONE]"));
    Reply::sse(frames)
}

pub fn anthropic_stop(text: &str) -> Reply {
    Reply::sse(vec![
        sse_frame(Some("message_start"), &json!({"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":4,"cache_creation_input_tokens":2,"output_tokens":1}}}).to_string()),
        sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}).to_string()),
        sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}).to_string()),
        sse_frame(Some("content_block_stop"), &json!({"type":"content_block_stop","index":0}).to_string()),
        sse_frame(Some("message_delta"), &json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}).to_string()),
        sse_frame(Some("message_stop"), &json!({"type":"message_stop"}).to_string()),
    ])
}

pub fn responses_stop(text: &str) -> Reply {
    Reply::sse(vec![
        sse_frame(Some("response.output_text.delta"), &json!({"type":"response.output_text.delta","delta":text}).to_string()),
        sse_frame(Some("response.completed"), &json!({"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":4,"output_tokens_details":{"reasoning_tokens":2}},"output":[]}}).to_string()),
    ])
}

pub fn gemini_stop(text: &str) -> Reply {
    Reply::sse(vec![sse_frame(
        None,
        &json!({"candidates":[{"content":{"parts":[{"text":text}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":3,"thoughtsTokenCount":2}}).to_string(),
    )])
}

/// A reply of the provider's family that ends without its terminal event.
pub fn broken(provider: &str, text: &str) -> Reply {
    match provider {
        "openai_chat" => Reply::sse_broken(vec![sse_frame(None, &json!({"choices":[{"delta":{"content":text}}]}).to_string())]),
        "anthropic" => Reply::sse_broken(vec![
            sse_frame(Some("message_start"), &json!({"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":1}}}).to_string()),
            sse_frame(Some("content_block_start"), &json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}).to_string()),
            sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}).to_string()),
        ]),
        "openai_responses" => Reply::sse_broken(vec![sse_frame(Some("response.output_text.delta"), &json!({"type":"response.output_text.delta","delta":text}).to_string())]),
        _ => Reply::sse_broken(vec![sse_frame(None, &json!({"candidates":[{"content":{"parts":[{"text":text}]}}]}).to_string())]),
    }
}

/// A "no terminal event" stream that ENDS cleanly (complete chunked body).
pub fn ended_without_terminal(provider: &str, text: &str) -> Reply {
    match provider {
        "openai_chat" => Reply::sse(vec![sse_frame(None, &json!({"choices":[{"delta":{"content":text}}]}).to_string())]),
        "anthropic" => Reply::sse(vec![sse_frame(Some("content_block_delta"), &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}).to_string())]),
        "openai_responses" => Reply::sse(vec![sse_frame(Some("response.output_text.delta"), &json!({"type":"response.output_text.delta","delta":text}).to_string())]),
        _ => Reply::sse(vec![sse_frame(None, &json!({"candidates":[{"content":{"parts":[{"text":text}]}}]}).to_string())]),
    }
}

pub fn ok_for(provider: &str, text: &str) -> Reply {
    match provider {
        "openai_chat" => chat_stop(text),
        "anthropic" => anthropic_stop(text),
        "openai_responses" => responses_stop(text),
        _ => gemini_stop(text),
    }
}

pub const PROVIDERS: [(&str, &str); 4] = [
    ("openai_chat", "gpt-4.1"),
    ("openai_responses", "gpt-4.1"),
    ("anthropic", "claude-sonnet-4-5"),
    ("gemini", "gemini-2.5-flash"),
];
