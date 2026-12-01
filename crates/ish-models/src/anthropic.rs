use super::usage::{anthropic_cache_tokens, anthropic_prompt_tokens};
use crate::types::ToolCall;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct AnthropicStreamState {
    pub content: String,
    pub prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    tools: BTreeMap<usize, (String, String, String)>,
}

impl AnthropicStreamState {
    pub fn handle_event(&mut self, event: &Value, on_chunk: &mut (dyn FnMut(String) + Send)) {
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(usage) = event.pointer("/message/usage") {
                    if let Some(tokens) = anthropic_prompt_tokens(usage) {
                        self.prompt_tokens = tokens;
                    }
                    let (cached, write) = anthropic_cache_tokens(usage);
                    self.cached_prompt_tokens = cached;
                    self.cache_write_tokens = write;
                }
            }
            Some("message_delta") => {
                self.completion_tokens = event
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(self.completion_tokens);
            }
            Some("content_block_start") => {
                let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let block = event.get("content_block").cloned().unwrap_or_default();
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    self.tools.insert(
                        index,
                        (
                            block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            String::new(),
                        ),
                    );
                }
            }
            Some("content_block_delta") => {
                let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = event.get("delta").cloned().unwrap_or_default();
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            self.content.push_str(text);
                            on_chunk(text.to_string());
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                            if let Some(entry) = self.tools.get_mut(&index) {
                                entry.2.push_str(partial);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    pub fn finish(self) -> (String, Vec<ToolCall>, u64, u64, u64, u64) {
        let tools = self
            .tools
            .into_values()
            .map(|(id, name, raw)| ToolCall {
                id,
                name,
                arguments: serde_json::from_str(&raw).unwrap_or_else(|_| json!({})),
            })
            .collect();
        (
            self.content,
            tools,
            self.prompt_tokens,
            self.cached_prompt_tokens,
            self.cache_write_tokens,
            self.completion_tokens,
        )
    }
}
