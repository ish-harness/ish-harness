use super::request_builders::{
    openai_chat_request_body, openai_chat_stream_request_body, openai_json_schema_format,
    OpenAiChatStreamOptions,
};
use super::transport::{send_with_retries, shared_http_client, TransportOptions};
use super::usage::{
    openai_chat_cached_tokens, openai_responses_cached_tokens, provider_reported_cost,
};
use super::{merge_extra_body, ModelBackend, ModelError};
use crate::types::{ChatMessage, ModelResponse, ToolCall};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::HeaderMap;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub struct OpenAIModel {
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub temperature: f64,
    pub reasoning_effort: Option<String>,
    pub max_output_tokens: Option<u32>,
    pub retry_attempts: u32,
    pub(super) timeout: Duration,
    pub client: Client,
    pub(super) transport: TransportOptions,
    pub(super) extra_headers: HeaderMap,
    pub(super) extra_body: Option<Value>,
    pub(super) stream_options_include_usage: Option<bool>,
    pub(super) gateway_config_error: Option<String>,
}

impl OpenAIModel {
    pub fn new(model: String, base_url: String, api_key: String, temperature: f64) -> Self {
        Self {
            model,
            base_url,
            api_key,
            temperature,
            reasoning_effort: None,
            max_output_tokens: None,
            retry_attempts: 3,
            timeout: Duration::from_secs(120),
            client: shared_http_client(),
            transport: TransportOptions::default(),
            extra_headers: HeaderMap::new(),
            extra_body: None,
            stream_options_include_usage: None,
            gateway_config_error: None,
        }
    }

    pub fn with_reasoning_effort(mut self, reasoning_effort: Option<String>) -> Self {
        self.reasoning_effort = reasoning_effort;
        self
    }
}

#[async_trait]
impl ModelBackend for OpenAIModel {
    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.generate_with_tools(history, &[]).await
    }

    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
    ) -> Result<ModelResponse, String> {
        self.generate_with_tools_and_schema(history, tools, None)
            .await
    }

    async fn generate_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
    ) -> Result<ModelResponse, String> {
        self.generate_with_tools_and_schema_model_error(history, tools, schema)
            .await
            .map_err(String::from)
    }

    async fn generate_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
    ) -> Result<ModelResponse, ModelError> {
        if let Some(error) = &self.gateway_config_error {
            return Err(ModelError::Configuration(error.clone()));
        }
        if !self.temperature.is_finite() {
            return Err(ModelError::Configuration(
                "temperature must be finite".into(),
            ));
        }
        if self.max_output_tokens == Some(0) {
            return Err(ModelError::Configuration(
                "max_output_tokens must be greater than zero".into(),
            ));
        }
        let start = Instant::now();
        let url = if self.base_url.ends_with("/chat/completions") {
            self.base_url.clone()
        } else {
            format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
        };

        let mut req_body = openai_chat_request_body(
            &self.model,
            history,
            tools,
            self.temperature,
            self.max_output_tokens,
            self.reasoning_effort.as_deref(),
        );
        merge_extra_body(&mut req_body, self.extra_body.as_ref())?;
        if let Some(format) = schema.and_then(openai_json_schema_format) {
            req_body["response_format"] = format;
        }

        let resp = send_with_retries(
            self.client
                .post(&url)
                .timeout(self.timeout)
                .header("Authorization", format!("Bearer {}", self.api_key))
                .header("api-key", &self.api_key)
                .header("Content-Type", "application/json")
                .headers(self.extra_headers.clone())
                .json(&req_body),
            self.retry_attempts,
            &self.transport,
        )
        .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(ModelError::ProviderResponse {
                status: Some(status.as_u16()),
                message: text,
            });
        }
        let response_headers = resp.headers().clone();

        let resp_json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("JSON parsing error: {e}"))?;

        let choice = &resp_json["choices"][0]["message"];
        let content = choice["content"].as_str().map(|s| s.to_string());
        let mut tool_calls = Vec::new();

        if let Some(tcs) = choice["tool_calls"].as_array() {
            for tc in tcs {
                let id = tc["id"].as_str().unwrap_or("").to_string();
                let name = tc["function"]["name"].as_str().unwrap_or("").to_string();
                let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
                let args: serde_json::Value = serde_json::from_str(args_str).unwrap_or(json!({}));
                tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments: args,
                });
            }
        }

        let usage = &resp_json["usage"];
        let reported_cost = provider_reported_cost(Some(&resp_json), &response_headers)?;
        let p_tok = usage["prompt_tokens"].as_u64().unwrap_or(0);
        let cached_prompt_tokens = openai_chat_cached_tokens(usage);
        let c_tok = usage["completion_tokens"].as_u64().unwrap_or(0);
        let reasoning_tokens = usage
            .pointer("/completion_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        Ok(ModelResponse {
            content,
            tool_calls,
            prompt_tokens: p_tok,
            cached_prompt_tokens,
            cache_write_tokens: 0,
            completion_tokens: c_tok,
            reasoning_tokens,
            total_tokens: p_tok.saturating_add(c_tok),
            latency_ms: start.elapsed().as_secs_f64() * 1000.0,
            provider: Some("openai_chat".into()),
            model: Some(self.model.clone()),
            estimated_cost_usd: reported_cost,
            cost_rate_provenance: None,
        })
    }

    async fn generate_stream_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.generate_stream_with_tools_and_schema(history, tools, None, on_chunk)
            .await
    }

    async fn generate_stream_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.generate_stream_with_tools_and_schema_model_error(history, tools, schema, on_chunk)
            .await
            .map_err(String::from)
    }

    async fn generate_stream_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, ModelError> {
        if let Some(error) = &self.gateway_config_error {
            return Err(ModelError::Configuration(error.clone()));
        }
        if self.max_output_tokens == Some(0) {
            return Err(ModelError::Configuration(
                "max_output_tokens must be greater than zero".into(),
            ));
        }
        let start = Instant::now();
        let url = if self.base_url.ends_with("/chat/completions") {
            self.base_url.clone()
        } else {
            format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
        };
        let mut body = openai_chat_stream_request_body(
            &self.model,
            history,
            tools,
            self.temperature,
            OpenAiChatStreamOptions {
                max_output_tokens: self.max_output_tokens,
                base_url: &self.base_url,
                extra_body: self.extra_body.as_ref(),
                include_usage: self.stream_options_include_usage,
                reasoning_effort: self.reasoning_effort.as_deref(),
            },
        )?;
        if let Some(format) = schema.and_then(openai_json_schema_format) {
            body["response_format"] = format;
        }
        let response = send_with_retries(
            self.client
                .post(&url)
                .timeout(self.timeout)
                .header("Authorization", format!("Bearer {}", self.api_key))
                .header("api-key", &self.api_key)
                .header("Content-Type", "application/json")
                .headers(self.extra_headers.clone())
                .json(&body),
            self.retry_attempts,
            &self.transport,
        )
        .await?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(ModelError::ProviderResponse {
                status: Some(status.as_u16()),
                message: text,
            });
        }

        let response_headers = response.headers().clone();
        let mut reported_cost = provider_reported_cost(None, &response_headers)?;
        let mut stream = response.bytes_stream();
        let mut buffer = String::new();
        let mut content = String::new();
        let mut tool_parts: std::collections::BTreeMap<usize, (String, String, String)> =
            Default::default();
        let (
            mut prompt_tokens,
            mut cached_prompt_tokens,
            mut completion_tokens,
            mut reasoning_tokens,
        ) = (0, 0, 0, 0);
        let mut finished = false;
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| format!("Model stream error: {e}"))?;
            buffer.push_str(&String::from_utf8_lossy(&bytes));
            let max_line_bytes = self.transport.sse_max_line_bytes();
            if buffer.find('\n').unwrap_or(buffer.len()) > max_line_bytes {
                return Err(format!(
                    "SSE line exceeded maximum buffer size ({max_line_bytes} bytes)"
                )
                .into());
            }
            while let Some(newline) = buffer.find('\n') {
                let line = buffer.drain(..=newline).collect::<String>();
                let line = line.trim();
                let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                    continue;
                };
                if data == "[DONE]" {
                    finished = true;
                    break;
                }
                let Ok(event) = serde_json::from_str::<serde_json::Value>(data) else {
                    continue;
                };
                if let Some(cost) = provider_reported_cost(Some(&event), &HeaderMap::new())? {
                    reported_cost = Some(cost);
                }
                if let Some(error) = event.get("error") {
                    return Err(format!("Provider stream error: {error}").into());
                }
                if event.get("type").and_then(serde_json::Value::as_str) == Some("error") {
                    return Err(format!("Provider stream error: {event}").into());
                }
                if let Some(usage) = event.get("usage") {
                    prompt_tokens = usage
                        .get("prompt_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(prompt_tokens);
                    completion_tokens = usage
                        .get("completion_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(completion_tokens);
                    reasoning_tokens = usage
                        .pointer("/completion_tokens_details/reasoning_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(reasoning_tokens);
                    cached_prompt_tokens = openai_chat_cached_tokens(usage);
                }
                let Some(delta) = event.pointer("/choices/0/delta") else {
                    continue;
                };
                if let Some(text) = delta.get("content").and_then(serde_json::Value::as_str) {
                    content.push_str(text);
                    on_chunk(text.to_string());
                }
                if let Some(calls) = delta
                    .get("tool_calls")
                    .and_then(serde_json::Value::as_array)
                {
                    for call in calls {
                        let index = call
                            .get("index")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0) as usize;
                        let parts = tool_parts
                            .entry(index)
                            .or_insert_with(|| (String::new(), String::new(), String::new()));
                        if let Some(id) = call.get("id").and_then(serde_json::Value::as_str) {
                            parts.0.push_str(id);
                        }
                        if let Some(name) = call
                            .pointer("/function/name")
                            .and_then(serde_json::Value::as_str)
                        {
                            parts.1.push_str(name);
                        }
                        if let Some(args) = call
                            .pointer("/function/arguments")
                            .and_then(serde_json::Value::as_str)
                        {
                            parts.2.push_str(args);
                        }
                    }
                }
            }
            if finished {
                break;
            }
        }
        let tool_calls = tool_parts
            .into_values()
            .map(|(id, name, raw)| ToolCall {
                id,
                name,
                arguments: serde_json::from_str(&raw).unwrap_or_else(|_| json!({})),
            })
            .collect::<Vec<_>>();
        Ok(ModelResponse {
            content: Some(content),
            tool_calls,
            prompt_tokens,
            cached_prompt_tokens,
            cache_write_tokens: 0,
            completion_tokens,
            reasoning_tokens,
            total_tokens: prompt_tokens.saturating_add(completion_tokens),
            latency_ms: start.elapsed().as_secs_f64() * 1000.0,
            provider: Some("openai_chat".into()),
            model: Some(self.model.clone()),
            estimated_cost_usd: reported_cost,
            cost_rate_provenance: None,
        })
    }
}

pub(crate) fn temperature_unsupported(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    ["gpt-5", "o1", "o3", "o4"]
        .iter()
        .any(|prefix| model.contains(prefix))
}

/// Whether a model accepts a non-default sampling temperature through its
/// chat-completions API. GPT-5 and reasoning model APIs reject the parameter.
pub fn model_supports_temperature(model: &str) -> bool {
    !temperature_unsupported(model)
}

#[derive(Default)]
pub struct OpenAIResponsesStreamState {
    pub content: String,
    pub prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub completion_tokens: u64,
    tools: BTreeMap<String, (String, String, String)>,
}

impl OpenAIResponsesStreamState {
    pub fn handle_event(
        &mut self,
        sse_event: &str,
        event: &Value,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) {
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(sse_event);
        match kind {
            "response.output_text.delta" => {
                if let Some(text) = event.get("delta").and_then(Value::as_str) {
                    self.content.push_str(text);
                    on_chunk(text.to_string());
                }
            }
            "response.output_item.added" => {
                if let Some(item) = event.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let key = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        self.tools.insert(
                            key,
                            (
                                item.get("call_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                item.get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                item.get("arguments")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            ),
                        );
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let key = event
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                self.tools
                    .entry(key)
                    .or_insert_with(|| (String::new(), String::new(), String::new()))
                    .2
                    .push_str(delta);
            }
            "response.completed" => {
                self.prompt_tokens = event
                    .pointer("/response/usage/input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(self.prompt_tokens);
                self.cached_prompt_tokens = event
                    .pointer("/response/usage")
                    .map(openai_responses_cached_tokens)
                    .unwrap_or(self.cached_prompt_tokens);
                self.completion_tokens = event
                    .pointer("/response/usage/output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(self.completion_tokens);
            }
            _ => {}
        }
    }

    pub fn finish(self) -> (String, Vec<ToolCall>, u64, u64, u64) {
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
            self.completion_tokens,
        )
    }
}
