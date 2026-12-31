//! The settings one provider's requests use, every default resolved: what the caller set, else the built-in table's
//! figure for the model, else the default of the transport or the protocol.

use crate::call::ResolvedLimits;
use crate::images::ImagePolicy;
use crate::transport::{TransportOptions, RETRY_JITTER_FRACTION};
use serde::Serialize;

/// Settings of one provider model. The names are those of the model configuration's members.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelSettings {
    pub provider: String,
    pub name: String,
    /// Without user information, query or fragment.
    pub base_url: String,
    /// `None`: no temperature is sent.
    pub temperature: Option<f64>,
    /// `None`: no effort is sent.
    pub reasoning_effort: Option<String>,
    /// `summarized` or `omitted`.
    pub reasoning_display: &'static str,
    pub preserve_thinking: bool,
    /// The model may ask for several tools in one reply.
    pub parallel_tool_calls: bool,
    pub store: bool,
    pub anthropic_prompt_caching: bool,
    /// `None`: not known.
    pub context_window_tokens: Option<u64>,
    /// `None`: not known, and none is sent.
    pub max_output_tokens: Option<u32>,
    pub image_limits: ImageSettings,
    pub retries: AttemptSettings,
    pub timeouts: TimeoutSettings,
    pub sse_max_line_bytes: usize,
}

/// Image input: whether it is on, and what an image is scaled and converted to fit.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ImageSettings {
    pub enabled: bool,
    pub max_edge_px: u32,
    pub max_bytes: u64,
    /// `None`: the provider documents no limit.
    pub max_images_per_request: Option<u32>,
    pub accepted_formats: Vec<String>,
}

/// Retries of a failed model call.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AttemptSettings {
    /// Retries after the first attempt.
    pub attempts: u32,
    /// The first delay in seconds, doubled for each attempt.
    pub backoff_base: f64,
    /// The longest delay in seconds.
    pub backoff_max: f64,
    /// Each delay gets up to this fraction added.
    pub jitter_fraction: f64,
}

/// The waits of a model call, in seconds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TimeoutSettings {
    pub connect: f64,
    /// For the response's headers.
    pub headers: f64,
    /// Between two chunks of a streamed reply.
    pub idle: f64,
    /// For the whole call with its retries. `None`: no limit.
    pub total: Option<f64>,
}

impl ImageSettings {
    pub(crate) fn of(limits: &ResolvedLimits) -> Self {
        let policy = ImagePolicy::new(limits.images, limits.image_limits);
        Self {
            enabled: policy.enabled,
            max_edge_px: policy.max_edge_px,
            max_bytes: policy.max_bytes,
            max_images_per_request: limits
                .image_limits
                .and_then(|limits| limits.max_images_per_request),
            accepted_formats: policy
                .accepted_formats
                .iter()
                .map(|format| format.to_string())
                .collect(),
        }
    }
}

impl AttemptSettings {
    pub(crate) fn of(attempts: u32, transport: &TransportOptions) -> Self {
        Self {
            attempts,
            backoff_base: transport.backoff_base(),
            backoff_max: transport.backoff_max(),
            jitter_fraction: RETRY_JITTER_FRACTION,
        }
    }
}

impl TimeoutSettings {
    pub(crate) fn of(transport: &TransportOptions, total: Option<f64>) -> Self {
        Self {
            connect: transport.connect_timeout(),
            headers: transport.headers_timeout().as_secs_f64(),
            idle: transport.idle_timeout().as_secs_f64(),
            total,
        }
    }
}
