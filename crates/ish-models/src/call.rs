//! The per-call interface the agent loop uses: options in, a reply with its facts out.

use crate::reply_limit::PromptCount;
use crate::types::{ModelResponse, ToolCall};
use crate::wire::ReasoningPart;

/// What a model call is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CallKind {
    /// A turn of the run.
    #[default]
    Turn,
    /// A compaction summary call: its reply limit is S + its thinking budget, exempt from the
    /// limit-minus-1,024 clamp of a turn.
    Summary,
}

/// Values the loop computes per request.
#[derive(Debug, Clone)]
pub struct ModelCallOptions {
    pub kind: CallKind,
    /// S, the summary text's token budget (summary calls only).
    pub summary_text_tokens: u32,
    /// L: the caller's reply limit; the model's configured limit, then the model-limits table,
    /// apply when unset.
    pub reply_limit: Option<u32>,
    /// W: the caller's context window; the model-limits table applies when unset.
    pub context_window: Option<u64>,
    /// C: the prompt count of this request.
    pub prompt: Option<PromptCount>,
    /// The first request of a run (its C has no reported count).
    pub first_request: bool,
    /// T: the compaction trigger, when there is one. Decides whether a context error is handled
    /// as a strict-window server (below T) or returned for compaction (at or above).
    pub compaction_trigger: Option<u64>,
}

impl Default for ModelCallOptions {
    fn default() -> Self {
        Self {
            kind: CallKind::Turn,
            summary_text_tokens: 0,
            reply_limit: None,
            context_window: None,
            prompt: None,
            first_request: true,
            compaction_trigger: None,
        }
    }
}

/// How a reply ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    /// Cut at the reply limit: the reply is continued, and no tool call from it runs.
    Length,
    ToolCalls,
    /// The provider refused (Chat `content_filter` or a refusal, Responses refusal item,
    /// Anthropic `refusal`, Gemini `SAFETY` / `PROHIBITED_CONTENT` / `BLOCKLIST`).
    Refusal,
    Other(String),
}

/// A tool call whose argument JSON did not parse. It is not in the reply's `tool_calls`.
#[derive(Debug, Clone, PartialEq)]
pub struct MalformedToolCall {
    pub id: String,
    pub name: String,
    pub raw_arguments: String,
    pub error: String,
}

/// The usage a failed attempt reported (it is added to the run's totals).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AttemptUsage {
    pub attempt: u32,
    pub prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    /// The attempt's cost, priced like a successful reply (provider-reported price when the
    /// provider gave one, else the configured rates); `None` when neither exists.
    pub estimated_cost_usd: Option<f64>,
    /// Why the attempt failed.
    pub reason: String,
}

/// A warning the provider layer raised (`thinking_skipped`) or `model.decide` returns.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelWarning {
    pub code: String,
    pub message: String,
}

/// What a call reports while it runs.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    /// A chunk of reply text of attempt `attempt` (0 for the first).
    Text {
        attempt: u32,
        text: String,
    },
    /// A chunk of readable reasoning.
    Reasoning {
        attempt: u32,
        text: String,
    },
    /// A new attempt starts (`stream_retry`): `attempt` is the new attempt's number.
    Retry {
        attempt: u32,
        reason: String,
        status: Option<u16>,
        delay_ms: u64,
        /// What the attempt that failed used, where the provider reported it. It is also in the
        /// call's `failed_attempts`, which a caller that drops the call never receives.
        usage: Option<AttemptUsage>,
    },
    Warning(ModelWarning),
}

/// The result of one call.
#[derive(Debug, Clone)]
pub struct ModelReply {
    /// The final attempt's reply: text, tool calls (structured ones, or those parsed from text),
    /// and that attempt's usage — the provider's own prompt count of this request is
    /// `response.prompt_tokens`.
    pub response: ModelResponse,
    /// The reasoning in the order it came, to be stored in the assistant message.
    pub reasoning: Vec<ReasoningPart>,
    pub finish: FinishReason,
    pub malformed_tool_calls: Vec<MalformedToolCall>,
    /// Set when the reply wrote tool calls as text with an opening marker and no end marker or a
    /// payload that does not parse, and no valid call: the nudge to send the model.
    pub text_call_error: Option<String>,
    /// Usage of attempts that failed before this one (retries, broken streams).
    pub failed_attempts: Vec<AttemptUsage>,
    pub warnings: Vec<ModelWarning>,
    /// The attempt that produced this reply (0 when none was retried).
    pub attempt: u32,
    /// The request's reply limit as sent (`None` when no field was sent).
    pub reply_limit_sent: Option<u32>,
}

/// Token totals over every attempt of a call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TotalUsage {
    pub prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
}

impl ModelReply {
    pub fn from_response(response: ModelResponse) -> Self {
        let finish = if response.tool_calls.is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        };
        Self {
            response,
            reasoning: Vec::new(),
            finish,
            malformed_tool_calls: Vec::new(),
            text_call_error: None,
            failed_attempts: Vec::new(),
            warnings: Vec::new(),
            attempt: 0,
            reply_limit_sent: None,
        }
    }

    /// The parts of the assistant message this reply becomes: the reasoning in the order it came,
    /// then the text when there is any. Empty text adds no part (Anthropic rejects empty text
    /// blocks); the loop records the fixed text `(empty reply)` for a fully empty reply.
    pub fn assistant_parts(&self) -> Vec<crate::types::MessagePart> {
        let mut parts: Vec<crate::types::MessagePart> = self
            .reasoning
            .iter()
            .map(crate::types::MessagePart::from)
            .collect();
        if let Some(text) = self
            .response
            .content
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            parts.push(crate::types::MessagePart::text(text));
        }
        parts
    }

    /// Whether the reply carries reasoning (a reasoning-only reply has no text and no calls).
    pub fn has_reasoning(&self) -> bool {
        !self.reasoning.is_empty()
    }

    /// The usage of every attempt added together.
    pub fn total_usage(&self) -> TotalUsage {
        let mut total = TotalUsage {
            prompt_tokens: self.response.prompt_tokens,
            cached_prompt_tokens: self.response.cached_prompt_tokens,
            cache_write_tokens: self.response.cache_write_tokens,
            completion_tokens: self.response.completion_tokens,
            reasoning_tokens: self.response.reasoning_tokens,
        };
        for failed in &self.failed_attempts {
            total.prompt_tokens += failed.prompt_tokens;
            total.cached_prompt_tokens += failed.cached_prompt_tokens;
            total.cache_write_tokens += failed.cache_write_tokens;
            total.completion_tokens += failed.completion_tokens;
            total.reasoning_tokens += failed.reasoning_tokens;
        }
        total
    }

    pub fn tool_calls(&self) -> &[ToolCall] {
        &self.response.tool_calls
    }

    /// The reply as the one response a plain `generate*` call returns: the final attempt's
    /// content, with the token counts and cost of every attempt of the call. That result has no
    /// other place for what the failed attempts were billed.
    pub fn into_billed_response(self) -> ModelResponse {
        let mut response = self.response;
        add_billed_attempts(&mut response, &self.failed_attempts);
        response
    }
}

/// Add what `attempts` were billed to a response's token counts and cost.
pub(crate) fn add_billed_attempts(response: &mut ModelResponse, attempts: &[AttemptUsage]) {
    for failed in attempts {
        response.prompt_tokens += failed.prompt_tokens;
        response.cached_prompt_tokens += failed.cached_prompt_tokens;
        response.cache_write_tokens += failed.cache_write_tokens;
        response.completion_tokens += failed.completion_tokens;
        response.reasoning_tokens += failed.reasoning_tokens;
        response.total_tokens += failed.prompt_tokens + failed.completion_tokens;
        if let Some(cost) = failed.estimated_cost_usd {
            response.estimated_cost_usd = Some(response.estimated_cost_usd.unwrap_or(0.0) + cost);
        }
    }
}

/// What the loop reads about a model before it computes a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedLimits {
    /// W: the context window, from the caller's configuration, else the model-limits table.
    pub context_window: Option<u64>,
    /// L: the reply limit, from the caller's configuration, else the table.
    pub reply_limit: Option<u32>,
    /// The provider requires a reply limit on every request (Anthropic: 8,192 when unknown).
    pub requires_reply_limit: bool,
    /// The table's verified per-message framing tokens, an upper bound (`None`: not verified).
    pub framing_tokens_per_message: Option<u32>,
    /// The table's verified maximum tokens of one image (`None`: not verified).
    pub max_tokens_per_image: Option<u32>,
    /// The table's image limits (`None`: 2,048 px and 5 MB are assumed).
    pub image_limits: Option<crate::limits::ImageLimits>,
    /// Image input is on (the `images` option, else the table; off when unknown).
    pub images: bool,
    /// The effort string reaches the provider on every call, summary calls included.
    pub reasoning_effort: Option<String>,
    /// b: the most thinking tokens a summary call adds to its text budget, at most 4,096. The loop plans with
    /// it and the request is sent with it.
    pub summary_thinking_budget: u32,
}
