//! The provider model: one streaming call pipeline for all four wire protocols.

use crate::call::{
    AttemptUsage, CallKind, FinishReason, ModelCallOptions, ModelEvent, ModelReply, ModelWarning,
    ResolvedLimits,
};
use crate::effort::{self, Room, Thinking};
use crate::limits;
use crate::proto::{usage_u64, BuildInput, Parsed, StreamFailure, StreamOut, StreamParser, Usage};
use crate::reply_limit::{self, LimitInputs, ReplyLimit};
use crate::sse::SseDecoder;
use crate::transport::{
    error_text, is_retryable_status, parse_gateway_headers, read_body_bounded, request_headers,
    retry_delay_seconds, shared_http_client, RetryDelay, TransportOptions, MAX_ERROR_BODY_BYTES,
    MAX_RETRY_AFTER_SECONDS,
};
use crate::types::{ChatMessage, CostRateProvenance, ModelResponse};
use crate::wire::{self, WireMessage};
use crate::{config, ModelBackend, ModelError, ModelObserver, NEXT_MODEL_OBSERVER_CALL_ID};
use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE};
use reqwest::{Client, RequestBuilder};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Endpoint choices a run learns and keeps.
#[derive(Debug, Default)]
pub(crate) struct RunChoices {
    /// A Chat endpoint rejected `max_completion_tokens`: use `max_tokens`.
    use_max_tokens: AtomicBool,
    /// A Chat endpoint rejected `stream_options`: stop sending it.
    no_stream_options: AtomicBool,
    /// A Responses endpoint rejected `include: ["reasoning.encrypted_content"]`: stop sending it.
    no_encrypted_include: AtomicBool,
    /// An endpoint rejected `parallel_tool_calls`: stop sending it.
    no_parallel_tool_calls: AtomicBool,
    /// An Anthropic-compatible server rejected `thinking.display`: stop sending it.
    no_thinking_display: AtomicBool,
    /// Anthropic thinking blocks the API refused as bound to a different conversation: they stay
    /// out of every later request (a block left out once must stay out).
    dropped_thinking: Mutex<HashSet<u64>>,
    /// What each Anthropic thinking block this model produced or sent is bound to: a hash of the
    /// `system`, `tools` and messages before it. A block whose history was rewritten since
    /// (compaction) is left out before the request goes, and joins `dropped_thinking`.
    bound_thinking: Mutex<crate::proto_anthropic::Bindings>,
}

/// Most refused thinking blocks remembered; beyond it the oldest knowledge is dropped as a whole
/// (the next request that carries one is refused once and the blocks are learned again).
const MAX_DROPPED_THINKING: usize = 16_384;

/// The request body fields that neither `extra_body` nor `extra` may name, whether or not a request carries them.
fn protected_body_members(provider: &str) -> &'static [&'static str] {
    match provider {
        "openai_chat" => &[
            "model",
            "messages",
            "temperature",
            "max_completion_tokens",
            "stream",
            "tools",
        ],
        "openai_responses" => &[
            "model",
            "input",
            "max_output_tokens",
            "stream",
            "tools",
            "store",
        ],
        "anthropic" => &[
            "model",
            "messages",
            "system",
            "max_tokens",
            "temperature",
            "stream",
            "tools",
        ],
        "gemini" => &["contents", "systemInstruction", "tools"],
        _ => &[],
    }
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
    /// Ask for the model's reasoning as readable summaries (`reasoning_display`; on unless set to
    /// `omitted`).
    pub show_reasoning: bool,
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
    /// One deadline for the whole call (every attempt and every wait between attempts), only
    /// when the caller sets one.
    timeout: Option<Duration>,
    /// A timeout that was set and is not a positive finite number: the call is refused.
    invalid_timeout: bool,
    /// The error is a configuration error of every call.
    client: Result<Client, String>,
    transport: TransportOptions,
    observer: Option<Arc<dyn ModelObserver>>,
    extra_headers: HeaderMap,
    extra_body: Option<Value>,
    /// The members of the configuration's `extra`: sent in the body of every request as given.
    extra_members: Option<Value>,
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
            show_reasoning: true,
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
            invalid_timeout: false,
            client: shared_http_client(),
            transport: TransportOptions::default(),
            observer: None,
            extra_headers: HeaderMap::new(),
            extra_body: None,
            extra_members: None,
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

    /// Whether the reasoning comes back as readable summaries.
    pub fn with_reasoning_summaries(mut self, show: bool) -> Self {
        self.show_reasoning = show;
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
    ///
    /// `extra_headers` cannot set the provider credential (`Authorization`, `x-api-key`,
    /// `x-goog-api-key`), any `Proxy-*` header or the message framing: each is a configuration
    /// error. The key goes in `api_key`, in the header the protocol takes it in, so a gateway that
    /// wants `Authorization: Bearer` cannot be reached over the Anthropic or Gemini protocol.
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
            let protected = protected_body_members(&self.provider);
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

    /// The `extra` of a model configuration, whose members go into the body of every request of every protocol, as
    /// given. They follow the rules of `extra_body` for what Rust writes itself; a member that `extra_body` sets too
    /// is refused, as neither would win. Set after [`Self::with_gateway_options`].
    pub fn with_extra_members(mut self, extra: Option<&Value>) -> Self {
        let Some(extra) = extra.filter(|value| !value.is_null()) else {
            return self;
        };
        let error = match extra.as_object() {
            None => Some("ModelConfigurationError: extra must be a JSON object".to_string()),
            Some(members) => {
                let protected = protected_body_members(&self.provider);
                let gateway = self.extra_body.as_ref().and_then(Value::as_object);
                members.iter().find_map(|(key, value)| {
                    if protected.contains(&key.as_str()) {
                        return Some(format!(
                            "ModelConfigurationError: extra cannot override provider request field '{key}'"
                        ));
                    }
                    let other = gateway?.get(key)?;
                    let both = if crate::MERGED_BODY_OBJECTS.contains(&key.as_str()) {
                        let option = value
                            .as_object()?
                            .keys()
                            .find(|option| other.get(option.as_str()).is_some())?;
                        format!("{key}.{option}")
                    } else {
                        key.clone()
                    };
                    Some(format!(
                        "ModelConfigurationError: extra and extra_body both set '{both}'"
                    ))
                })
            }
        };
        if let Some(error) = error {
            self.gateway_config_error.get_or_insert(error);
        }
        self.extra_members = Some(extra.clone());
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

    /// One deadline for the whole call: every attempt, every wait between attempts and the
    /// streamed reply. A call that runs it out ends with `request exceeded the configured deadline
    /// of N.N s` and is not retried. Unset by default: a streamed reply may run as long as chunks
    /// keep arriving within the idle limit. Between 0.1 s and a day; a value that is not a
    /// positive finite number makes the call fail with a configuration error.
    pub fn with_timeout_seconds(mut self, seconds: f64) -> Self {
        self.invalid_timeout = !(seconds.is_finite() && seconds > 0.0);
        self.timeout =
            (!self.invalid_timeout).then(|| Duration::from_secs_f64(seconds.clamp(0.1, 86_400.0)));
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
            summary_thinking_budget: effort::summary_budget_in_limit(
                &self.provider,
                &self.model,
                self.reasoning_effort
                    .as_deref()
                    .filter(|effort| *effort != "default"),
            ),
        }
    }

    fn validate(&self) -> Result<(), ModelError> {
        if let Some(error) = self
            .gateway_config_error
            .as_ref()
            .or(self.client.as_ref().err())
        {
            return Err(ModelError::Configuration(error.clone()));
        }
        if let Some(message) =
            config::missing_api_key_error(&self.provider, &self.base_url, &self.api_key)
        {
            return Err(ModelError::MissingCredential {
                message,
                variables: config::api_key_env_names(&self.provider)
                    .iter()
                    .map(|name| (*name).to_string())
                    .collect(),
            });
        }
        if !self.api_key.is_empty() {
            self.credential()?;
        }
        if let Some(error) = config::base_url_error(&self.base_url) {
            return Err(ModelError::Configuration(error.into()));
        }
        if self.temperature.is_some_and(|value| !value.is_finite()) {
            return Err(ModelError::Configuration(
                "temperature must be finite".into(),
            ));
        }
        if self.invalid_timeout {
            return Err(ModelError::Configuration(
                "timeout must be a positive finite number".into(),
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

    /// The header that carries the API key, with its value.
    fn credential(&self) -> Result<(&'static str, HeaderValue), ModelError> {
        let (name, value) = match self.provider.as_str() {
            "anthropic" => ("x-api-key", self.api_key.clone()),
            "gemini" => ("x-goog-api-key", self.api_key.clone()),
            _ => ("authorization", format!("Bearer {}", self.api_key)),
        };
        // the error names the fault and never the key
        let mut value = HeaderValue::from_str(&value).map_err(|_| {
            ModelError::Configuration(
                "api_key holds a character an HTTP header cannot carry, such as a line break at its end"
                    .into(),
            )
        })?;
        value.set_sensitive(true);
        Ok((name, value))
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
            "gemini" => format!(
                "{base}/models/{}:streamGenerateContent?alt=sse",
                crate::config::gemini_model_id(&self.model)
            ),
            "openai_responses" => format!("{base}/responses"),
            _ if self.base_url.ends_with("/chat/completions") => self.base_url.clone(),
            _ => format!("{base}/chat/completions"),
        }
    }

    fn build_body(&self, input: &BuildInput<'_>) -> Result<Value, String> {
        let mut body = match self.provider.as_str() {
            "anthropic" => crate::proto_anthropic::request_body(input),
            "gemini" => crate::proto_gemini::request_body(input),
            "openai_responses" => crate::proto_responses::request_body(input),
            _ => crate::proto_chat::request_body(input),
        }?;
        crate::merge_body_members(&mut body, self.extra_members.as_ref(), "extra")?;
        Ok(body)
    }

    fn new_parser(&self) -> Box<dyn StreamParser> {
        match self.provider.as_str() {
            "anthropic" => Box::<crate::proto_anthropic::AnthropicStream>::default(),
            "gemini" => Box::<crate::proto_gemini::GeminiStream>::default(),
            "openai_responses" => Box::<crate::proto_responses::ResponsesStream>::default(),
            _ => Box::<crate::proto_chat::ChatStream>::default(),
        }
    }

    fn http_request(&self, body: &Value) -> Result<RequestBuilder, ModelError> {
        let url = self.endpoint();
        let mut own = HeaderMap::new();
        own.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if self.provider == "anthropic" {
            own.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        }
        // the credential goes in the provider's header when there is one; a caller's header of
        // the same name never replaces it
        if !self.api_key.is_empty() {
            let (name, value) = self.credential()?;
            own.insert(name, value);
        }
        let body = serde_json::to_vec(body).unwrap_or_default();
        // no client timeout here: `attempt` holds the one configured deadline, so a late request
        // ends the same way whichever part of it was slow
        Ok(self
            .client
            .as_ref()
            .map_err(|error| ModelError::Configuration(error.clone()))?
            .post(&url)
            .headers(request_headers(&self.extra_headers, own))
            .body(body))
    }

    /// The temperature a request carries: the caller's, except on an Anthropic model that accepts
    /// none but 1 (see [`crate::limits::anthropic_takes_temperature`]), where another value is
    /// left out and [`Self::temperature_warning`] says so. Such a request is refused by the
    /// provider every time, so the configuration could never work as written.
    fn sent_temperature(&self) -> Option<f64> {
        self.temperature.filter(|temperature| {
            self.provider != "anthropic"
                || crate::limits::anthropic_takes_temperature(&self.model, *temperature)
        })
    }

    /// The warning of a call whose configured temperature is not sent.
    fn temperature_warning(&self) -> Option<ModelWarning> {
        let temperature = self.temperature?;
        self.sent_temperature().is_none().then(|| ModelWarning {
            code: "temperature_dropped".into(),
            message: format!(
                "temperature {temperature} was not sent: {} accepts only temperature 1",
                self.model
            ),
        })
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
        let mut body = self.build_body(&BuildInput {
            model: &self.model,
            messages,
            tools,
            schema,
            temperature: self.sent_temperature(),
            reply_limit,
            effort,
            thinking,
            preserve_thinking: self.preserve_thinking,
            show_reasoning: self.show_reasoning,
            send_display: !self.choices.no_thinking_display.load(Ordering::Relaxed),
            store: self.store,
            caching: self.anthropic_prompt_caching,
            use_max_tokens_field: self.choices.use_max_tokens.load(Ordering::Relaxed),
            include_usage: self.include_usage(),
            include_encrypted_reasoning: !self.choices.no_encrypted_include.load(Ordering::Relaxed),
            parallel_tool_calls: !self.choices.no_parallel_tool_calls.load(Ordering::Relaxed),
            extra_body: self.extra_body.as_ref(),
        })?;
        if self.provider == "anthropic" {
            crate::proto_anthropic::remove_thinking(&mut body, &self.dropped_thinking());
        }
        Ok(body)
    }

    fn bound_thinking(&self) -> std::sync::MutexGuard<'_, crate::proto_anthropic::Bindings> {
        self.choices
            .bound_thinking
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Before an Anthropic request goes: leave out the thinking blocks that are no longer valid
    /// in it. A thinking block is tied to the `system`, `tools` and messages it was produced
    /// after; once that history is rewritten (compaction keeps the last turns under a new
    /// summary) the models that check it refuse the block or take the request and bill the dead
    /// block on every later one. The other models read it as before, and one that thinks to a
    /// budget thinks no more in a turn whose first block is gone: there it stays.
    /// So a block whose prefix changed goes, with every thinking
    /// block after it, and stays out. A summary request may be another conversation than the one
    /// its messages come from (its own instructions, no tools): it keeps only the blocks known to
    /// be bound to the prefix they have in it, as those of a request that repeats the run's own
    /// prefix are (and so reads the run's cache). It binds no block it sees for the first time,
    /// and what it leaves out stays valid in the run.
    /// Returns how many stale blocks it left out (a summary's blocks are not counted).
    fn leave_out_stale_thinking(
        &self,
        body: &mut Value,
        messages: &[WireMessage],
        summary: bool,
    ) -> usize {
        let checked = crate::limits::anthropic_surface(&self.model).checks_thinking_prefix;
        if !(summary || checked) || !crate::proto_anthropic::has_thinking(body) {
            return 0;
        }
        // hashed before the lock is taken: a long history is megabytes
        let hashes = crate::proto_anthropic::prefix_hashes(body);
        let stale = {
            let mut bound = self.bound_thinking();
            for (key, prefix) in crate::proto_anthropic::stored_bindings(messages) {
                bound.bind(key, prefix);
            }
            if summary {
                crate::proto_anthropic::unproven_thinking(body, &hashes, &bound)
            } else {
                crate::proto_anthropic::stale_thinking(body, &hashes, &mut bound)
            }
        };
        let count = if summary { 0 } else { stale.len() };
        // for this request only: the model object serves other histories in which the block holds
        crate::proto_anthropic::remove_thinking_at(body, &stale);
        count
    }

    /// After an Anthropic reply: its thinking blocks are bound to the request that produced them.
    fn bind_reply_thinking(&self, sent: &Value, reasoning: &mut [crate::wire::ReasoningPart]) {
        let keys: Vec<u64> = reasoning
            .iter()
            .filter_map(crate::proto_anthropic::reply_thinking_key)
            .collect();
        if keys.is_empty() {
            return;
        }
        let Some(prefix) = crate::proto_anthropic::prefix_hashes(sent).last().copied() else {
            return;
        };
        crate::proto_anthropic::record_binding(reasoning, prefix);
        let mut bound = self.bound_thinking();
        for key in keys {
            bound.bind(key, prefix);
        }
    }

    fn dropped_thinking(&self) -> std::sync::MutexGuard<'_, HashSet<u64>> {
        self.choices
            .dropped_thinking
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// After Anthropic refused `sent` because a thinking block is bound to a different
    /// conversation: remember the blocks to leave out (the one the error names and every thinking
    /// block after it). False when there is none to leave out.
    fn drop_unbound_thinking(&self, sent: &Value, error: &str) -> bool {
        let keys = crate::proto_anthropic::unbound_thinking(sent, error);
        let mut dropped = self.dropped_thinking();
        if dropped.len() + keys.len() > MAX_DROPPED_THINKING {
            dropped.clear();
        }
        let before = dropped.len();
        dropped.extend(keys);
        dropped.len() > before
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

/// The most kept of a reply that is one JSON body, to read the usage it reports.
const MAX_JSON_REPLY_BYTES: usize = 8 * 1024 * 1024;

/// Whether a body starts as a JSON object does, which no event stream does.
fn starts_object(body: &[u8]) -> bool {
    body.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{')
}

/// Keep the start of a reply in which no event has been decoded yet.
fn keep_head(head: &mut Vec<u8>, chunk: &[u8]) {
    let room = MAX_JSON_REPLY_BYTES.saturating_sub(head.len());
    head.extend_from_slice(&chunk[..chunk.len().min(room)]);
    if !starts_object(head) {
        head.truncate(MAX_ERROR_BODY_BYTES);
    }
}

/// How an attempt failed.
enum AttemptError {
    Http {
        status: u16,
        retry_after: Option<String>,
        /// The reply body as read (at most 64 KiB), for classification.
        body: String,
        /// The body as an error message repeats it (at most 4 KiB).
        text: String,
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
    /// Anthropic: a thinking block in the history is bound to a different conversation (the
    /// history before it was rewritten).
    ThinkingUnbound,
    MaxCompletionTokensRejected,
    StreamOptionsRejected,
    /// Responses: `include: ["reasoning.encrypted_content"]` refused (a model or a compatible
    /// server without encrypted reasoning).
    EncryptedIncludeRejected,
    ParallelToolCallsRejected,
    Length,
    Context,
    Other,
}

/// How a server says it does not take a request field.
const REJECTED_WORDS: &[&str] = &[
    "unsupported parameter",
    "unsupported_parameter",
    "unrecognized",
    "unknown parameter",
    "unknown field",
    // Google APIs behind a gateway: "Unknown name \"x\" at 'generation_config': Cannot find field."
    "unknown name",
    "not supported",
    "extra inputs",
    "additional properties",
    "extra fields",
];

pub(crate) fn classify_bad_request(body: &str) -> BadRequest {
    let text = body.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    // Anthropic: "messages.3.content.0: Invalid `signature` in `thinking` block. The block is
    // bound to a different conversation. ..."
    if text.contains("bound to a different conversation") {
        return BadRequest::ThinkingUnbound;
    }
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
        // llama.cpp: "request (N tokens) exceeds the available context size (M tokens)", type
        // `exceed_context_size_error`
        "context size",
        "exceed_context_size",
        // TGI: "`inputs` must have less than N tokens. Given: M"
        "inputs` must have less than",
    ]) {
        return BadRequest::Context;
    }
    let rejected_word = has(REJECTED_WORDS);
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
        // Vertex: "maxOutputTokens value of N but the supported range is from 1 to M"
        "supported range",
    ]);
    if text.contains("stream_options") && rejected_word {
        return BadRequest::StreamOptionsRejected;
    }
    if text.contains("parallel_tool_calls") && rejected_word {
        return BadRequest::ParallelToolCallsRejected;
    }
    if text.contains("encrypted") && (rejected_word || text.contains("invalid value")) {
        return BadRequest::EncryptedIncludeRejected;
    }
    if text.contains("max_completion_tokens") && rejected_word && !too_large {
        return BadRequest::MaxCompletionTokensRejected;
    }
    if has(&[
        "max_tokens",
        "max_completion_tokens",
        "max_output_tokens",
        "maxoutputtokens",
        // TGI: "`inputs` tokens + `max_new_tokens` must be <= N"
        "max_new_tokens",
        "max tokens",
        "output tokens",
        "completion tokens",
    ]) && too_large
    {
        return BadRequest::Length;
    }
    BadRequest::Other
}

/// The usage a whole JSON reply (not an event stream) reports, read in its protocol's shape and
/// counted as the stream parsers count: the prompt count includes cached and cache-write tokens,
/// the completion count includes reasoning tokens.
fn json_reply_usage(provider: &str, reply: &Value) -> Usage {
    let get = |pointer: &str| usage_u64(reply, pointer);
    let (prompt, cached, cache_write, completion, reasoning) = match provider {
        "anthropic" => {
            let cached = get("/usage/cache_read_input_tokens").unwrap_or(0);
            let cache_write = get("/usage/cache_creation_input_tokens").unwrap_or(0);
            (
                get("/usage/input_tokens").map(|input| input + cached + cache_write),
                cached,
                cache_write,
                get("/usage/output_tokens"),
                get("/usage/output_tokens_details/thinking_tokens").unwrap_or(0),
            )
        }
        "gemini" => {
            let thoughts = get("/usageMetadata/thoughtsTokenCount").unwrap_or(0);
            (
                get("/usageMetadata/promptTokenCount"),
                get("/usageMetadata/cachedContentTokenCount").unwrap_or(0),
                0,
                // a reply that only thought has no candidate count
                Some(
                    get("/usageMetadata/candidatesTokenCount")
                        .map_or(thoughts, |count| count.saturating_add(thoughts)),
                ),
                thoughts,
            )
        }
        "openai_responses" => (
            get("/usage/input_tokens"),
            get("/usage/input_tokens_details/cached_tokens").unwrap_or(0),
            0,
            get("/usage/output_tokens"),
            get("/usage/output_tokens_details/reasoning_tokens").unwrap_or(0),
        ),
        _ => (
            get("/usage/prompt_tokens"),
            get("/usage/prompt_tokens_details/cached_tokens")
                .or_else(|| get("/usage/prompt_cache_hit_tokens"))
                .unwrap_or(0),
            0,
            get("/usage/completion_tokens"),
            get("/usage/completion_tokens_details/reasoning_tokens").unwrap_or(0),
        ),
    };
    let mut usage = Usage {
        prompt: prompt.unwrap_or(0),
        cached,
        cache_write,
        completion: completion.unwrap_or(0),
        reasoning,
        reported: prompt.is_some(),
        cost: None,
    };
    if provider == "openai_chat" {
        crate::proto_chat::count_reasoning(&mut usage, get("/usage/total_tokens"));
    }
    usage
}

impl ProviderModel {
    /// Run one model call: every call is a streaming request, retried on 429, 5xx and broken
    /// streams, with the reply limit, thinking and fallbacks of the plan. It has no total deadline
    /// unless the caller set a `timeout`, which then bounds the whole call (every attempt and
    /// every wait between attempts) and is not retried once it has run out.
    pub async fn call_wire(
        &self,
        messages: &[WireMessage],
        tools: &[Value],
        schema: Option<&Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        self.call_attempts(messages, tools, schema, options, on_event, true)
            .await
    }

    /// [`Self::call_wire`]. `repeat_after_text` is false for a caller that takes the reply's text
    /// as plain chunks, which carry no attempt number and cannot be taken back: once text went
    /// out, a stream that breaks ends the call where it would otherwise start again.
    async fn call_attempts(
        &self,
        messages: &[WireMessage],
        tools: &[Value],
        schema: Option<&Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
        repeat_after_text: bool,
    ) -> Result<ModelReply, ModelError> {
        self.validate()?;
        let text_sent = AtomicBool::new(false);
        let mut observed = |event: ModelEvent| {
            if matches!(event, ModelEvent::Text { .. }) {
                text_sent.store(true, Ordering::Relaxed);
            }
            on_event(event)
        };
        let on_event: &mut (dyn FnMut(ModelEvent) + Send) = &mut observed;
        let kept_text = || {
            (!repeat_after_text && text_sent.load(Ordering::Relaxed))
                .then_some("not repeated: text of the reply had already gone to the chunk callback")
        };
        let started = Instant::now();
        // the caller's timeout is one deadline for the whole call: attempts and the waits between
        // them
        let deadline = self.timeout.map(|total| started + total);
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
            reply_limit::summary_reply_limit(
                options.summary_text_tokens,
                resolved.summary_thinking_budget,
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
        let mut unbound_retry_used = false;
        let mut dropped_fields: Vec<&'static str> = Vec::new();
        let mut limit_override: Option<Option<u32>> = None;
        let mut failed: Vec<AttemptUsage> = Vec::new();
        let mut warnings: Vec<ModelWarning> = Vec::new();
        if let Some(warning) = self.temperature_warning() {
            on_event(ModelEvent::Warning(warning.clone()));
            warnings.push(warning);
        }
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
            let mut body = match self.request_body(messages, tools, schema, limit_sent, &thinking) {
                Ok(body) => body,
                Err(error) => {
                    return Err(ModelError::Configuration(error).after_billed_attempts(failed))
                }
            };
            if self.provider == "anthropic" {
                let stale = self.leave_out_stale_thinking(&mut body, messages, summary);
                if stale > 0 && !warnings.iter().any(|w| w.code == "thinking_dropped") {
                    let warning = ModelWarning {
                        code: "thinking_dropped".into(),
                        message: format!(
                            "{stale} thinking block{} left out: the history before {} was rewritten",
                            if stale == 1 { " was" } else { "s were" },
                            if stale == 1 { "it" } else { "them" },
                        ),
                    };
                    on_event(ModelEvent::Warning(warning.clone()));
                    warnings.push(warning);
                }
            }
            let outcome = self.attempt(&body, attempt, deadline, on_event).await;
            let sent = body;
            let error = match outcome {
                Ok((parsed, reported_cost)) => {
                    let mut reply = self.finish_reply(
                        parsed,
                        reported_cost,
                        tools,
                        failed,
                        warnings,
                        attempt,
                        limit_sent,
                        started,
                    );
                    if self.provider == "anthropic" && !summary {
                        self.bind_reply_thinking(&sent, &mut reply.reasoning);
                    }
                    return Ok(reply);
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
                    text,
                } => {
                    // 422 is how FastAPI-style servers (and TGI) refuse a request's fields
                    if status == 400 || status == 422 {
                        let kind = classify_bad_request(&body);
                        // a thinking block the history's rewriting unbound: once per call, the
                        // blocks the API names go and the request is sent again
                        let unbound = kind == BadRequest::ThinkingUnbound
                            && self.provider == "anthropic"
                            && !std::mem::replace(&mut unbound_retry_used, true)
                            && self.drop_unbound_thinking(&sent, &body);
                        let handled = if unbound {
                            Ok(Some(
                                "thinking blocks bound to an earlier conversation were refused: retrying without them"
                                    .to_string(),
                            ))
                        } else {
                            self.handle_bad_request(
                                kind,
                                &text,
                                &sent,
                                &mut dropped_fields,
                                limit_sent,
                                window,
                                options,
                                &mut length_retry_used,
                                &mut strict_retry_used,
                                &mut limit_override,
                            )
                        };
                        let handled = match handled {
                            Ok(handled) => handled,
                            Err(error) => return Err(error.after_billed_attempts(failed)),
                        };
                        if let Some(reason) = handled {
                            attempt += 1;
                            on_event(ModelEvent::Retry {
                                attempt,
                                reason,
                                status: Some(status),
                                delay_ms: 0,
                                // A refused request is not billed.
                                usage: None,
                            });
                            continue;
                        }
                    }
                    let next = if !is_retryable_status(status)
                        || transport_retries >= self.retry_attempts
                    {
                        Err(ModelError::ProviderResponse {
                            status: Some(status),
                            message: text,
                            retry_after_seconds: None,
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
                    let next = if let Some(kept) = kept_text() {
                        Err(ModelError::BrokenStream(format!("{message}; {kept}")))
                    } else if transport_retries >= self.retry_attempts {
                        Err(ModelError::BrokenStream(message))
                    } else {
                        Ok((message, None, None))
                    };
                    (next, usage)
                }
                AttemptError::Stream(failure, usage) => {
                    let next = match failure {
                        StreamFailure::Retryable(message) if kept_text().is_some() => {
                            Err(ModelError::ProviderResponse {
                                status: None,
                                message: format!("{message}; {}", kept_text().unwrap_or_default()),
                                retry_after_seconds: None,
                            })
                        }
                        StreamFailure::Retryable(message)
                            if transport_retries < self.retry_attempts =>
                        {
                            Ok((message, None, None))
                        }
                        StreamFailure::Retryable(message) | StreamFailure::Fatal(message) => {
                            Err(ModelError::ProviderResponse {
                                status: None,
                                message,
                                retry_after_seconds: None,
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
            if usage.reported || usage.completion > 0 || usage.cost.is_some() {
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
            let (mut reason, status, retry_after) = match next {
                Ok(retry) => retry,
                Err(error) => return Err(error.after_billed_attempts(failed)),
            };
            let asked = retry_after
                .as_deref()
                .and_then(|value| crate::transport::parse_retry_after(value, clock.now()));
            let delay = match retry_delay_seconds(
                retry_after.as_deref(),
                transport_retries,
                &self.transport,
            ) {
                RetryDelay::After(delay) => delay,
                // a `Retry-After` above the backoff maximum is waited for: with a deadline when it
                // leaves the time (checked below), without one up to a limit
                RetryDelay::TooLong { asked, delay }
                    if deadline.is_some() || asked <= MAX_RETRY_AFTER_SECONDS =>
                {
                    delay
                }
                RetryDelay::TooLong { asked, .. } => {
                    return Err(ModelError::ProviderResponse {
                        status,
                        message: format!(
                            "{reason}: the provider asked to wait {asked:.0} s before a retry, longer than a call without a timeout waits ({:.0} s)",
                            self.transport.backoff_max().max(MAX_RETRY_AFTER_SECONDS)
                        ),
                        retry_after_seconds: Some(asked),
                    }
                    .after_billed_attempts(failed));
                }
            };
            if let Some(deadline) = deadline {
                let left = deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64();
                if delay >= left {
                    // the wait would end past the deadline: the call ends now, and says so when
                    // it is the provider that asked for the wait
                    let error = match asked {
                        Some(asked) => ModelError::ProviderResponse {
                            status,
                            message: format!(
                                "{reason}: the provider asked to wait {asked:.0} s before a retry; the wait of {delay:.1} s with jitter does not fit in the {left:.1} s left of the request deadline ({:.1} s)",
                                self.timeout.unwrap_or_default().as_secs_f64()
                            ),
                            retry_after_seconds: Some(asked),
                        },
                        None => self.deadline_error(),
                    };
                    return Err(error.after_billed_attempts(failed));
                }
            }
            if let Some(asked) = asked {
                reason = format!("{reason}: the provider asked to wait {asked:.0} s");
            }
            transport_retries += 1;
            let usage = failed
                .last()
                .filter(|last| last.attempt == attempt)
                .cloned();
            attempt += 1;
            on_event(ModelEvent::Retry {
                attempt,
                reason,
                status,
                delay_ms: (delay * 1000.0) as u64,
                usage,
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
            effort::plan_summary_thinking(
                &self.provider,
                &self.model,
                effort,
                limit_sent,
                options.summary_text_tokens,
            )
        } else {
            let room =
                match (limit_sent, window, options.prompt) {
                    (Some(limit), _, _) => Room::Limit(limit),
                    (None, Some(window), Some(prompt)) => Room::Computed(
                        effort::room_without_limit(window, prompt.tokens, options.first_request),
                    ),
                    (None, Some(window), None) => Room::Computed(window as i64 / 4),
                    (None, None, _) => Room::Unbounded,
                };
            effort::plan_turn_thinking(&self.provider, &self.model, effort, room)
        }
    }

    /// A 400's recovery. `Ok(Some(reason))` retries; `Ok(None)` is not handled
    /// here; `Err` ends the call.
    #[allow(clippy::too_many_arguments)]
    fn handle_bad_request(
        &self,
        kind: BadRequest,
        body: &str,
        sent: &Value,
        dropped_fields: &mut Vec<&'static str>,
        limit_sent: Option<u32>,
        window: Option<u64>,
        options: &ModelCallOptions,
        length_retry_used: &mut bool,
        strict_retry_used: &mut bool,
        limit_override: &mut Option<Option<u32>>,
    ) -> Result<Option<String>, ModelError> {
        // A field is dropped only when the refused request carried it (another call may have
        // dropped it from later requests already), and once per call.
        let text = body.to_ascii_lowercase();
        let display = sent.pointer("/thinking/display").is_some()
            && text.contains("display")
            && REJECTED_WORDS.iter().any(|word| text.contains(word));
        let refused = if display {
            Some((
                "/thinking/display",
                &self.choices.no_thinking_display,
                "thinking.display rejected: retrying without it",
            ))
        } else {
            match kind {
                BadRequest::MaxCompletionTokensRejected => Some((
                    "/max_completion_tokens",
                    &self.choices.use_max_tokens,
                    "max_completion_tokens rejected: retrying with max_tokens",
                )),
                BadRequest::StreamOptionsRejected => Some((
                    "/stream_options",
                    &self.choices.no_stream_options,
                    "stream_options rejected: retrying without it",
                )),
                BadRequest::EncryptedIncludeRejected => Some((
                    "/include",
                    &self.choices.no_encrypted_include,
                    "include reasoning.encrypted_content rejected: retrying without it",
                )),
                BadRequest::ParallelToolCallsRejected => Some((
                    "/parallel_tool_calls",
                    &self.choices.no_parallel_tool_calls,
                    "parallel_tool_calls rejected: retrying without it",
                )),
                _ => None,
            }
        };
        if let Some((field, flag, reason)) = refused {
            if sent.pointer(field).is_some() && !dropped_fields.contains(&field) {
                dropped_fields.push(field);
                flag.store(true, Ordering::Relaxed);
                return Ok(Some(reason.into()));
            }
        }
        match kind {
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

    /// The error of a call that ran out the caller's deadline.
    fn deadline_error(&self) -> ModelError {
        ModelError::RequestTransport(format!(
            "request exceeded the configured deadline of {:.1} s",
            self.timeout.unwrap_or_default().as_secs_f64()
        ))
    }

    async fn attempt(
        &self,
        body: &Value,
        attempt: u32,
        deadline: Option<Instant>,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<(Parsed, Option<f64>), AttemptError> {
        // A total deadline applies only when the caller set one.
        let Some(deadline) = deadline else {
            return self
                .attempt_inner(body, attempt, on_event, &mut Usage::default())
                .await
                .map_err(|error| self.without_secrets(error));
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(AttemptError::Fatal(self.deadline_error(), Usage::default()));
        }
        // what the attempt reported before the deadline ended it: the provider bills it
        let mut reported = Usage::default();
        let run = self.attempt_inner(body, attempt, on_event, &mut reported);
        match tokio::time::timeout(left, run).await {
            // A limit of the attempt (connecting, the response headers, silence) can end with the deadline: the deadline
            // is then what ended the call.
            Ok(Err(AttemptError::Network(_))) if Instant::now() >= deadline => {
                Err(AttemptError::Fatal(self.deadline_error(), reported))
            }
            Ok(Err(AttemptError::Broken(_, usage))) if Instant::now() >= deadline => {
                Err(AttemptError::Fatal(self.deadline_error(), usage))
            }
            Ok(result) => result.map_err(|error| self.without_secrets(error)),
            Err(_) => Err(AttemptError::Fatal(self.deadline_error(), reported)),
        }
    }

    /// An attempt's failure with the request's credentials taken out of every text that came
    /// from the reply.
    fn secrets(&self) -> Vec<String> {
        crate::transport::request_secrets(&self.base_url, &self.api_key, &self.extra_headers)
    }

    fn without_secrets(&self, error: AttemptError) -> AttemptError {
        let secrets = self.secrets();
        let clean = |text: String| crate::transport::without_secrets(text, &secrets);
        match error {
            AttemptError::Http {
                status,
                retry_after,
                body,
                text,
            } => AttemptError::Http {
                status,
                retry_after,
                body: clean(body),
                text: clean(text),
            },
            AttemptError::Network(message) => AttemptError::Network(clean(message)),
            AttemptError::Broken(message, usage) => AttemptError::Broken(clean(message), usage),
            AttemptError::Stream(StreamFailure::Retryable(message), usage) => {
                AttemptError::Stream(StreamFailure::Retryable(clean(message)), usage)
            }
            AttemptError::Stream(StreamFailure::Fatal(message), usage) => {
                AttemptError::Stream(StreamFailure::Fatal(clean(message)), usage)
            }
            AttemptError::Fatal(
                ModelError::ProviderResponse {
                    status,
                    message,
                    retry_after_seconds,
                },
                usage,
            ) => AttemptError::Fatal(
                ModelError::ProviderResponse {
                    status,
                    message: clean(message),
                    retry_after_seconds,
                },
                usage,
            ),
            fatal @ AttemptError::Fatal(..) => fatal,
        }
    }

    async fn attempt_inner(
        &self,
        body: &Value,
        attempt: u32,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
        reported: &mut Usage,
    ) -> Result<(Parsed, Option<f64>), AttemptError> {
        let request = self
            .http_request(body)
            .map_err(|error| AttemptError::Fatal(error, Usage::default()))?;
        let sent = tokio::time::timeout(self.transport.headers_timeout(), request.send()).await;
        let response = match sent {
            Err(_) => {
                return Err(AttemptError::Network(format!(
                    "no response headers within {:.1} s",
                    self.transport.headers_timeout().as_secs_f64()
                )))
            }
            Ok(Err(error)) => {
                // The call's error names the endpoint itself (see `AttemptError::Network`).
                return Err(AttemptError::Network(
                    crate::transport::transport_error_text(&error.without_url()),
                ));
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
            // bounded in time and size: a proxy can stall an error body or send a huge one
            let (bytes, complete) = read_body_bounded(
                response,
                MAX_ERROR_BODY_BYTES,
                self.transport.idle_timeout(),
            )
            .await;
            return Err(AttemptError::Http {
                status: status.as_u16(),
                retry_after,
                body: crate::transport::error_body(&bytes, complete, &self.secrets()),
                text: error_text(&bytes, complete, &self.secrets()),
            });
        }
        let mut reported_cost = crate::usage::provider_reported_cost(None, response.headers())
            .map_err(|error| AttemptError::Fatal(error, Usage::default()))?;
        let mut parser = self.new_parser();
        let mut decoder = SseDecoder::new(self.transport.sse_max_line_bytes());
        let mut stream = response.bytes_stream();
        let idle = self.transport.idle_timeout();
        let mut failure: Option<AttemptError> = None;
        // the body's start while no event has been decoded: a server that ignores `stream: true`
        // answers with one JSON body
        let mut head: Option<Vec<u8>> = Some(Vec::new());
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
                        if !events.is_empty() {
                            head = None;
                        }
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
                    Ok(events) => {
                        if !events.is_empty() {
                            head = None;
                        } else if let Some(bytes) = head.as_mut() {
                            keep_head(bytes, &chunk);
                        }
                        events
                    }
                    Err(message) => {
                        let mut usage = parser.usage();
                        usage.cost = reported_cost;
                        return Err(AttemptError::Fatal(ModelError::Other(message), usage));
                    }
                },
            };
            self.feed(&mut *parser, events, attempt, on_event, &mut reported_cost)
                .map_err(|error| stamp_cost(error, reported_cost))?;
            *reported = parser.usage();
            reported.cost = reported_cost;
        }
        // Not an event stream, however long it is and however it ended: repeating the request would
        // get the same answer and be billed again.
        if let Some(bytes) = head.filter(|bytes| starts_object(bytes)) {
            let reply = serde_json::from_slice::<Value>(&bytes).ok();
            // the reply was produced all the same, so what it reports of its usage is kept
            let mut usage = reply.as_ref().map_or_else(Usage::default, |reply| {
                json_reply_usage(&self.provider, reply)
            });
            usage.cost = reported_cost.or_else(|| {
                crate::usage::provider_reported_cost(reply.as_ref(), &HeaderMap::new())
                    .ok()
                    .flatten()
            });
            let shown = &bytes[..bytes.len().min(MAX_ERROR_BODY_BYTES)];
            let complete = reply.is_some() && shown.len() == bytes.len();
            return Err(AttemptError::Fatal(
                ModelError::ProviderResponse {
                    status: Some(status.as_u16()),
                    message: format!(
                        "the provider answered with one JSON body instead of an event stream (ish streams every call; the endpoint must honour \"stream\": true): {}",
                        error_text(shown, complete, &self.secrets())
                    ),
                    retry_after_seconds: None,
                },
                usage,
            ));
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
        repeat_after_text: bool,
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
            .call_attempts(
                messages,
                tools,
                schema,
                options,
                on_event,
                repeat_after_text,
            )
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

    fn settings(&self) -> Vec<crate::settings::ModelSettings> {
        use crate::settings::{AttemptSettings, ImageSettings, ModelSettings, TimeoutSettings};
        let limits = ProviderModel::resolved_limits(self);
        vec![ModelSettings {
            provider: self.provider.clone(),
            name: self.model.clone(),
            base_url: crate::transport::redact_url(&self.base_url),
            temperature: self.sent_temperature(),
            reasoning_display: if self.show_reasoning {
                "summarized"
            } else {
                "omitted"
            },
            preserve_thinking: self.preserve_thinking,
            parallel_tool_calls: !self.choices.no_parallel_tool_calls.load(Ordering::Relaxed),
            store: self.store,
            anthropic_prompt_caching: self.anthropic_prompt_caching,
            context_window_tokens: limits.context_window,
            max_output_tokens: limits.reply_limit.or(limits
                .requires_reply_limit
                .then_some(crate::reply_limit::ANTHROPIC_DEFAULT_REPLY_LIMIT)),
            image_limits: ImageSettings::of(&limits),
            retries: AttemptSettings::of(self.retry_attempts, &self.transport),
            timeouts: TimeoutSettings::of(
                &self.transport,
                self.timeout.map(|timeout| timeout.as_secs_f64()),
            ),
            sse_max_line_bytes: self.transport.sse_max_line_bytes(),
            reasoning_effort: limits.reasoning_effort,
        }]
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
        // Every call streams; a caller that wants no chunks gets none.
        let messages = wire::from_chat(history);
        let reply = self
            .observed_call(
                &messages,
                tools,
                schema,
                &ModelCallOptions::default(),
                &mut |_| {},
                true,
            )
            .await?;
        Ok(reply.into_billed_response())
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
                false,
            )
            .await?;
        Ok(reply.into_billed_response())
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
        self.observed_call(&messages, tools, schema, options, on_event, true)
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
        self.observed_call(messages, tools, schema, options, on_event, true)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_has_no_total_deadline_until_one_is_set() {
        let built = ProviderModel::new(
            "openai_chat".into(),
            "gpt-4.1".into(),
            "http://127.0.0.1:9/v1".into(),
            "k".into(),
            None,
        );
        assert_eq!(built.timeout, None);
        let config = |extra: serde_json::Value| {
            let mut config = serde_json::json!({"model": "gpt-4.1", "api_key": "k"});
            config
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            crate::config::provider_from_config(&config, None).unwrap()
        };
        assert_eq!(config(serde_json::json!({})).timeout, None);
        let set = config(serde_json::json!({"timeout": 2.0}));
        assert_eq!(set.timeout, Some(Duration::from_secs(2)));
    }

    /// No HTTPS client: a configuration error of the call, with nothing sent.
    #[test]
    fn a_model_without_a_client_fails_with_a_configuration_error() {
        let mut model = ProviderModel::new(
            "openai_chat".into(),
            "m".into(),
            "http://127.0.0.1:9/v1".into(),
            "k".into(),
            None,
        );
        model.client = Err("HTTPS cannot be set up".into());
        assert!(matches!(
            model.validate(),
            Err(ModelError::Configuration(error)) if error.contains("HTTPS cannot be set up")
        ));
    }
}
