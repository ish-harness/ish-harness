use super::ModelBackend;
use crate::types::{ChatMessage, ModelResponse};
use async_trait::async_trait;

/// Deterministic FIFO model backend for tests and local examples.
pub struct MockModel {
    responses: parking_lot::Mutex<Vec<ModelResponse>>,
}

impl MockModel {
    pub fn new(responses: Vec<ModelResponse>) -> Self {
        Self {
            responses: parking_lot::Mutex::new(responses),
        }
    }
}

#[async_trait]
impl ModelBackend for MockModel {
    async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
        let mut list = self.responses.lock();
        if !list.is_empty() {
            Ok(list.remove(0))
        } else {
            Ok(ModelResponse {
                content: Some("Default mock response".to_string()),
                tool_calls: vec![],
                prompt_tokens: 10,
                cached_prompt_tokens: 0,
                cache_write_tokens: 0,
                completion_tokens: 5,
                reasoning_tokens: 0,
                total_tokens: 15,
                latency_ms: 0.0,
                provider: Some("mock".into()),
                model: Some("mock".into()),
                estimated_cost_usd: None,
                cost_rate_provenance: None,
            })
        }
    }
}
