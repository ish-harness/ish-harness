//! The one place the loop reads facts about a model call from ish-models.
//!
//! Everything the loop decides from a reply (why it ended, whether it holds
//! reasoning, whether the window overflowed) is read here, so a change in the
//! model layer's request/response types touches this file only.

use crate::compaction::{Summarizer, SummaryCall, SummaryFailure, SummaryReply};
use crate::models::{
    AttemptUsage, CallKind, FinishReason, MalformedToolCall, ModelBackend, ModelCallOptions,
    ModelError, ModelEvent, ModelReply, PromptCount, ResolvedLimits,
};
use crate::replies::Finish;
use crate::types::{MessagePart, ModelResponse, ToolCall};
use async_trait::async_trait;
use parking_lot::Mutex;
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
    /// The request does not fit the window: compact and retry.
    ContextOverflow,
    /// The room for a reply is below the minimum: the request was not sent;
    /// compact first.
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
    } else if let Some(per_image) = resolved.max_tokens_per_image {
        // A documented image cost above the estimate holds without a framing figure.
        limits.framing.per_image = limits.framing.per_image.max(i64::from(per_image));
    }
    limits.requires_reply_limit |= resolved.requires_reply_limit;
    limits.summary_thinking_budget = resolved.summary_thinking_budget as usize;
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

/// What the attempts of a model call that has not ended were billed for: all the caller has to go
/// by when it drops the call.
#[derive(Debug, Default)]
pub(crate) struct OpenCall {
    /// The failed attempts whose usage the provider reported.
    pub failed_attempts: Vec<AttemptUsage>,
    /// Until then the call waits to try again.
    waits_until: Option<std::time::Instant>,
}

impl OpenCall {
    pub fn note(&mut self, event: &ModelEvent) {
        if let ModelEvent::Retry {
            delay_ms, usage, ..
        } = event
        {
            self.failed_attempts.extend(usage.clone());
            self.waits_until =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(*delay_ms));
        }
    }

    /// Whether an attempt may be under way: the provider bills it for an amount nobody knows. None
    /// is while the call waits before its next attempt.
    pub fn attempt_under_way(&self) -> bool {
        self.waits_until
            .is_none_or(|until| std::time::Instant::now() >= until)
    }
}

/// Summary calls through the run's own model.
pub struct ModelSummarizer {
    pub model: Arc<dyn ModelBackend>,
    /// The tools of the run's requests: every summary call sends them too, because they and the
    /// system prompt are the start of the prefix the provider has cached, and because the call
    /// that reuses the conversation holds tool calls (some providers refuse those without tool
    /// definitions).
    pub tools: Vec<serde_json::Value>,
    /// The calls that have not ended, by number.
    open: Mutex<OpenCalls>,
}

#[derive(Default)]
struct OpenCalls {
    next: u64,
    calls: std::collections::BTreeMap<u64, OpenCall>,
}

impl ModelSummarizer {
    pub(crate) fn new(model: Arc<dyn ModelBackend>) -> Self {
        Self {
            model,
            tools: Vec::new(),
            open: Mutex::default(),
        }
    }

    /// The calls dropped before they ended (a cancelled compaction).
    pub(crate) fn take_dropped_calls(&self) -> Vec<OpenCall> {
        std::mem::take(&mut self.open.lock().calls)
            .into_values()
            .collect()
    }
}

#[async_trait]
impl Summarizer for ModelSummarizer {
    async fn summarize(&self, call: SummaryCall) -> SummaryReply {
        // The model layer bounds the reply by `W - C` of this request, as the engine sized it.
        let options = ModelCallOptions {
            kind: CallKind::Summary,
            summary_text_tokens: call.text_budget.max(0) as u32,
            context_window: call.window.and_then(|window| u64::try_from(window).ok()),
            prompt: Some(PromptCount {
                tokens: call.prompt_tokens.max(0) as u64,
                reported: false,
            }),
            ..ModelCallOptions::default()
        };
        debug_assert_eq!(
            crate::history_shape::check_tool_pairing(&call.messages),
            Ok(()),
            "a summary request must never carry a history a provider refuses"
        );
        let number = {
            let mut open = self.open.lock();
            open.next += 1;
            let number = open.next;
            open.calls.insert(number, OpenCall::default());
            number
        };
        let mut note = |event: ModelEvent| {
            if let Some(call) = self.open.lock().calls.get_mut(&number) {
                call.note(&event);
            }
        };
        let result = self
            .model
            .call(&call.messages, &self.tools, None, &options, &mut note)
            .await;
        self.open.lock().calls.remove(&number);
        match result {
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
                    _ => SummaryFailure::Error(error.clone()),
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
    use crate::compaction::SummaryRole;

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
                message: "context length".into(),
                retry_after_seconds: None,
            }),
            FailureKind::Other
        );
    }

    /// Answers one request with status 400 and returns its JSON body.
    async fn one_request(listener: tokio::net::TcpListener) -> serde_json::Value {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut buffer = [0u8; 4096];
            let read = socket.read(&mut buffer).await.unwrap();
            assert!(read > 0, "the request ended early");
            bytes.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            if let Ok(body) = serde_json::from_str(body) {
                assert!(head.starts_with("POST"));
                socket
                    .write_all(
                        b"HTTP/1.1 400 Bad Request\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                    )
                    .await
                    .unwrap();
                return body;
            }
        }
    }

    #[tokio::test]
    async fn a_summary_call_is_limited_to_the_room_its_prompt_leaves() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut model = crate::models::ProviderModel::new(
            "anthropic".into(),
            "claude-x".into(),
            format!("http://{}/v1", listener.local_addr().unwrap()),
            "test-key".into(),
            None,
        );
        model.reasoning_effort = Some("high".into());
        let summarizer = ModelSummarizer::new(Arc::new(model));
        let call = |prompt_tokens| SummaryCall {
            role: SummaryRole::Single,
            messages: vec![crate::types::ChatMessage::user("summarise")],
            text_budget: 512,
            thinking_budget: 4_096,
            limit: 4_608,
            window: Some(32_768),
            prompt_tokens,
        };
        let bounded = std::time::Duration::from_secs(30);
        // 268 tokens are left, less than the summary's text: nothing is sent.
        let full = tokio::time::timeout(bounded, async {
            tokio::select! {
                reply = summarizer.summarize(call(32_500)) => reply,
                _ = listener.accept() => panic!("a request without room was sent"),
            }
        })
        .await
        .unwrap();
        assert_eq!(full.text, Err(SummaryFailure::Overflow));
        // 2,768 tokens are left of the 4,608 it would ask for.
        let (_, body) = tokio::time::timeout(bounded, async {
            tokio::join!(summarizer.summarize(call(30_000)), one_request(listener))
        })
        .await
        .unwrap();
        assert_eq!(body["max_tokens"], 2_768);
    }

    #[tokio::test]
    async fn every_summary_call_sends_the_system_prompt_and_tools_of_the_run() {
        for role in [
            SummaryRole::Single,
            SummaryRole::Chunk { n: 1, of: 2 },
            SummaryRole::Join,
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let model = crate::models::ProviderModel::new(
                "anthropic".into(),
                "claude-x".into(),
                format!("http://{}/v1", listener.local_addr().unwrap()),
                "test-key".into(),
                None,
            );
            let mut summarizer = ModelSummarizer::new(Arc::new(model));
            summarizer.tools = vec![serde_json::json!({"type": "function", "function": {
                "name": "read", "description": "d", "parameters": {"type": "object", "properties": {}}
            }})];
            let call = SummaryCall {
                role,
                messages: vec![
                    crate::types::ChatMessage::system("the system prompt"),
                    crate::types::ChatMessage::user("summarise"),
                ],
                text_budget: 512,
                thinking_budget: 0,
                limit: 512,
                window: Some(32_768),
                prompt_tokens: 100,
            };
            let (_, body) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                tokio::join!(summarizer.summarize(call), one_request(listener))
            })
            .await
            .unwrap();
            let body = body.to_string();
            assert!(body.contains("the system prompt"), "{role:?}: {body}");
            assert!(body.contains("\"name\":\"read\""), "{role:?}: {body}");
        }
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
