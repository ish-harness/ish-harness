//! The provider model: one streaming call pipeline for all four wire protocols (plan A.1–A.5).

use crate::call::{
    AttemptUsage, CallKind, FinishReason, ModelCallOptions, ModelEvent, ModelReply, ModelWarning,
    ResolvedLimits,
};
use crate::effort::{self, Room, Thinking};
use crate::limits;
use crate::proto::{BuildInput, Parsed, StreamFailure, StreamOut, StreamParser, Usage};
use crate::reply_limit::{self, LimitInputs, ReplyLimit};
use crate::sse::SseDecoder;
use crate::transport::{
    is_retryable_status, parse_gateway_headers, retry_delay_seconds, shared_http_client,
    TransportOptions,
};
use crate::types::{ChatMessage, CostRateProvenance, ModelResponse};
use crate::wire::{self, WireMessage};
use crate::{config, ModelBackend, ModelError, ModelObserver, NEXT_MODEL_OBSERVER_CALL_ID};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::HeaderMap;
use reqwest::{Client, RequestBuilder};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Endpoint choices a run learns and keeps (plan A.4, A.5).
#[derive(Debug, Default)]
pub(crate) struct RunChoices {
    /// A Chat endpoint rejected `max_completion_tokens`: use `max_tokens`.
    use_max_tokens: AtomicBool,
    /// A Chat endpoint rejected `stream_options`: stop sending it.
    no_stream_options: AtomicBool,
}

/// Provider protocol adapter used by language bindings. It keeps HTTP request
/// and response semantics in Rust while bindings provide only configuration.
pub struct ProviderModel {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    /// Sent only when the caller set it; there is no default.
    pub temperature: Option<f64>,
    pub reasoning_effort: Option<String>,
    /// Whether the provider may retain Responses API data for this request.
    /// Defaults to `false` so requests remain stateless.
    pub store: bool,
    pub max_output_tokens: Option<u32>,
    pub retry_attempts: u32,
    /// Send `chat_template_kwargs: {"preserve_thinking": true}` (Chat Completions).
    pub preserve_thinking: bool,
    /// Image input: `None` follows the model-limits table (off when unknown).
    pub images: Option<bool>,
    /// W: the caller's context window; the model-limits table applies when unset.
    pub context_window_tokens: Option<u64>,
    prompt_cost_per_million_tokens: Option<f64>,
    completion_cost_per_million_tokens: Option<f64>,
    cached_prompt_cost_per_million_tokens: Option<f64>,
    cache_write_cost_per_million_tokens: Option<f64>,
    anthropic_prompt_caching: bool,
    cost_rate_provenance: Option<CostRateProvenance>,
    cost_rate_config_error: Option<String>,
    /// A total request deadline, only when the caller sets one.
    timeout: Option<Duration>,
    client: Client,
    transport: TransportOptions,
    observer: Option<Arc<dyn ModelObserver>>,
    extra_headers: HeaderMap,
    extra_body: Option<Value>,
    stream_options_include_usage: Option<bool>,
    gateway_config_error: Option<String>,
    choices: Arc<RunChoices>,
}

impl ProviderModel {
    /// `temperature` is optional: `None` (or a bare `f64` meaning "set") — a set value is always
    /// sent, and no request carries a temperature when the caller set none.
    pub fn new(
        provider: String,
        model: String,
        base_url: String,
        api_key: String,
        temperature: impl Into<Option<f64>>,
    ) -> Self {
        let mut this = Self {
            provider,
            model,
            base_url,
            api_key,
            temperature: temperature.into(),
            reasoning_effort: None,
            store: false,
            max_output_tokens: None,
            retry_attempts: crate::transport::DEFAULT_RETRY_ATTEMPTS,
            preserve_thinking: false,
            images: None,
            context_window_tokens: None,
            prompt_cost_per_million_tokens: None,
            completion_cost_per_million_tokens: None,
            cached_prompt_cost_per_million_tokens: None,
            cache_write_cost_per_million_tokens: None,
            anthropic_prompt_caching: false,
            cost_rate_provenance: None,
            cost_rate_config_error: None,
            timeout: None,
            client: shared_http_client(),
            transport: TransportOptions::default(),
            observer: None,
            extra_headers: HeaderMap::new(),
            extra_body: None,
            stream_options_include_usage: None,
            gateway_config_error: None,
            choices: Arc::new(RunChoices::default()),
        };
        this.anthropic_prompt_caching = this.provider == "anthropic";
        this
    }

    pub fn with_temperature(mut self, temperature: Option<f64>) -> Self {
        self.temperature = temperature;
        self
    }

    pub fn with_reasoning_effort(mut self, reasoning_effort: Option<String>) -> Self {
        if let Some(effort) = reasoning_effort.as_deref() {
            if let Err(error) = effort::validate(&self.provider, effort) {
                self.gateway_config_error.get_or_insert(error);
            }
        }
        self.reasoning_effort = reasoning_effort;
        self
    }

    /// Send the model's earlier reasoning to self-hosted servers whose chat template reads
    /// `preserve_thinking`.
    pub fn with_preserve_thinking(mut self, preserve: bool) -> Self {
        self.preserve_thinking = preserve;
        if preserve && self.provider != "openai_chat" {
            self.gateway_config_error.get_or_insert_with(|| {
                "ModelConfigurationError: preserve_thinking is supported only by openai_chat".into()
            });
        }
        self
    }

    /// Image input on or off; `None` follows the model-limits table.
    pub fn with_images(mut self, images: Option<bool>) -> Self {
        self.images = images;
        self
    }

    /// The context window W of this model (the model-limits table applies when unset).
    pub fn with_context_window_tokens(mut self, window: Option<u64>) -> Self {
        self.context_window_tokens = window;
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
            let Some(object) = body.as_object() else {
                return Some("ModelConfigurationError: extra_body must be a JSON object".into());
            };
            if object
                .get("stream_options")
                .is_some_and(|value| !value.is_object())
            {
                return Some(
                    "ModelConfigurationError: extra_body.stream_options must be a JSON object"
                        .into(),
                );
            }
            let protected = match self.provider.as_str() {
                "openai_chat" => &[
                    "model",
                    "messages",
                    "temperature",
                    "max_completion_tokens",
                    "stream",
                    "tools",
                ][..],
                "openai_responses" => &["model", "input", "max_output_tokens", "stream", "tools", "store"][..],
                _ => &[][..],
            };
            object
                .keys()
                .find(|key| protected.contains(&key.as_str()))
                .map(|key| {
                    format!(
                        "ModelConfigurationError: extra_body cannot override provider request field '{key}'"
                    )
                })
        });
        let error = headers
            .as_ref()
            .err()
            .cloned()
            .or(extra_body_error)
            .or_else(|| {
                if extra_body.is_some()
                    && !matches!(self.provider.as_str(), "openai_chat" | "openai_responses")
                {
                    Some("ModelConfigurationError: extra_body is supported only by OpenAI-compatible providers".into())
                } else if stream_options_include_usage.is_some() && self.provider != "openai_chat" {
                    Some("ModelConfigurationError: stream_options_include_usage is supported only by openai_chat".into())
                } else {
                    None
                }
            })
            .or(self.gateway_config_error.clone());
        self.extra_headers = headers.unwrap_or_default();
        self.extra_body = extra_body.cloned();
        self.stream_options_include_usage = stream_options_include_usage;
        self.gateway_config_error = error;
        self
    }

    /// Explicit cache breakpoints for Anthropic's prompt prefix (on by default for Anthropic).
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

    pub fn with_observer(mut self, observer: Arc<dyn ModelObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// A total request deadline. Unset by default: a streamed reply may run as long as chunks keep
    /// arriving within the idle limit.
    pub fn with_timeout_seconds(mut self, seconds: f64) -> Self {
        self.timeout = seconds
            .is_finite()
            .then(|| Duration::from_secs_f64(seconds.clamp(0.1, 86_400.0)));
        self
    }

    /// Set the provider transport settings (connect, headers and idle timeouts, retry backoff,
    /// SSE line limit).
    pub fn with_transport_options(mut self, transport: TransportOptions) -> Self {
        self.client = transport.client();
        self.transport = transport;
        self
    }

    /// Set the number of retries after the initial provider request (0–10).
    pub fn with_retry_attempts(mut self, attempts: u32) -> Self {
        self.retry_attempts = attempts.min(10);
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
        self
    }

    /// Preserve integer limits from host bindings and validate them in Rust.
    pub fn with_max_output_tokens_i64(mut self, max_output_tokens: Option<i64>) -> Self {
        match max_output_tokens {
            Some(value) if value <= 0 || value > u32::MAX as i64 => {
                self.gateway_config_error.get_or_insert_with(|| {
                    "ModelConfigurationError: max_output_tokens must be a positive 32-bit integer"
                        .into()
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

    pub(crate) fn estimated_cost(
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

    /// The model's limits as the loop reads them: the caller's configuration first, then the
    /// built-in table, otherwise unknown.
    pub fn resolved_limits(&self) -> ResolvedLimits {
        let table = limits::lookup(&self.model);
        ResolvedLimits {
            context_window: self
                .context_window_tokens
                .or_else(|| table.and_then(|entry| entry.context_window)),
            reply_limit: self
                .max_output_tokens
                .or_else(|| table.and_then(|entry| entry.reply_limit)),
            requires_reply_limit: self.provider == "anthropic",
            framing_tokens_per_message: table.and_then(|entry| entry.framing_tokens_per_message),
            max_tokens_per_image: table
                .and_then(|entry| entry.images)
                .and_then(|images| images.max_tokens_per_image),
            image_limits: table.and_then(|entry| entry.images),
            images: self
                .images
                .unwrap_or_else(|| table.is_some_and(|entry| entry.vision)),
            reasoning_effort: self
                .reasoning_effort
                .clone()
                .filter(|effort| effort != "default"),
        }
    }

    fn validate(&self) -> Result<(), ModelError> {
        if let Some(error) = &self.gateway_config_error {
            return Err(ModelError::Configuration(error.clone()));
        }
        if let Some(error) =
            config::missing_api_key_error(&self.provider, &self.base_url, &self.api_key)
        {
            return Err(ModelError::Configuration(error));
        }
        if self.temperature.is_some_and(|value| !value.is_finite()) {
            return Err(ModelError::Configuration(
                "temperature must be finite".into(),
            ));
        }
        if self.max_output_tokens == Some(0) {
            return Err(ModelError::Configuration(
                "max_output_tokens must be greater than zero".into(),
            ));
        }
        if !matches!(
            self.provider.as_str(),
            "openai_chat" | "openai_responses" | "anthropic" | "gemini"
        ) {
            return Err(ModelError::Other(format!(
                "Unsupported Rust model provider '{}'",
                self.provider
            )));
        }
        if let Some(error) = &self.cost_rate_config_error {
            return Err(ModelError::Configuration(format!(
                "CostConfigurationError: {error}"
            )));
        }
        Ok(())
    }

    fn include_usage(&self) -> bool {
        self.provider == "openai_chat"
            && self.stream_options_include_usage != Some(false)
            && !self.choices.no_stream_options.load(Ordering::Relaxed)
    }

    fn endpoint(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        match self.provider.as_str() {
            "anthropic" => format!("{base}/messages"),
            "gemini" => format!("{base}/models/{}:streamGenerateContent?alt=sse", self.model),
            "openai_responses" => format!("{base}/responses"),
            _ if self.base_url.ends_with("/chat/completions") => self.base_url.clone(),
            _ => format!("{base}/chat/completions"),
        }
    }

    fn build_body(&self, input: &BuildInput<'_>) -> Result<Value, String> {
        match self.provider.as_str() {
            "anthropic" => crate::proto_anthropic::request_body(input),
            "gemini" => crate::proto_gemini::request_body(input),
            "openai_responses" => crate::proto_responses::request_body(input),
            _ => crate::proto_chat::request_body(input),
        }
    }

    fn new_parser(&self) -> Box<dyn StreamParser> {
        match self.provider.as_str() {
            "anthropic" => Box::<crate::proto_anthropic::AnthropicStream>::default(),
            "gemini" => Box::<crate::proto_gemini::GeminiStream>::default(),
            "openai_responses" => Box::<crate::proto_responses::ResponsesStream>::default(),
            _ => Box::<crate::proto_chat::ChatStream>::default(),
        }
    }

    fn http_request(&self, body: &Value) -> RequestBuilder {
        let url = self.endpoint();
        let mut request = self.client.post(&url);
        request = match self.provider.as_str() {
            "anthropic" => request
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01"),
            "gemini" => request.header("x-goog-api-key", &self.api_key),
            _ => request.header("Authorization", format!("Bearer {}", self.api_key)),
        };
        // no client timeout here: `attempt` holds the one configured deadline, so a late request
        // ends the same way whichever part of it was slow
        request.headers(self.extra_headers.clone()).json(body)
    }

    /// Build the request body of one attempt (also used by tests and request inspection).
    #[allow(clippy::too_many_arguments)]
    pub fn request_body(
        &self,
        messages: &[WireMessage],
        tools: &[Value],
        schema: Option<&Value>,
        reply_limit: Option<u32>,
        thinking: &Thinking,
    ) -> Result<Value, String> {
        let effort = self
            .reasoning_effort
            .as_deref()
            .filter(|effort| *effort != "default")
            .filter(|_| matches!(self.provider.as_str(), "openai_chat" | "openai_responses"));
        self.build_body(&BuildInput {
            model: &self.model,
            messages,
            tools,
            schema,
            temperature: self.temperature,
            reply_limit,
            effort,
            thinking,
            preserve_thinking: self.preserve_thinking,
            store: self.store,
            caching: self.anthropic_prompt_caching,
            use_max_tokens_field: self.choices.use_max_tokens.load(Ordering::Relaxed),
            include_usage: self.include_usage(),
            extra_body: self.extra_body.as_ref(),
        })
    }
}

/// Attach the provider-reported price to a failed attempt's usage.
fn stamp_cost(error: AttemptError, cost: Option<f64>) -> AttemptError {
    match error {
        AttemptError::Broken(message, mut usage) => {
            usage.cost = cost;
            AttemptError::Broken(message, usage)
        }
        AttemptError::Stream(failure, mut usage) => {
            usage.cost = cost;
            AttemptError::Stream(failure, usage)
        }
        other => other,
    }
}

/// How an attempt failed.
enum AttemptError {
    Http {
        status: u16,
        retry_after: Option<String>,
        body: String,
    },
    /// Connect failure, headers timeout or a transport error before any reply.
    Network(String),
    /// The stream broke, went idle, or ended without its terminal event.
    Broken(String, Usage),
    Stream(StreamFailure, Usage),
    /// The call ends; the usage the attempt reported before it failed.
    Fatal(ModelError, Usage),
}

/// What a 400 says.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BadRequest {
    MaxCompletionTokensRejected,
    StreamOptionsRejected,
    Length,
    Context,
    Other,
}

pub(crate) fn classify_bad_request(body: &str) -> BadRequest {
    let text = body.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if has(&[
        "context length",
        "context window",
        "context_length_exceeded",
        "context limit",
        "maximum context",
        "prompt is too long",
        "input is too long",
        "too many tokens",
        "reduce the length of the messages",
        "exceeds the context",
        "exceed the context",
        "input token count",
        "exceeds the maximum number of tokens",
        "request too large",
    ]) {
        return BadRequest::Context;
    }
    let rejected_word = has(&[
        "unsupported parameter",
        "unsupported_parameter",
        "unrecognized",
        "unknown parameter",
        "unknown field",
        "not supported",
        "extra inputs",
        "additional properties",
        "extra fields",
    ]);
    let too_large = has(&[
        "too large",
        "too high",
        "at most",
        "must be less",
        "must be <=",
        "less than or equal",
        "maximum allowed",
        "maximum value",
        "exceeds",
        "greater than the maximum",
        "> ",
    ]);
    if text.contains("stream_options") && rejected_word {
        return BadRequest::StreamOptionsRejected;
    }
    if text.contains("max_completion_tokens") && rejected_word && !too_large {
        return BadRequest::MaxCompletionTokensRejected;
    }
    if has(&[
        "max_tokens",
        "max_completion_tokens",
        "max_output_tokens",
        "maxoutputtokens",
        "max tokens",
        "output tokens",
        "completion tokens",
    ]) && too_large
    {
        return BadRequest::Length;
    }
    BadRequest::Other
}

impl ProviderModel {
    /// Run one model call: every call is a streaming request with no total deadline, retried on
    /// 429, 5xx and broken streams, with the reply limit, thinking and fallbacks of the plan.
    pub async fn call_wire(
        &self,
        messages: &[WireMessage],
        tools: &[Value],
        schema: Option<&Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        self.validate()?;
        let started = Instant::now();
        let resolved = self.resolved_limits();
        let prepared;
        let messages = if messages
            .iter()
            .any(|message| message.images().next().is_some())
        {
            prepared = crate::images::prepare_messages(
                messages,
                &crate::images::ImagePolicy::new(resolved.images, resolved.image_limits),
            );
            &prepared[..]
        } else {
            messages
        };
        let window = options.context_window.or(resolved.context_window);
        let caller_limit = options.reply_limit.or(resolved.reply_limit);
        let requires_limit = self.provider == "anthropic";
        let summary = options.kind == CallKind::Summary;
        let effort = self
            .reasoning_effort
            .as_deref()
            .filter(|effort| *effort != "default");

        let planned = if summary {
            let budget = effort::summary_budget_in_limit(&self.provider, &self.model, effort);
            reply_limit::summary_reply_limit(
                options.summary_text_tokens,
                budget,
                window,
                options.prompt,
            )
        } else {
            reply_limit::plan_reply_limit(LimitInputs {
                reply_limit: caller_limit,
                window,
                prompt: options.prompt,
                first_request: options.first_request,
                requires_limit,
            })
        };
        let planned_limit = match planned {
            ReplyLimit::Send(limit) => limit,
            ReplyLimit::RoomTooSmall { room, needed } => {
                return Err(ModelError::RoomTooSmall { room, needed })
            }
        };

        let mut attempt: u32 = 0;
        let mut transport_retries: u32 = 0;
        let mut length_retry_used = false;
        let mut strict_retry_used = false;
        let mut limit_override: Option<Option<u32>> = None;
        let mut failed: Vec<AttemptUsage> = Vec::new();
        let mut warnings: Vec<ModelWarning> = Vec::new();
        let clock = self.transport.clock();

        loop {
            let limit_sent = limit_override.unwrap_or(planned_limit);
            let thinking = self.plan_thinking(effort, summary, limit_sent, window, options);
            if let Thinking::Skipped { reason } = &thinking {
                let warning = ModelWarning {
                    code: "thinking_skipped".into(),
                    message: format!("thinking was not sent: {reason}"),
                };
                if !warnings.contains(&warning) {
                    on_event(ModelEvent::Warning(warning.clone()));
                    warnings.push(warning);
                }
            }
            let body = match self.request_body(messages, tools, schema, limit_sent, &thinking) {
                Ok(body) => body,
                Err(error) => {
                    return Err(ModelError::Configuration(error).after_billed_attempts(failed))
                }
            };
            let outcome = self.attempt(&body, attempt, on_event).await;
            let error = match outcome {
                Ok((parsed, reported_cost)) => {
                    return Ok(self.finish_reply(
                        parsed,
                        reported_cost,
                        tools,
                        failed,
                        warnings,
                        attempt,
                        limit_sent,
                        started,
                    ));
                }
                Err(error) => error,
            };
            // `Ok`: retry for this reason; `Err`: the call ends with this error. Either way the
            // attempt's usage is billed and recorded first.
            let (next, usage) = match error {
                AttemptError::Fatal(error, usage) => (Err(error), usage),
                AttemptError::Http {
                    status,
                    retry_after,
                    body,
                } => {
                    if status == 400 {
                        let kind = classify_bad_request(&body);
                        let handled = match self.handle_bad_request(
                            kind,
                            &body,
                            limit_sent,
                            window,
                            options,
                            &mut length_retry_used,
                            &mut strict_retry_used,
                            &mut limit_override,
                        ) {
                            Ok(handled) => handled,
                            Err(error) => return Err(error.after_billed_attempts(failed)),
                        };
                        if let Some(reason) = handled {
                            attempt += 1;
                            on_event(ModelEvent::Retry {
                                attempt,
                                reason,
                                status: Some(400),
                                delay_ms: 0,
                            });
                            continue;
                        }
                    }
                    let next = if !is_retryable_status(status)
                        || transport_retries >= self.retry_attempts
                    {
                        Err(ModelError::ProviderResponse {
                            status: Some(status),
                            message: body,
                        })
                    } else {
                        Ok((format!("HTTP {status}"), Some(status), retry_after))
                    };
                    (next, Usage::default())
                }
                AttemptError::Network(message) => {
                    let next = if transport_retries >= self.retry_attempts {
                        Err(ModelError::RequestTransport(format!(
                            "for {}: {message}",
                            crate::transport::redact_url(&self.endpoint())
                        )))
                    } else {
                        Ok((message, None, None))
                    };
                    (next, Usage::default())
                }
                AttemptError::Broken(message, usage) => {
                    let next = if transport_retries >= self.retry_attempts {
                        Err(ModelError::BrokenStream(message))
                    } else {
                        Ok((message, None, None))
                    };
                    (next, usage)
                }
                AttemptError::Stream(failure, usage) => {
                    let next = match failure {
                        StreamFailure::Retryable(message)
                            if transport_retries < self.retry_attempts =>
                        {
                            Ok((message, None, None))
                        }
                        StreamFailure::Retryable(message) | StreamFailure::Fatal(message) => {
                            Err(ModelError::ProviderResponse {
                                status: None,
                                message,
                            })
                        }
                    };
                    (next, usage)
                }
            };
            let reason = match &next {
                Ok((reason, _, _)) => reason.clone(),
                Err(error) => error.to_string(),
            };
            if usage.reported || usage.completion > 0 {
                failed.push(AttemptUsage {
                    attempt,
                    prompt_tokens: usage.prompt,
                    cached_prompt_tokens: usage.cached,
                    cache_write_tokens: usage.cache_write,
                    completion_tokens: usage.completion,
                    reasoning_tokens: usage.reasoning,
                    estimated_cost_usd: usage.cost.or_else(|| {
                        self.estimated_cost(
                            usage.prompt,
                            usage.cached,
                            usage.cache_write,
                            usage.completion,
                        )
                    }),
                    reason,
                });
            }
            let (reason, status, retry_after) = match next {
                Ok(retry) => retry,
                Err(error) => return Err(error.after_billed_attempts(failed)),
            };
            let delay =
                retry_delay_seconds(retry_after.as_deref(), transport_retries, &self.transport);
            transport_retries += 1;
            attempt += 1;
            on_event(ModelEvent::Retry {
                attempt,
                reason,
                status,
                delay_ms: (delay * 1000.0) as u64,
            });
            clock.sleep(Duration::from_secs_f64(delay)).await;
        }
    }

    fn plan_thinking(
        &self,
        effort: Option<&str>,
        summary: bool,
        limit_sent: Option<u32>,
        window: Option<u64>,
        options: &ModelCallOptions,
    ) -> Thinking {
        if !matches!(self.provider.as_str(), "anthropic" | "gemini") {
            return Thinking::None;
        }
        let Some(effort) = effort else {
            return Thinking::None;
        };
        if summary {
            return effort::plan_summary_thinking(&self.provider, &self.model, effort);
        }
        let room = match (limit_sent, window, options.prompt) {
            (Some(limit), _, _) => Room::Limit(limit),
            (None, Some(window), Some(prompt)) => Room::Computed(effort::room_without_limit(
                window,
                prompt.tokens,
                options.first_request,
            )),
            (None, Some(window), None) => Room::Computed(window as i64 / 4),
            (None, None, _) => Room::Unbounded,
        };
        effort::plan_turn_thinking(&self.provider, &self.model, effort, room)
    }

    /// A 400's recovery (plan A.4, A.5). `Ok(Some(reason))` retries; `Ok(None)` is not handled
    /// here; `Err` ends the call.
    #[allow(clippy::too_many_arguments)]
    fn handle_bad_request(
        &self,
        kind: BadRequest,
        body: &str,
        limit_sent: Option<u32>,
        window: Option<u64>,
        options: &ModelCallOptions,
        length_retry_used: &mut bool,
        strict_retry_used: &mut bool,
        limit_override: &mut Option<Option<u32>>,
    ) -> Result<Option<String>, ModelError> {
        match kind {
            BadRequest::MaxCompletionTokensRejected
                if self.provider == "openai_chat"
                    && !self.choices.use_max_tokens.swap(true, Ordering::Relaxed) =>
            {
                Ok(Some(
                    "max_completion_tokens rejected: retrying with max_tokens".into(),
                ))
            }
            BadRequest::StreamOptionsRejected
                if self.include_usage()
                    && !self.choices.no_stream_options.swap(true, Ordering::Relaxed) =>
            {
                Ok(Some("stream_options rejected: retrying without it".into()))
            }
            BadRequest::Length => {
                let Some(limit) = limit_sent else {
                    return Err(ModelError::LengthError(body.to_string()));
                };
                if *length_retry_used {
                    return Err(ModelError::LengthError(body.to_string()));
                }
                *length_retry_used = true;
                *limit_override = Some(Some(reply_limit::halved(limit)));
                Ok(Some(
                    "reply limit too large: retrying with it halved".into(),
                ))
            }
            BadRequest::Context => {
                let below_trigger = match (options.compaction_trigger, options.prompt) {
                    (Some(trigger), Some(prompt)) => prompt.tokens < trigger,
                    _ => true,
                };
                if *strict_retry_used || !below_trigger {
                    return Err(ModelError::ContextOverflow(body.to_string()));
                }
                *strict_retry_used = true;
                *limit_override = Some(Some(reply_limit::strict_window_retry_limit(
                    limit_sent, window,
                )));
                Ok(Some(
                    "context error below the compaction trigger: retrying with the reply limit reduced".into(),
                ))
            }
            _ => Ok(None),
        }
    }

    async fn attempt(
        &self,
        body: &Value,
        attempt: u32,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<(Parsed, Option<f64>), AttemptError> {
        let run = self.attempt_inner(body, attempt, on_event);
        match self.timeout {
            // A total deadline applies only when the caller set one.
            Some(total) => tokio::time::timeout(total, run).await.unwrap_or_else(|_| {
                // the attempt was dropped mid-read: what it reported is not known here
                Err(AttemptError::Fatal(
                    ModelError::RequestTransport(format!(
                        "request exceeded the configured deadline of {:.1} s",
                        total.as_secs_f64()
                    )),
                    Usage::default(),
                ))
            }),
            None => run.await,
        }
    }

    async fn attempt_inner(
        &self,
        body: &Value,
        attempt: u32,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<(Parsed, Option<f64>), AttemptError> {
        let request = self.http_request(body);
        let sent = tokio::time::timeout(self.transport.headers_timeout(), request.send()).await;
        let response = match sent {
            Err(_) => {
                return Err(AttemptError::Network(format!(
                    "no response headers within {:.1} s",
                    self.transport.headers_timeout().as_secs_f64()
                )))
            }
            Ok(Err(error)) => {
                return Err(AttemptError::Network(
                    crate::transport::transport_error_text(&error),
                ))
            }
            Ok(Ok(response)) => response,
        };
        if let Some(error) = crate::transport::redirect_refusal(&response) {
            return Err(AttemptError::Fatal(error, Usage::default()));
        }
        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let text = response.text().await.unwrap_or_default();
            return Err(AttemptError::Http {
                status: status.as_u16(),
                retry_after,
                body: text,
            });
        }
        let mut reported_cost = crate::usage::provider_reported_cost(None, response.headers())
            .map_err(|error| AttemptError::Fatal(error, Usage::default()))?;
        let mut parser = self.new_parser();
        let mut decoder = SseDecoder::new(self.transport.sse_max_line_bytes());
        let mut stream = response.bytes_stream();
        let idle = self.transport.idle_timeout();
        let mut failure: Option<AttemptError> = None;
        // Once the reply's terminal event was seen the reply is complete: a server that then holds
        // the connection open, or drops it, does not make it broken.
        while !parser.ended() {
            let next = tokio::time::timeout(idle, stream.next()).await;
            let events = match next {
                Err(_) if parser.terminal() => break,
                Err(_) => {
                    failure = Some(AttemptError::Broken(
                        format!("no data for {:.1} s (idle limit)", idle.as_secs_f64()),
                        parser.usage(),
                    ));
                    break;
                }
                Ok(None) => match decoder.finish() {
                    Ok(events) => {
                        self.feed(&mut *parser, events, attempt, on_event, &mut reported_cost)
                            .map_err(|error| stamp_cost(error, reported_cost))?;
                        break;
                    }
                    Err(_) if parser.terminal() => break,
                    Err(message) => {
                        failure = Some(AttemptError::Broken(message, parser.usage()));
                        break;
                    }
                },
                Ok(Some(Err(_))) if parser.terminal() => break,
                Ok(Some(Err(error))) => {
                    failure = Some(AttemptError::Broken(
                        format!(
                            "Model stream error: {}",
                            crate::transport::transport_error_text(&error)
                        ),
                        parser.usage(),
                    ));
                    break;
                }
                Ok(Some(Ok(chunk))) => match decoder.push(&chunk) {
                    Ok(events) => events,
                    Err(message) => {
                        let mut usage = parser.usage();
                        usage.cost = reported_cost;
                        return Err(AttemptError::Fatal(ModelError::Other(message), usage));
                    }
                },
            };
            self.feed(&mut *parser, events, attempt, on_event, &mut reported_cost)
                .map_err(|error| stamp_cost(error, reported_cost))?;
        }
        if let Some(error) = failure {
            return Err(stamp_cost(error, reported_cost));
        }
        if !parser.terminal() {
            let mut usage = parser.usage();
            usage.cost = reported_cost;
            return Err(AttemptError::Broken(
                "the stream ended without its terminal event".into(),
                usage,
            ));
        }
        let mut parsed = parser.finish();
        crate::proto::assign_call_ids(&mut parsed);
        Ok((parsed, reported_cost))
    }

    fn feed(
        &self,
        parser: &mut dyn StreamParser,
        events: Vec<crate::sse::SseEvent>,
        attempt: u32,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
        reported_cost: &mut Option<f64>,
    ) -> Result<(), AttemptError> {
        for event in events {
            let data = if event.data.trim() == "[DONE]" {
                Value::String("[DONE]".into())
            } else {
                match serde_json::from_str::<Value>(&event.data) {
                    Ok(value) => value,
                    Err(_) => continue,
                }
            };
            match crate::usage::provider_reported_cost(Some(&data), &HeaderMap::new()) {
                Ok(Some(cost)) => *reported_cost = Some(cost),
                Ok(None) => {}
                Err(error) => return Err(AttemptError::Fatal(error, parser.usage())),
            }
            let mut out = StreamOut::default();
            let result = parser.event(&event.event, &data, &mut out);
            for text in out.text {
                on_event(ModelEvent::Text { attempt, text });
            }
            for text in out.reasoning {
                on_event(ModelEvent::Reasoning { attempt, text });
            }
            if let Err(failure) = result {
                return Err(AttemptError::Stream(failure, parser.usage()));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_reply(
        &self,
        parsed: Parsed,
        reported_cost: Option<f64>,
        tools: &[Value],
        failed: Vec<AttemptUsage>,
        warnings: Vec<ModelWarning>,
        attempt: u32,
        limit_sent: Option<u32>,
        started: Instant,
    ) -> ModelReply {
        let Parsed {
            mut text,
            reasoning,
            mut tool_calls,
            malformed,
            usage,
            finish,
        } = parsed;
        let mut finish = finish.unwrap_or(FinishReason::Stop);
        if finish == FinishReason::Stop && (!tool_calls.is_empty() || !malformed.is_empty()) {
            finish = FinishReason::ToolCalls;
        }
        let mut text_call_error = None;
        if tool_calls.is_empty()
            && malformed.is_empty()
            && !tools.is_empty()
            && finish != FinishReason::Length
            && finish != FinishReason::Refusal
        {
            match crate::textcalls::parse_text_tool_calls(&text, tools) {
                Ok(Some(found)) => {
                    tool_calls = found.calls;
                    text = found.remaining_text;
                    finish = FinishReason::ToolCalls;
                }
                Ok(None) => {}
                Err(error) => text_call_error = Some(error.nudge()),
            }
        }
        let prompt_tokens = usage.prompt;
        let response = ModelResponse {
            content: Some(text),
            tool_calls,
            prompt_tokens,
            cached_prompt_tokens: usage.cached,
            cache_write_tokens: usage.cache_write,
            completion_tokens: usage.completion,
            reasoning_tokens: usage.reasoning,
            total_tokens: prompt_tokens.saturating_add(usage.completion),
            latency_ms: started.elapsed().as_secs_f64() * 1000.0,
            provider: Some(self.provider.clone()),
            model: Some(self.model.clone()),
            estimated_cost_usd: reported_cost.or_else(|| {
                self.estimated_cost(
                    prompt_tokens,
                    usage.cached,
                    usage.cache_write,
                    usage.completion,
                )
            }),
            cost_rate_provenance: reported_cost
                .is_none()
                .then(|| {
                    self.estimated_cost(
                        prompt_tokens,
                        usage.cached,
                        usage.cache_write,
                        usage.completion,
                    )
                    .and(self.cost_rate_provenance.clone())
                })
                .flatten(),
        };
        ModelReply {
            response,
            reasoning,
            finish,
            malformed_tool_calls: malformed,
            text_call_error,
            failed_attempts: failed,
            warnings,
            attempt,
            reply_limit_sent: limit_sent,
        }
    }

    /// The chat-form history of a wire conversation, for observers (text only).
    fn chat_view(messages: &[WireMessage]) -> Vec<ChatMessage> {
        wire::to_chat(messages)
    }

    async fn observed_call(
        &self,
        messages: &[WireMessage],
        tools: &[Value],
        schema: Option<&Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        let observer_call_id = match &self.observer {
            Some(observer) => {
                let call_id = NEXT_MODEL_OBSERVER_CALL_ID.fetch_add(1, Ordering::Relaxed);
                observer.before_generate_call(call_id, &Self::chat_view(messages))?;
                Some(call_id)
            }
            None => None,
        };
        let result = self
            .call_wire(messages, tools, schema, options, on_event)
            .await;
        match (&result, &self.observer, observer_call_id) {
            (Ok(reply), Some(observer), Some(call_id)) => {
                observer.after_generate_call(call_id, &reply.response)?;
            }
            (Err(error), Some(observer), Some(call_id)) => {
                observer.error_generate_call(call_id, error)?;
            }
            _ => {}
        }
        result
    }
}

#[async_trait]
impl ModelBackend for ProviderModel {
    fn cost_rate_requirements(&self) -> Vec<crate::CostRateRequirement> {
        if self.has_provider_cost_rates() {
            vec![crate::CostRateRequirement::ProviderSpecific(
                self.cost_rate_provenance.clone(),
            )]
        } else {
            vec![crate::CostRateRequirement::AgentFallback]
        }
    }

    fn resolved_limits(&self) -> ResolvedLimits {
        ProviderModel::resolved_limits(self)
    }

    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.generate_with_tools(history, &[]).await
    }

    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
    ) -> Result<ModelResponse, String> {
        self.generate_with_tools_and_schema(history, tools, None)
            .await
    }

    async fn generate_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        schema: Option<&Value>,
    ) -> Result<ModelResponse, String> {
        self.generate_with_tools_and_schema_model_error(history, tools, schema)
            .await
            .map_err(String::from)
    }

    async fn generate_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        schema: Option<&Value>,
    ) -> Result<ModelResponse, ModelError> {
        // Every call streams; a caller that wants no chunks simply ignores them.
        let mut ignore = |_: String| {};
        self.generate_stream_with_tools_and_schema_model_error(history, tools, schema, &mut ignore)
            .await
    }

    async fn generate_stream_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.generate_stream_with_tools_and_schema(history, tools, None, on_chunk)
            .await
    }

    async fn generate_stream_with_tools_and_schema(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        schema: Option<&Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.generate_stream_with_tools_and_schema_model_error(history, tools, schema, on_chunk)
            .await
            .map_err(String::from)
    }

    async fn generate_stream_with_tools_and_schema_model_error(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        schema: Option<&Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, ModelError> {
        let mut forward = |event: ModelEvent| {
            if let ModelEvent::Text { text, .. } = event {
                on_chunk(text);
            }
        };
        let messages = wire::from_chat(history);
        let reply = self
            .observed_call(
                &messages,
                tools,
                schema,
                &ModelCallOptions::default(),
                &mut forward,
            )
            .await?;
        Ok(reply.response)
    }

    async fn call(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        schema: Option<&Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        let messages = wire::from_chat(history);
        self.observed_call(&messages, tools, schema, options, on_event)
            .await
    }

    async fn call_messages(
        &self,
        messages: &[WireMessage],
        tools: &[Value],
        schema: Option<&Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        self.observed_call(messages, tools, schema, options, on_event)
            .await
    }
}
