pub(crate) use crate as models;
pub(crate) use ish_data_plane::types;

use crate::types::{ChatMessage, CostRateProvenance, ModelResponse, ToolCall};
use async_trait::async_trait;
use reqwest::header::HeaderMap;
use reqwest::{Client, RequestBuilder};
use serde_json::json;
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT_MODEL_OBSERVER_CALL_ID: AtomicU64 = AtomicU64::new(1);

pub mod cascade;
pub mod config;
pub mod decisions;
pub mod gateway;
pub mod host;
pub mod mock;
mod provider_requests;
mod provider_responses;
pub mod providers;
mod request_builders;
pub mod schema_annotations;
pub mod transport;
pub mod usage;
pub use cascade::ModelCascade;
pub use config::model_backend_from_config;
pub use decisions::{
    decide_from_args, decide_from_args_async, DecisionAnswer, DecisionQuestion, DecisionResponse,
    DecisionsClient,
};
pub use host::{HostModelBackend, HostModelCallback, HostModelRequest};
pub use mock::MockModel;

/// Build a text content block with an ephemeral prompt-cache hint.
pub fn mark_prompt_cacheable(content: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "text",
        "text": content,
        "cache_control": {"type": "ephemeral"}
    })
}

use provider_responses::{parse_anthropic_response, parse_gemini_response};
use request_builders::{gemini_schema_type, openai_json_schema_format};
pub use transport::TransportOptions;
use transport::{parse_gateway_headers, send_with_retries, shared_http_client};
use usage::{
    anthropic_cache_tokens, anthropic_prompt_tokens, gemini_completion_tokens,
    openai_responses_cached_tokens, provider_reported_cost,
};

/// Typed model-layer failure. Public `ModelBackend` methods continue exposing
/// strings for compatibility; the cascade uses this form internally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelError {
    Configuration(String),
    RequestTransport(String),
    ProviderResponse {
        status: Option<u16>,
        message: String,
    },
    InvalidProviderAccounting(String),
    Other(String),
}

impl ModelError {
    fn from_legacy(message: String) -> Self {
        if let Some(message) = message.strip_prefix("ProviderReportedCostError: ") {
            return Self::InvalidProviderAccounting(message.to_string());
        }
        if let Some(rest) = message.strip_prefix("Model API error (") {
            if let Some((status, detail)) = rest.split_once("): ") {
                if let Ok(status) = status.parse::<u16>() {
                    return Self::ProviderResponse {
                        status: Some(status),
                        message: detail.to_string(),
                    };
                }
            }
        }
        Self::Other(message)
    }

    fn is_terminal_for_cascade(&self) -> bool {
        match self {
            Self::InvalidProviderAccounting(_) => true,
            Self::ProviderResponse {
                status: Some(status),
                ..
            } => (400..500).contains(status) && !matches!(*status, 408 | 409 | 425 | 429),
            Self::Configuration(_)
            | Self::RequestTransport(_)
            | Self::ProviderResponse { .. }
            | Self::Other(_) => false,
        }
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Configuration(message) => {
                if message.starts_with("ModelConfigurationError:")
                    || message.starts_with("CostConfigurationError:")
                {
                    formatter.write_str(message)
                } else {
                    write!(formatter, "ModelConfigurationError: {message}")
                }
            }
            Self::RequestTransport(message) => write!(formatter, "HTTP request error: {message}"),
            Self::ProviderResponse {
                status: Some(status),
                message,
            } => write!(formatter, "Model API error ({status}): {message}"),
            Self::ProviderResponse {
                status: None,
                message,
            } => write!(formatter, "Model response error: {message}"),
            Self::InvalidProviderAccounting(message) => {
                write!(formatter, "ProviderReportedCostError: {message}")
            }
            Self::Other(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ModelError {}

impl From<String> for ModelError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<ModelError> for String {
    fn from(error: ModelError) -> Self {
        error.to_string()
    }
}

pub(crate) fn merge_extra_body(body: &mut Value, extra_body: Option<&Value>) -> Result<(), String> {
    let Some(extra_body) = extra_body else {
        return Ok(());
    };
    let extra = extra_body
        .as_object()
        .ok_or_else(|| "ModelConfigurationError: extra_body must be a JSON object".to_string())?;
    let body_object = body.as_object_mut().ok_or_else(|| {
        "ModelConfigurationError: generated provider request body must be a JSON object".to_string()
    })?;
    for (key, value) in extra {
        if key == "stream_options" {
            let options = value.as_object().ok_or_else(|| {
                "ModelConfigurationError: extra_body.stream_options must be a JSON object"
                    .to_string()
            })?;
            let existing = body_object
                .entry(key.clone())
                .or_insert_with(|| Value::Object(Default::default()));
            let existing = existing.as_object_mut().ok_or_else(|| {
                "ModelConfigurationError: generated stream_options must be a JSON object"
                    .to_string()
            })?;
            for (option, option_value) in options {
                existing.insert(option.clone(), option_value.clone());
            }
        } else if body_object.contains_key(key) {
            return Err(format!(
                "ModelConfigurationError: extra_body cannot override provider request field '{key}'"
            ));
        } else {
            body_object.insert(key.clone(), value.clone());
        }
    }
    Ok(())
}

#[async_trait]
pub trait ModelBackend: Send + Sync {
    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String>;
    /// Internal typed companion used by the Rust cascade. Existing backends
    /// remain source-compatible and their string failures are treated as opaque.
    async fn generate_model_error(
        &self,
        history: &[ChatMessage],
    ) -> Result<ModelResponse, ModelError> {
        self.generate(history)
            .await
            .map_err(ModelError::from_legacy)
    }
    /// Describe every rate source that may be used for a turn. `AgentFallback`
    /// means the runner's configured rates apply; a provider-specific estimate
    /// must carry its own provenance and cannot silently borrow the fallback.
    fn cost_rate_requirements(&self) -> Vec<CostRateRequirement> {
        vec![CostRateRequirement::AgentFallback]
    }
    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        _tools: &[serde_json::Value],
    ) -> Result<ModelResponse, String> {
        self.generate(history).await
    }

    /// Generate with an optional JSON Schema. The default preserves existing
    /// custom-backend behavior; provider adapters may apply native constraints.
    async fn generate_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        _schema: Option<&serde_json::Value>,
    ) -> Result<ModelResponse, String> {
        self.generate_with_tools(history, tools).await
    }

    async fn generate_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
    ) -> Result<ModelResponse, ModelError> {
        self.generate_with_tools_and_schema(history, tools, schema)
            .await
            .map_err(ModelError::from_legacy)
    }

    async fn generate_stream_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        let response = self.generate_with_tools(history, tools).await?;
        if let Some(content) = response.content.as_ref() {
            if !content.is_empty() {
                on_chunk(content.clone());
            }
        }
        Ok(response)
    }

    async fn generate_stream_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        _schema: Option<&serde_json::Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.generate_stream_with_tools(history, tools, on_chunk)
            .await
    }

    async fn generate_stream_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, ModelError> {
        self.generate_stream_with_tools_and_schema(history, tools, schema, on_chunk)
            .await
            .map_err(ModelError::from_legacy)
    }
}

#[derive(Debug, Clone)]
pub enum CostRateRequirement {
    AgentFallback,
    ProviderSpecific(Option<CostRateProvenance>),
}

pub trait ModelObserver: Send + Sync {
    fn before_generate(&self, history: &[ChatMessage]) -> Result<(), String>;
    fn after_generate(&self, response: &ModelResponse) -> Result<(), String>;

    fn before_generate_call(&self, _call_id: u64, history: &[ChatMessage]) -> Result<(), String> {
        self.before_generate(history)
    }

    fn after_generate_call(&self, _call_id: u64, response: &ModelResponse) -> Result<(), String> {
        self.after_generate(response)
    }

    fn error_generate_call(&self, _call_id: u64, _error: &ModelError) -> Result<(), String> {
        Ok(())
    }
}

pub mod anthropic;
pub mod gemini;
pub mod openai;
pub mod sse;

use anthropic::AnthropicStreamState;
use gemini::GeminiStreamState;
pub(crate) use openai::temperature_unsupported;
use openai::OpenAIResponsesStreamState;
pub use openai::{model_supports_temperature, OpenAIModel};
use sse::for_each_sse_event;

/// Provider protocol adapter used by language bindings. It keeps HTTP request
/// and response semantics in Rust while bindings provide only configuration.
pub struct ProviderModel {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub temperature: f64,
    pub reasoning_effort: Option<String>,
    /// Whether the provider may retain Responses API data for this request.
    /// Defaults to `false` so requests remain stateless.
    pub store: bool,
    pub max_output_tokens: Option<u32>,
    pub retry_attempts: u32,
    prompt_cost_per_million_tokens: Option<f64>,
    completion_cost_per_million_tokens: Option<f64>,
    cached_prompt_cost_per_million_tokens: Option<f64>,
    cache_write_cost_per_million_tokens: Option<f64>,
    anthropic_prompt_caching: bool,
    cost_rate_provenance: Option<CostRateProvenance>,
    cost_rate_config_error: Option<String>,
    timeout: Duration,
    client: Client,
    transport: TransportOptions,
    openai: Option<OpenAIModel>,
    observer: Option<std::sync::Arc<dyn ModelObserver>>,
    extra_headers: HeaderMap,
    extra_body: Option<Value>,
    stream_options_include_usage: Option<bool>,
    gateway_config_error: Option<String>,
}

impl ProviderModel {
    pub fn new(
        provider: String,
        model: String,
        base_url: String,
        api_key: String,
        temperature: f64,
    ) -> Self {
        let openai = (provider == "openai_chat").then(|| {
            OpenAIModel::new(
                model.clone(),
                base_url.clone(),
                api_key.clone(),
                temperature,
            )
        });
        Self {
            provider,
            model,
            base_url,
            api_key,
            temperature,
            reasoning_effort: None,
            store: false,
            max_output_tokens: None,
            retry_attempts: 3,
            prompt_cost_per_million_tokens: None,
            completion_cost_per_million_tokens: None,
            cached_prompt_cost_per_million_tokens: None,
            cache_write_cost_per_million_tokens: None,
            anthropic_prompt_caching: false,
            cost_rate_provenance: None,
            cost_rate_config_error: None,
            timeout: Duration::from_secs(120),
            client: shared_http_client(),
            transport: TransportOptions::default(),
            openai,
            observer: None,
            extra_headers: HeaderMap::new(),
            extra_body: None,
            stream_options_include_usage: None,
            gateway_config_error: None,
        }
    }

    pub fn with_reasoning_effort(mut self, reasoning_effort: Option<String>) -> Self {
        self.reasoning_effort = reasoning_effort.clone();
        if let Some(openai) = self.openai.take() {
            self.openai = Some(openai.with_reasoning_effort(reasoning_effort));
        }
        self
    }

    /// Configure Responses API server-side storage. This is disabled by
    /// default and is only meaningful for the `openai_responses` provider.
    pub fn with_store(mut self, store: bool) -> Self {
        self.store = store;
        if store && self.provider != "openai_responses" {
            self.gateway_config_error.get_or_insert_with(|| {
                "ModelConfigurationError: store is supported only by openai_responses".into()
            });
        }
        self
    }

    /// Configure OpenAI-compatible gateway extensions. JSON values are validated
    /// here and retained as configuration; request construction remains in Rust.
    pub fn with_gateway_options(
        mut self,
        extra_headers: Option<&Value>,
        extra_body: Option<&Value>,
        stream_options_include_usage: Option<bool>,
    ) -> Self {
        let extra_headers = extra_headers.filter(|value| !value.is_null());
        let extra_body = extra_body.filter(|value| !value.is_null());
        let headers = parse_gateway_headers(extra_headers);
        let extra_body_error = extra_body.and_then(|body| {
            let object = body.as_object();
            let Some(object) = object else {
                return Some("ModelConfigurationError: extra_body must be a JSON object".into());
            };
            if object.get("stream_options").is_some_and(|value| !value.is_object()) {
                return Some("ModelConfigurationError: extra_body.stream_options must be a JSON object".into());
            }
            let protected = match self.provider.as_str() {
                "openai_chat" => &["model", "messages", "temperature", "max_completion_tokens", "stream", "tools"][..],
                "openai_responses" => &["model", "input", "max_output_tokens", "stream", "tools", "store"][..],
                _ => &[][..],
            };
            object.keys().find(|key| protected.contains(&key.as_str())).map(|key| {
                format!("ModelConfigurationError: extra_body cannot override provider request field '{key}'")
            })
        });
        let error = headers.as_ref().err().cloned().or(extra_body_error).or_else(|| {
            if extra_body.is_some() && !matches!(self.provider.as_str(), "openai_chat" | "openai_responses") {
                Some("ModelConfigurationError: extra_body is supported only by OpenAI-compatible providers".into())
            } else if stream_options_include_usage.is_some() && self.provider != "openai_chat" {
                Some("ModelConfigurationError: stream_options_include_usage is supported only by openai_chat".into())
            } else {
                None
            }
        }).or(self.gateway_config_error.clone());
        self.extra_headers = headers.unwrap_or_default();
        self.extra_body = extra_body.cloned();
        self.stream_options_include_usage = stream_options_include_usage;
        self.gateway_config_error = error;
        if let Some(openai) = &mut self.openai {
            openai.extra_headers = self.extra_headers.clone();
            openai.extra_body = self.extra_body.clone();
            openai.stream_options_include_usage = stream_options_include_usage;
            openai.gateway_config_error = self.gateway_config_error.clone();
        }
        self
    }

    /// Enable explicit cache breakpoints for Anthropic's stable tool and
    /// system prompt prefixes.
    pub fn with_anthropic_prompt_caching(mut self, enabled: bool) -> Self {
        if enabled && self.provider != "anthropic" {
            self.gateway_config_error.get_or_insert_with(|| {
                "ModelConfigurationError: anthropic_prompt_caching is supported only by the Anthropic provider".into()
            });
            self.anthropic_prompt_caching = false;
        } else {
            self.anthropic_prompt_caching = enabled;
        }
        self
    }

    pub fn with_observer(mut self, observer: std::sync::Arc<dyn ModelObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn with_timeout_seconds(mut self, seconds: f64) -> Self {
        let timeout = Duration::from_secs_f64(if seconds.is_finite() {
            seconds.clamp(0.1, 86_400.0)
        } else {
            120.0
        });
        self.timeout = timeout;
        if let Some(openai) = &mut self.openai {
            openai.timeout = timeout;
        }
        self
    }

    /// Set the provider transport settings (connect timeout, retry backoff, SSE line limit).
    pub fn with_transport_options(mut self, transport: TransportOptions) -> Self {
        self.client = transport.client();
        self.transport = transport;
        if let Some(openai) = &mut self.openai {
            openai.client = self.client.clone();
            openai.transport = transport;
        }
        self
    }

    /// Set the number of retries after the initial provider request (0–10).
    pub fn with_retry_attempts(mut self, attempts: u32) -> Self {
        self.retry_attempts = attempts.min(10);
        if let Some(openai) = &mut self.openai {
            openai.retry_attempts = self.retry_attempts;
        }
        self
    }

    /// Set a provider output-token limit. `None` preserves provider defaults.
    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<u32>) -> Self {
        self.max_output_tokens = max_output_tokens;
        if max_output_tokens == Some(0) {
            self.gateway_config_error.get_or_insert_with(|| {
                "ModelConfigurationError: max_output_tokens must be a positive 32-bit integer"
                    .into()
            });
        }
        if let Some(openai) = &mut self.openai {
            openai.max_output_tokens = max_output_tokens;
        }
        self
    }

    /// Preserve integer limits from host bindings and validate them in Rust.
    pub fn with_max_output_tokens_i64(mut self, max_output_tokens: Option<i64>) -> Self {
        match max_output_tokens {
            Some(value) if value <= 0 || value > u32::MAX as i64 => {
                self.gateway_config_error.get_or_insert_with(|| {
                    "ModelConfigurationError: max_output_tokens must be a positive 32-bit integer".into()
                });
                self
            }
            Some(value) => self.with_max_output_tokens(Some(value as u32)),
            None => self,
        }
    }

    /// Set optional model-specific estimated rates in USD per million tokens.
    pub fn with_cost_rates(mut self, prompt: Option<f64>, completion: Option<f64>) -> Self {
        let invalid_prompt = prompt.is_some_and(|value| !value.is_finite() || value < 0.0);
        let invalid_completion = completion.is_some_and(|value| !value.is_finite() || value < 0.0);
        self.cost_rate_config_error = match (invalid_prompt, invalid_completion) {
            (false, false) => None,
            (true, true) => {
                Some("prompt and completion cost rates must be finite and non-negative".into())
            }
            (true, false) => Some("prompt cost rate must be finite and non-negative".into()),
            (false, true) => Some("completion cost rate must be finite and non-negative".into()),
        };
        self.prompt_cost_per_million_tokens = prompt.filter(|v| v.is_finite() && *v >= 0.0);
        self.completion_cost_per_million_tokens = completion.filter(|v| v.is_finite() && *v >= 0.0);
        self
    }

    /// Configure separate USD-per-million rates for cache reads and writes.
    /// A missing rate means costs for that token class cannot be estimated.
    pub fn with_cache_cost_rates(
        mut self,
        cached_prompt: Option<f64>,
        cache_write: Option<f64>,
    ) -> Self {
        let invalid_cached = cached_prompt.is_some_and(|value| !value.is_finite() || value < 0.0);
        let invalid_write = cache_write.is_some_and(|value| !value.is_finite() || value < 0.0);
        self.cost_rate_config_error = match (invalid_cached, invalid_write) {
            (false, false) => self.cost_rate_config_error,
            (true, true) => Some(
                "cached prompt and cache write cost rates must be finite and non-negative".into(),
            ),
            (true, false) => Some("cached prompt cost rate must be finite and non-negative".into()),
            (false, true) => Some("cache write cost rate must be finite and non-negative".into()),
        };
        self.cached_prompt_cost_per_million_tokens =
            cached_prompt.filter(|value| value.is_finite() && *value >= 0.0);
        self.cache_write_cost_per_million_tokens =
            cache_write.filter(|value| value.is_finite() && *value >= 0.0);
        self
    }

    pub fn with_cost_rate_provenance(mut self, provenance: Option<CostRateProvenance>) -> Self {
        self.cost_rate_provenance = provenance;
        self
    }

    fn has_provider_cost_rates(&self) -> bool {
        self.prompt_cost_per_million_tokens.is_some()
            && self.completion_cost_per_million_tokens.is_some()
    }

    fn annotate_response(&self, response: &mut ModelResponse) {
        response.provider = Some(self.provider.clone());
        response.model = Some(self.model.clone());
        if response.estimated_cost_usd.is_none() {
            response.estimated_cost_usd = self.estimated_cost(
                response.prompt_tokens,
                response.cached_prompt_tokens,
                response.cache_write_tokens,
                response.completion_tokens,
            );
            response.cost_rate_provenance = response
                .estimated_cost_usd
                .and(self.cost_rate_provenance.clone());
        } else {
            response.cost_rate_provenance = None;
        }
    }

    fn estimated_cost(
        &self,
        prompt_tokens: u64,
        cached_prompt_tokens: u64,
        cache_write_tokens: u64,
        completion_tokens: u64,
    ) -> Option<f64> {
        let base_prompt_tokens =
            prompt_tokens.saturating_sub(cached_prompt_tokens.saturating_add(cache_write_tokens));
        let cached_prompt_cost = if cached_prompt_tokens == 0 {
            0.0
        } else {
            cached_prompt_tokens as f64 * self.cached_prompt_cost_per_million_tokens?
        };
        let cache_write_cost = if cache_write_tokens == 0 {
            0.0
        } else {
            cache_write_tokens as f64 * self.cache_write_cost_per_million_tokens?
        };
        let prompt_cost = base_prompt_tokens as f64 * self.prompt_cost_per_million_tokens?
            + cached_prompt_cost
            + cache_write_cost;
        Some(
            (prompt_cost + completion_tokens as f64 * self.completion_cost_per_million_tokens?)
                / 1_000_000.0,
        )
    }
}

impl ProviderModel {
    #[cfg(test)]
    fn build_provider_request(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        stream: bool,
    ) -> Result<(String, RequestBuilder), String> {
        self.build_provider_request_with_schema(history, tools, stream, None)
    }

    fn build_provider_request_with_schema(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        stream: bool,
        schema: Option<&Value>,
    ) -> Result<(String, RequestBuilder), String> {
        let (url, request) = match self.provider.as_str() {
            "anthropic" => self.build_anthropic_request(history, tools, stream),
            "gemini" => self.build_gemini_request(history, tools, stream, schema),
            "openai_responses" => {
                let mut input = Vec::new();
                for message in history {
                    if message.role != "tool" {
                        if let Some(content) = &message.content {
                            input.push(json!({"role":message.role, "content":content}));
                        }
                    }
                    for call in message.tool_calls.iter().flatten() {
                        input.push(json!({"type":"function_call", "call_id":call.id, "name":call.name, "arguments":call.arguments.to_string()}));
                    }
                    if message.role == "tool" {
                        input.push(json!({"type":"function_call_output", "call_id":message.tool_call_id.as_deref().unwrap_or(""), "output":message.content.as_deref().unwrap_or("")}));
                    }
                }
                let mut body =
                    json!({"model":self.model, "input":input, "stream":stream, "store":self.store});
                if let Some(effort) = self.reasoning_effort.as_deref() {
                    body["reasoning"] = json!({"effort": effort});
                }
                if let Some(max_tokens) = self.max_output_tokens {
                    body["max_output_tokens"] = json!(max_tokens);
                }
                if let Some(format) = schema.and_then(openai_json_schema_format) {
                    body["text"]["format"] = json!({
                        "type": "json_schema",
                        "name": format["json_schema"]["name"],
                        "strict": true,
                        "schema": format["json_schema"]["schema"],
                    });
                }
                let declarations: Vec<_> = tools.iter().filter_map(|t| t.get("function")).map(|f| json!({"type":"function", "name":f.get("name"), "description":f.get("description").and_then(serde_json::Value::as_str).unwrap_or(""), "parameters":f.get("parameters").cloned().map(crate::schema_annotations::strip_provider_annotations).unwrap_or(json!({"type":"object","properties":{}})), "strict":false})).collect();
                if !declarations.is_empty() {
                    body["tools"] = json!(declarations);
                }
                merge_extra_body(&mut body, self.extra_body.as_ref())?;
                let endpoint = format!("{}/responses", self.base_url.trim_end_matches('/'));
                let req = self
                    .client
                    .post(&endpoint)
                    .timeout(self.timeout)
                    .header("Authorization", format!("Bearer {}", self.api_key))
                    .json(&body);
                (endpoint, req)
            }
            other => return Err(format!("Unsupported Rust model provider '{other}'")),
        };
        Ok((url, request.headers(self.extra_headers.clone())))
    }
}

#[async_trait]
impl ModelBackend for ProviderModel {
    fn cost_rate_requirements(&self) -> Vec<CostRateRequirement> {
        if self.has_provider_cost_rates() {
            vec![CostRateRequirement::ProviderSpecific(
                self.cost_rate_provenance.clone(),
            )]
        } else {
            vec![CostRateRequirement::AgentFallback]
        }
    }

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
        if let Some(error) =
            config::missing_api_key_error(&self.provider, &self.base_url, &self.api_key)
        {
            return Err(ModelError::Configuration(error));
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
        if let Some(error) = &self.cost_rate_config_error {
            return Err(ModelError::Configuration(format!(
                "CostConfigurationError: {error}"
            )));
        }
        let observer_call_id = self
            .observer
            .as_ref()
            .map(|observer| {
                let call_id = NEXT_MODEL_OBSERVER_CALL_ID.fetch_add(1, Ordering::Relaxed);
                observer
                    .before_generate_call(call_id, history)
                    .map(|()| call_id)
            })
            .transpose()?;

        let result = async {
            if let Some(openai) = &self.openai {
                let mut response = openai
                    .generate_with_tools_and_schema_model_error(history, tools, schema)
                    .await?;
                self.annotate_response(&mut response);
                return Ok(response);
            }

            let started = Instant::now();
            let (url, request) =
                self.build_provider_request_with_schema(history, tools, false, schema)?;

            let response = send_with_retries(request, self.retry_attempts, &self.transport)
                .await
                .map_err(|error| match error {
                    ModelError::RequestTransport(message) => {
                        ModelError::RequestTransport(format!("for {url}: {message}"))
                    }
                    error => error,
                })?;
            if !response.status().is_success() {
                let status = response.status();
                let message = response.text().await.unwrap_or_default();
                return Err(ModelError::ProviderResponse {
                    status: Some(status.as_u16()),
                    message,
                });
            }
            let response_headers = response.headers().clone();
            let value: serde_json::Value = response
                .json()
                .await
                .map_err(|e| format!("Model response JSON error: {e}"))?;
            let reported_cost = provider_reported_cost(Some(&value), &response_headers)?;
            let (content, tool_calls, prompt_tokens, completion_tokens) = match self
                .provider
                .as_str()
            {
                "anthropic" => parse_anthropic_response(&value),
                "gemini" => parse_gemini_response(&value),
                "openai_responses" => {
                    let output = value
                        .get("output")
                        .and_then(serde_json::Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut texts = Vec::new();
                    let mut calls = Vec::new();
                    for (i, item) in output.iter().enumerate() {
                        if item.get("type").and_then(serde_json::Value::as_str) == Some("message") {
                            if let Some(parts) =
                                item.get("content").and_then(serde_json::Value::as_array)
                            {
                                texts.extend(parts.iter().filter_map(|p| {
                                    p.get("text").and_then(serde_json::Value::as_str)
                                }));
                            }
                        } else if item.get("type").and_then(serde_json::Value::as_str)
                            == Some("function_call")
                        {
                            calls.push(ToolCall {
                                id: item
                                    .get("call_id")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| format!("call_{i}")),
                                name: item
                                    .get("name")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                arguments: item
                                    .get("arguments")
                                    .and_then(serde_json::Value::as_str)
                                    .and_then(|s| serde_json::from_str(s).ok())
                                    .unwrap_or(json!({})),
                            });
                        }
                    }
                    (
                        texts.join("\n"),
                        calls,
                        value
                            .pointer("/usage/input_tokens")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0),
                        value
                            .pointer("/usage/output_tokens")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0),
                    )
                }
                _ => unreachable!(),
            };
            let (cached_prompt_tokens, cache_write_tokens) = match self.provider.as_str() {
                "anthropic" => value
                    .get("usage")
                    .map(anthropic_cache_tokens)
                    .unwrap_or_default(),
                "openai_responses" => (
                    value
                        .get("usage")
                        .map(openai_responses_cached_tokens)
                        .unwrap_or_default(),
                    0,
                ),
                _ => (0, 0),
            };
            let response = ModelResponse {
                content: Some(content),
                tool_calls,
                prompt_tokens,
                cached_prompt_tokens,
                cache_write_tokens,
                completion_tokens,
                reasoning_tokens: 0,
                total_tokens: prompt_tokens.saturating_add(completion_tokens),
                latency_ms: started.elapsed().as_secs_f64() * 1000.0,
                provider: Some(self.provider.clone()),
                model: Some(self.model.clone()),
                estimated_cost_usd: reported_cost.or_else(|| {
                    self.estimated_cost(
                        prompt_tokens,
                        cached_prompt_tokens,
                        cache_write_tokens,
                        completion_tokens,
                    )
                }),
                cost_rate_provenance: reported_cost
                    .is_none()
                    .then(|| {
                        self.estimated_cost(
                            prompt_tokens,
                            cached_prompt_tokens,
                            cache_write_tokens,
                            completion_tokens,
                        )
                        .and(self.cost_rate_provenance.clone())
                    })
                    .flatten(),
            };
            Ok(response)
        }
        .await;

        match result {
            Ok(response) => {
                if let (Some(observer), Some(call_id)) = (&self.observer, observer_call_id) {
                    observer.after_generate_call(call_id, &response)?;
                }
                Ok(response)
            }
            Err(error) => {
                if let (Some(observer), Some(call_id)) = (&self.observer, observer_call_id) {
                    observer.error_generate_call(call_id, &error)?;
                }
                Err(error)
            }
        }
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
        if let Some(error) =
            config::missing_api_key_error(&self.provider, &self.base_url, &self.api_key)
        {
            return Err(ModelError::Configuration(error));
        }
        if let Some(error) = &self.cost_rate_config_error {
            return Err(ModelError::Configuration(format!(
                "CostConfigurationError: {error}"
            )));
        }
        if let Some(openai) = &self.openai {
            if let Some(observer) = &self.observer {
                observer.before_generate(history)?;
            }
            let mut response = openai
                .generate_stream_with_tools_and_schema_model_error(history, tools, schema, on_chunk)
                .await?;
            self.annotate_response(&mut response);
            if let Some(observer) = &self.observer {
                observer.after_generate(&response)?;
            }
            return Ok(response);
        }
        if let Some(observer) = &self.observer {
            observer.before_generate(history)?;
        }
        let started = Instant::now();
        let (url, request) =
            self.build_provider_request_with_schema(history, tools, true, schema)?;
        let response = send_with_retries(request, self.retry_attempts, &self.transport)
            .await
            .map_err(|error| match error {
                ModelError::RequestTransport(message) => {
                    ModelError::RequestTransport(format!("stream for {url}: {message}"))
                }
                error => error,
            })?;
        if !response.status().is_success() {
            let status = response.status();
            let message = response.text().await.unwrap_or_default();
            return Err(ModelError::ProviderResponse {
                status: Some(status.as_u16()),
                message,
            });
        }

        let response_headers = response.headers().clone();
        let mut reported_cost = provider_reported_cost(None, &response_headers)?;
        let mut anthropic_state = AnthropicStreamState::default();
        let mut gemini_state = GeminiStreamState::default();
        let mut openai_state = OpenAIResponsesStreamState::default();

        for_each_sse_event(
            response,
            self.transport.sse_max_line_bytes(),
            |sse_event, data| -> Result<(), ModelError> {
                let Ok(event) = serde_json::from_str::<serde_json::Value>(data) else {
                    return Ok(());
                };
                if let Some(cost) = provider_reported_cost(Some(&event), &HeaderMap::new())? {
                    reported_cost = Some(cost);
                }
                match self.provider.as_str() {
                    "anthropic" => anthropic_state.handle_event(&event, on_chunk),
                    "gemini" => gemini_state.handle_event(&event, on_chunk),
                    "openai_responses" => openai_state.handle_event(sse_event, &event, on_chunk),
                    _ => {}
                }
                Ok(())
            },
        )
        .await?;

        let (
            content,
            tool_calls,
            prompt_tokens,
            cached_prompt_tokens,
            cache_write_tokens,
            completion_tokens,
        ) = match self.provider.as_str() {
            "anthropic" => anthropic_state.finish(),
            "gemini" => (
                gemini_state.content,
                gemini_state.tool_calls,
                gemini_state.prompt_tokens,
                0,
                0,
                gemini_state.completion_tokens,
            ),
            "openai_responses" => {
                let (content, tools, prompt, cached, completion) = openai_state.finish();
                (content, tools, prompt, cached, 0, completion)
            }
            _ => (String::new(), Vec::new(), 0, 0, 0, 0),
        };
        let response = ModelResponse {
            content: Some(content),
            tool_calls,
            prompt_tokens,
            cached_prompt_tokens,
            cache_write_tokens,
            completion_tokens,
            reasoning_tokens: 0,
            total_tokens: prompt_tokens.saturating_add(completion_tokens),
            latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            provider: Some(self.provider.clone()),
            model: Some(self.model.clone()),
            estimated_cost_usd: reported_cost.or_else(|| {
                self.estimated_cost(
                    prompt_tokens,
                    cached_prompt_tokens,
                    cache_write_tokens,
                    completion_tokens,
                )
            }),
            cost_rate_provenance: reported_cost
                .is_none()
                .then(|| {
                    self.estimated_cost(
                        prompt_tokens,
                        cached_prompt_tokens,
                        cache_write_tokens,
                        completion_tokens,
                    )
                    .and(self.cost_rate_provenance.clone())
                })
                .flatten(),
        };
        if let Some(observer) = &self.observer {
            observer.after_generate(&response)?;
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests;
