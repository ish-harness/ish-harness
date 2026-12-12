use super::{gemini_schema_type, ProviderModel};
use crate::types::ChatMessage;
use reqwest::RequestBuilder;
use serde_json::{json, Value};

impl ProviderModel {
    pub(super) fn build_anthropic_request(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        stream: bool,
    ) -> (String, RequestBuilder) {
        let system = history
            .iter()
            .filter(|message| message.role == "system")
            .filter_map(|message| message.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut messages: Vec<Value> = Vec::new();
        for message in history.iter().filter(|message| message.role != "system") {
            if message.role == "tool" {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.as_deref().unwrap_or(""),
                    "content": message.content.as_deref().unwrap_or("")
                });
                if messages
                    .last()
                    .and_then(|message| message.get("role"))
                    .and_then(Value::as_str)
                    == Some("user")
                {
                    messages.last_mut().unwrap()["content"]
                        .as_array_mut()
                        .unwrap()
                        .push(block);
                } else {
                    messages.push(json!({"role": "user", "content": [block]}));
                }
                continue;
            }

            let role = if message.role == "assistant" {
                "assistant"
            } else {
                "user"
            };
            let mut blocks = Vec::new();
            if let Some(content) = &message.content {
                if !content.is_empty() {
                    blocks.push(json!({"type": "text", "text": content}));
                }
            }
            for call in message.tool_calls.iter().flatten() {
                blocks.push(json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": call.arguments
                }));
            }
            if blocks.is_empty() {
                blocks.push(json!({"type": "text", "text": ""}));
            }
            if messages
                .last()
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str)
                == Some(role)
            {
                messages.last_mut().unwrap()["content"]
                    .as_array_mut()
                    .unwrap()
                    .extend(blocks);
            } else {
                messages.push(json!({"role": role, "content": blocks}));
            }
        }

        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_output_tokens.unwrap_or(4096),
            "messages": messages,
            "temperature": self.temperature,
            "stream": stream
        });
        if !system.is_empty() {
            body["system"] = if self.anthropic_prompt_caching {
                json!([{
                    "type": "text",
                    "text": system,
                    "cache_control": {"type": "ephemeral"}
                }])
            } else {
                json!(system)
            };
        }

        let mut declarations: Vec<_> = tools
            .iter()
            .filter_map(|tool| tool.get("function"))
            .map(|function| {
                json!({
                    "name": function.get("name"),
                    "description": function.get("description").and_then(Value::as_str).unwrap_or(""),
                    "input_schema": function.get("parameters").cloned().map(crate::schema_annotations::strip_provider_annotations).unwrap_or(json!({
                        "type": "object",
                        "properties": {}
                    }))
                })
            })
            .collect();
        if self.anthropic_prompt_caching {
            if let Some(last_tool) = declarations.last_mut() {
                last_tool["cache_control"] = json!({"type": "ephemeral"});
            }
        }
        if !declarations.is_empty() {
            body["tools"] = json!(declarations);
        }

        let endpoint = format!("{}/messages", self.base_url.trim_end_matches('/'));
        let request = self
            .client
            .post(&endpoint)
            .timeout(self.timeout)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        (endpoint, request)
    }

    pub(super) fn build_gemini_request(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        stream: bool,
        schema: Option<&Value>,
    ) -> (String, RequestBuilder) {
        let system = history
            .iter()
            .filter(|message| message.role == "system")
            .filter_map(|message| message.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut contents = Vec::new();
        for message in history.iter().filter(|message| message.role != "system") {
            let role = if message.role == "assistant" {
                "model"
            } else {
                "user"
            };
            let mut parts = Vec::new();
            if message.role == "tool" {
                parts.push(json!({
                    "functionResponse": {
                        "name": message.name.as_deref().unwrap_or("tool"),
                        "response": {"content": message.content.as_deref().unwrap_or("")}
                    }
                }));
            } else {
                if let Some(content) = &message.content {
                    if !content.is_empty() {
                        parts.push(json!({"text": content}));
                    }
                }
                for call in message.tool_calls.iter().flatten() {
                    parts.push(json!({
                        "functionCall": {"name": call.name, "args": call.arguments}
                    }));
                }
            }
            if parts.is_empty() {
                parts.push(json!({"text": ""}));
            }
            contents.push(json!({"role": role, "parts": parts}));
        }

        let mut body = json!({
            "contents": contents,
            "generationConfig": {"temperature": self.temperature},
            "stream": stream
        });
        if let Some(max_tokens) = self.max_output_tokens {
            body["generationConfig"]["maxOutputTokens"] = json!(max_tokens);
        }
        if let Some(schema) = schema.and_then(gemini_schema_type) {
            body["generationConfig"]["responseMimeType"] = json!("application/json");
            body["generationConfig"]["responseSchema"] = schema;
        }
        if !system.is_empty() {
            body["systemInstruction"] = json!({"parts": [{"text": system}]});
        }
        let declarations: Vec<_> = tools
            .iter()
            .filter_map(|tool| tool.get("function"))
            .map(|function| {
                json!({
                    "name": function.get("name"),
                    "description": function.get("description").and_then(Value::as_str).unwrap_or(""),
                    "parameters": function.get("parameters").cloned().map(crate::schema_annotations::strip_provider_annotations).unwrap_or(json!({
                        "type": "OBJECT",
                        "properties": {}
                    }))
                })
            })
            .collect();
        if !declarations.is_empty() {
            body["tools"] = json!([{"functionDeclarations": declarations}]);
        }

        let endpoint = format!(
            "{}/models/{}:{}{}",
            self.base_url.trim_end_matches('/'),
            self.model,
            if stream {
                "streamGenerateContent"
            } else {
                "generateContent"
            },
            if stream { "?alt=sse" } else { "" }
        );
        let request = self
            .client
            .post(&endpoint)
            .timeout(self.timeout)
            .query(&[("key", &self.api_key)])
            .json(&body);
        (endpoint, request)
    }
}
