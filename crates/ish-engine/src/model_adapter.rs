//! The one place the loop reads facts about a model call from ish-models.
//!
//! Everything the loop decides from a reply (why it ended, whether it holds
//! reasoning, whether the window overflowed) is read here, so a change in the
//! model layer's request/response types touches this file only.

use crate::compaction::{Summarizer, SummaryCall, SummaryFailure, SummaryReply};
use crate::models::{
    CallKind, FinishReason, MalformedToolCall, ModelBackend, ModelCallOptions, ModelError,
    ModelReply, PromptCount, ResolvedLimits,
};
use crate::replies::Finish;
use crate::types::{MessagePart, ModelResponse, ToolCall};
use async_trait::async_trait;
use std::sync::Arc;

/// Facts about one reply beyond the plain response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyMeta {
    pub finish: Finish,
    pub has_reasoning: bool,
}

/// Read a reply's facts.
pub fn reply_meta(reply: &ModelReply) -> ReplyMeta {
    ReplyMeta {
        finish: match reply.finish {
            FinishReason::Length => Finish::Length,
            FinishReason::Refusal => Finish::Refusal,
            FinishReason::Stop | FinishReason::ToolCalls | FinishReason::Other(_) => Finish::Stop,
        },
        has_reasoning: !reply.reasoning.is_empty(),
    }
}

/// The reasoning of a reply as message parts, in the order it came.
pub fn reasoning_parts(reply: &ModelReply) -> Vec<MessagePart> {
    reply.reasoning.iter().map(MessagePart::from).collect()
}

/// A tool call whose arguments did not parse, as a call with a non-object
/// (string) `arguments`: the loop answers it with a resend message.
pub fn malformed_as_call(call: &MalformedToolCall) -> ToolCall {
    ToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: serde_json::Value::String(call.raw_arguments.clone()),
    }
}

/// What a failed model call means for the loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureKind {
    /// The request does not fit the window: compact and retry (A.8).
    ContextOverflow,
    /// The room for a reply is below the minimum: the request was not sent;
    /// compact first (A.4).
    RoomTooSmall,
    /// The reply limit was rejected twice: the run ends with `length_error`.
    LengthError,
    /// Anything else: surfaced to the caller as is.
    Other,
}

/// Classify a model error. The model layer decides what a provider's 400
/// means; the loop only reads its verdict.
pub fn classify_failure(error: &ModelError) -> FailureKind {
    // A failure after billed attempts is classified by the failure itself.
    match error.cause() {
        ModelError::ContextOverflow(_) => FailureKind::ContextOverflow,
        ModelError::RoomTooSmall { .. } => FailureKind::RoomTooSmall,
        ModelError::LengthError(_) => FailureKind::LengthError,
        _ => FailureKind::Other,
    }
}

/// Everything per-request the model layer needs from the window state.
#[derive(Debug, Clone)]
pub struct RequestValues {
    /// L as the caller set it (`None`: the model's own limit applies).
    pub reply_limit: Option<u32>,
    /// W as the caller set it.
    pub window: Option<u64>,
    /// C of this request.
    pub prompt_tokens: u64,
    /// Whether C rests on the provider's own count.
    pub reported: bool,
    pub first_request: bool,
    /// T, when there is a trigger.
    pub trigger: Option<u64>,
}

pub fn turn_options(values: &RequestValues) -> ModelCallOptions {
    ModelCallOptions {
        kind: CallKind::Turn,
        summary_text_tokens: 0,
        reply_limit: values.reply_limit,
        context_window: values.window,
        prompt: Some(PromptCount {
            tokens: values.prompt_tokens,
            reported: values.reported,
        }),
        first_request: values.first_request,
        compaction_trigger: values.trigger,
    }
}

/// W, L and the counting facts for a run: the caller's settings first, then
/// what the model layer resolved from its limits table.
pub fn resolve_limits(
    config: &crate::config::RunnerConfig,
    resolved: &ResolvedLimits,
) -> (Option<u64>, Option<u32>, crate::config::ModelLimits) {
    let window = config
        .context_window_tokens
        .map(|v| v as u64)
        .or(resolved.context_window);
    let reply_limit = config
        .context_max_output_tokens
        .map(|v| v as u32)
        .or(resolved.reply_limit);
    let mut limits = config.model_limits;
    if let Some(per_message) = resolved.framing_tokens_per_message {
        let per_image = resolved
            .max_tokens_per_image
            .map(i64::from)
            .unwrap_or(limits.framing.per_image);
        limits.framing = crate::counting::Framing {
            per_message: i64::from(per_message),
            per_image,
            message_verified: true,
            image_verified: resolved.max_tokens_per_image.is_some(),
        };
    }
    limits.requires_reply_limit |= resolved.requires_reply_limit;
    (window, reply_limit, limits)
}

/// Usage of one reply as the run records it.
pub fn usage_of(response: &ModelResponse) -> crate::types::ModelUsage {
    crate::types::ModelUsage {
        prompt_tokens: response.prompt_tokens,
        cached_prompt_tokens: response.cached_prompt_tokens,
        cache_write_tokens: response.cache_write_tokens,
        completion_tokens: response.completion_tokens,
        reasoning_tokens: response.reasoning_tokens,
        total_tokens: response
            .prompt_tokens
            .saturating_add(response.completion_tokens),
        latency_ms: response.latency_ms,
        provider: response.provider.clone(),
        model: response.model.clone(),
        estimated_cost_usd: response.estimated_cost_usd,
        cost_rate_provenance: response.cost_rate_provenance.clone(),
    }
}

/// Summary calls through the run's own model.
pub struct ModelSummarizer {
    pub model: Arc<dyn ModelBackend>,
}

#[async_trait]
impl Summarizer for ModelSummarizer {
    async fn summarize(&self, call: SummaryCall) -> SummaryReply {
        let options = ModelCallOptions {
            kind: CallKind::Summary,
            summary_text_tokens: call.text_budget.max(0) as u32,
            ..ModelCallOptions::default()
        };
        match self
            .model
            .call(&call.messages, &[], None, &options, &mut |_| {})
            .await
        {
            Ok(reply) => {
                let meta = reply_meta(&reply);
                let usage = Some(usage_of(&reply.response));
                let text = reply.response.content.clone().unwrap_or_default();
                let result = if meta.finish == Finish::Length {
                    Err(SummaryFailure::CutOff)
                } else if text.trim().is_empty() {
                    Err(SummaryFailure::Empty)
                } else {
                    Ok(text)
                };
                SummaryReply {
                    text: result,
                    usage,
                    failed_attempts: reply.failed_attempts.clone(),
                }
            }
            Err(error) => SummaryReply {
                text: Err(match classify_failure(&error) {
                    FailureKind::ContextOverflow | FailureKind::RoomTooSmall => {
                        SummaryFailure::Overflow
                    }
                    _ => SummaryFailure::Error(error.to_string()),
                }),
                usage: None,
                failed_attempts: error.failed_attempts().to_vec(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_layers_verdict_is_what_the_loop_reads() {
        assert_eq!(
            classify_failure(&ModelError::ContextOverflow("x".into())),
            FailureKind::ContextOverflow
        );
        assert_eq!(
            classify_failure(&ModelError::LengthError("x".into())),
            FailureKind::LengthError
        );
        assert_eq!(
            classify_failure(&ModelError::RoomTooSmall {
                room: 10,
                needed: 1024
            }),
            FailureKind::RoomTooSmall
        );
        assert_eq!(
            classify_failure(&ModelError::ProviderResponse {
                status: Some(400),
                message: "context length".into()
            }),
            FailureKind::Other
        );
    }

    #[test]
    fn a_malformed_call_becomes_a_string_argument_call() {
        let call = malformed_as_call(&MalformedToolCall {
            id: "i".into(),
            name: "read".into(),
            raw_arguments: "{oops".into(),
            error: "e".into(),
        });
        assert_eq!(call.arguments, serde_json::json!("{oops"));
    }
}
