pub(crate) use crate as models;
pub(crate) use ish_data_plane::types;

use crate::types::{ChatMessage, CostRateProvenance, ModelResponse};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::atomic::AtomicU64;

static NEXT_MODEL_OBSERVER_CALL_ID: AtomicU64 = AtomicU64::new(1);

pub mod call;
pub mod cascade;
pub mod config;
pub mod decisions;
pub mod effort;
pub mod extra;
pub mod gateway;
pub mod host;
pub mod images;
pub mod limits;
pub mod mock;
pub mod openai;
#[cfg(test)]
#[path = "../../ish-testkit/own_home.rs"]
mod own_home;
mod proto;
mod proto_anthropic;
mod proto_chat;
mod proto_gemini;
mod proto_responses;
mod provider;
pub mod providers;
pub mod reply_limit;
pub mod schema_annotations;
mod schema_formats;
pub mod settings;
pub mod sse;
pub mod textcalls;
pub mod transport;
pub mod usage;
pub mod wire;
pub use cascade::ModelCascade;
pub use config::model_backend_from_config;
pub use decisions::{
    decide_from_args, decide_from_args_async, DecisionAnswer, DecisionQuestion, DecisionResponse,
    DecisionsClient, MODEL_DECIDE_MEMBERS,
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

pub use call::{
    AttemptUsage, CallKind, FinishReason, MalformedToolCall, ModelCallOptions, ModelEvent,
    ModelReply, ModelWarning, ResolvedLimits, TotalUsage,
};
pub use openai::OpenAIModel;
pub use provider::ProviderModel;
pub use reply_limit::PromptCount;
pub use transport::{RetryClock, TransportOptions};
pub use wire::{ReasoningPart, WireMessage, WirePart, HOLDS_SECRET};

/// Typed model-layer failure. Public `ModelBackend` methods continue exposing
/// strings for compatibility; the cascade uses this form internally.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelError {
    Configuration(String),
    /// The provider's own endpoint needs an API key: none was given and none of `variables`, the
    /// environment variables read for it, is set. Nothing was sent.
    MissingCredential {
        message: String,
        variables: Vec<String>,
    },
    RequestTransport(String),
    ProviderResponse {
        status: Option<u16>,
        message: String,
        /// The wait the provider's `Retry-After` asked for, in seconds, when the call ended
        /// because that wait is too long for it.
        retry_after_seconds: Option<f64>,
    },
    InvalidProviderAccounting(String),
    /// The provider's 400 says input plus output does not fit the window (and the strict-window
    /// retry, when it applied, did not help): the loop compacts and retries.
    ContextOverflow(String),
    /// The provider's 400 says the reply limit is too large, after the halved retry.
    LengthError(String),
    /// W − C − 4,096 is below min(L, 1,024): the request was not sent; compaction runs first.
    RoomTooSmall {
        room: i64,
        needed: u32,
    },
    /// The stream broke, idled out or ended without its terminal event, on every attempt.
    BrokenStream(String),
    Other(String),
    /// `error` ended the call after attempts the provider billed: their usage, in order (the
    /// last attempt's own usage included when it reported any). Read the failure itself with
    /// [`ModelError::cause`] and the usage with [`ModelError::failed_attempts`]; it is shown as
    /// `error` alone.
    AfterBilledAttempts {
        error: Box<ModelError>,
        failed_attempts: Vec<AttemptUsage>,
    },
}

impl ModelError {
    /// The failure that ended the call, without the billed attempts around it.
    pub fn cause(&self) -> &ModelError {
        match self {
            Self::AfterBilledAttempts { error, .. } => error.cause(),
            other => other,
        }
    }

    /// The wait the provider asked for, in seconds, when the call ended because it is too long.
    pub fn retry_after_seconds(&self) -> Option<f64> {
        match self.cause() {
            Self::ProviderResponse {
                retry_after_seconds,
                ..
            } => *retry_after_seconds,
            _ => None,
        }
    }

    /// The usage of every billed attempt of the failed call (empty when none reported usage).
    pub fn failed_attempts(&self) -> &[AttemptUsage] {
        match self {
            Self::AfterBilledAttempts {
                failed_attempts, ..
            } => failed_attempts,
            _ => &[],
        }
    }

    /// The failure with `earlier` billed attempts placed before any it already carries.
    pub fn after_billed_attempts(self, mut earlier: Vec<AttemptUsage>) -> Self {
        if earlier.is_empty() {
            return self;
        }
        let (error, later) = self.into_parts();
        earlier.extend(later);
        Self::AfterBilledAttempts {
            error: Box::new(error),
            failed_attempts: earlier,
        }
    }

    /// The failure itself and the billed attempts' usage.
    pub(crate) fn into_parts(self) -> (ModelError, Vec<AttemptUsage>) {
        match self {
            Self::AfterBilledAttempts {
                error,
                failed_attempts,
            } => {
                let (error, inner) = error.into_parts();
                let mut all = inner;
                all.extend(failed_attempts);
                (error, all)
            }
            other => (other, Vec::new()),
        }
    }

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
                        retry_after_seconds: None,
                    };
                }
            }
        }
        Self::Other(message)
    }

    fn is_terminal_for_cascade(&self) -> bool {
        match self.cause() {
            Self::InvalidProviderAccounting(_) => true,
            Self::ProviderResponse {
                status: Some(status),
                ..
            // 401, 402, 403 and 404 belong to the member (its key, its account's balance, its
            // access, its model name), as a missing key does: the next member may succeed
            } => {
                (400..500).contains(status)
                    && !matches!(*status, 401..=404 | 408 | 409 | 425 | 429)
            }
            Self::ContextOverflow(_) | Self::LengthError(_) | Self::RoomTooSmall { .. } => true,
            Self::Configuration(_)
            | Self::MissingCredential { .. }
            | Self::RequestTransport(_)
            | Self::BrokenStream(_)
            | Self::ProviderResponse { .. }
            | Self::Other(_) => false,
            // `cause()` never returns this variant
            Self::AfterBilledAttempts { .. } => false,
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
            Self::MissingCredential { message, .. } => {
                write!(formatter, "ModelConfigurationError: {message}")
            }
            Self::RequestTransport(message) => write!(formatter, "HTTP request error: {message}"),
            Self::ProviderResponse {
                status: Some(status),
                message,
                ..
            } => write!(formatter, "Model API error ({status}): {message}"),
            Self::ProviderResponse {
                status: None,
                message,
                ..
            } => write!(formatter, "Model response error: {message}"),
            Self::InvalidProviderAccounting(message) => {
                write!(formatter, "ProviderReportedCostError: {message}")
            }
            Self::ContextOverflow(message) | Self::LengthError(message) => {
                write!(formatter, "Model API error (400): {message}")
            }
            Self::RoomTooSmall { room, needed } => write!(
                formatter,
                "request not sent: {room} tokens of room are left for a reply that needs at least {needed}"
            ),
            Self::BrokenStream(message) => write!(formatter, "Model stream error: {message}"),
            Self::Other(message) => formatter.write_str(message),
            Self::AfterBilledAttempts { error, .. } => error.fmt(formatter),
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

/// The compact text of `value`, as `Value::to_string` writes it, without going through the formatter.
fn json_text(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

/// The body members whose options `extra_body` and `extra` write one by one, over what Rust wrote there.
pub(crate) const MERGED_BODY_OBJECTS: [&str; 3] =
    ["stream_options", "chat_template_kwargs", "generationConfig"];

pub(crate) fn merge_extra_body(body: &mut Value, extra_body: Option<&Value>) -> Result<(), String> {
    merge_body_members(body, extra_body, "extra_body")
}

/// Write the members a caller gave under `label` into a request body. A member Rust wrote is refused, except an
/// object of [`MERGED_BODY_OBJECTS`], whose options are written one by one.
pub(crate) fn merge_body_members(
    body: &mut Value,
    extra_body: Option<&Value>,
    label: &str,
) -> Result<(), String> {
    let Some(extra_body) = extra_body else {
        return Ok(());
    };
    let extra = extra_body
        .as_object()
        .ok_or_else(|| format!("ModelConfigurationError: {label} must be a JSON object"))?;
    let body_object = body.as_object_mut().ok_or_else(|| {
        "ModelConfigurationError: generated provider request body must be a JSON object".to_string()
    })?;
    for (key, value) in extra {
        if MERGED_BODY_OBJECTS.contains(&key.as_str()) {
            let options = value.as_object().ok_or_else(|| {
                format!("ModelConfigurationError: {label}.{key} must be a JSON object").to_string()
            })?;
            let existing = body_object
                .entry(key.clone())
                .or_insert_with(|| Value::Object(Default::default()));
            let existing = existing.as_object_mut().ok_or_else(|| {
                format!("ModelConfigurationError: generated {key} must be a JSON object")
                    .to_string()
            })?;
            for (option, option_value) in options {
                existing.insert(option.clone(), option_value.clone());
            }
        } else if body_object.contains_key(key) {
            return Err(format!(
                "ModelConfigurationError: {label} cannot override provider request field '{key}'"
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
    /// Why this backend's configuration refuses every request: what its first request would answer, without one. A
    /// cascade answers for its first refused member.
    fn refused_configuration(&self) -> Option<String> {
        None
    }
    /// Why no call of this backend can succeed, as far as its configuration says. A cascade moves on from a refused
    /// member, so it answers only when every member is refused, with the first one's error.
    fn never_succeeds(&self) -> Option<String> {
        self.refused_configuration()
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

    /// The model's limits (window, reply limit, framing, images) as far as they are known.
    fn resolved_limits(&self) -> ResolvedLimits {
        ResolvedLimits::default()
    }

    /// The resolved settings of each provider this backend calls, in the order it tries them. Empty for a backend whose
    /// settings ish does not have (a host's own model).
    fn settings(&self) -> Vec<settings::ModelSettings> {
        Vec::new()
    }

    /// One call with the per-request values the loop computes, reporting stream events (text and
    /// reasoning chunks, `stream_retry`, warnings) and returning the reply with its finish
    /// reason, reasoning and the usage of every attempt. The default adapts the older methods.
    async fn call(
        &self,
        history: &[ChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        _options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        let mut on_chunk = |text: String| on_event(ModelEvent::Text { attempt: 0, text });
        let response = self
            .generate_stream_with_tools_and_schema_model_error(
                history,
                tools,
                schema,
                &mut on_chunk,
            )
            .await?;
        Ok(ModelReply::from_response(response))
    }

    /// [`ModelBackend::call`] on provider-neutral messages, which can carry reasoning and images.
    /// The default keeps the text.
    async fn call_messages(
        &self,
        messages: &[WireMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        let history = wire::to_chat(messages);
        self.call(&history, tools, schema, options, on_event).await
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

#[cfg(test)]
mod tests;
