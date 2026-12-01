use super::usage::gemini_completion_tokens;
use crate::types::ToolCall;
use serde_json::{json, Value};

#[derive(Default)]
pub(super) struct GeminiStreamState {
    pub content: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub tool_calls: Vec<ToolCall>,
}

impl GeminiStreamState {
    pub fn handle_event(&mut self, event: &Value, on_chunk: &mut (dyn FnMut(String) + Send)) {
        if let Some(candidates) = event.get("candidates").and_then(Value::as_array) {
            for candidate in candidates {
                if let Some(parts) = candidate
                    .pointer("/content/parts")
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            self.content.push_str(text);
                            on_chunk(text.to_string());
                        }
                        if let Some(call) = part.get("functionCall") {
                            self.tool_calls.push(ToolCall {
                                id: format!("call_{}", self.tool_calls.len()),
                                name: call
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                arguments: call.get("args").cloned().unwrap_or(json!({})),
                            });
                        }
                    }
                }
            }
        }
        self.prompt_tokens = event
            .pointer("/usageMetadata/promptTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(self.prompt_tokens);
        if let Some(usage) = event.get("usageMetadata") {
            self.completion_tokens =
                gemini_completion_tokens(usage).unwrap_or(self.completion_tokens);
        }
    }
}
