//! What the four provider protocols share: the request inputs, the stream parser contract and the
//! parsed reply.

use crate::call::{FinishReason, MalformedToolCall};
use crate::effort::Thinking;
use crate::types::ToolCall;
use crate::wire::{ReasoningPart, WireMessage};
use serde_json::Value;

/// Everything a request body is built from.
pub(crate) struct BuildInput<'a> {
    pub model: &'a str,
    pub messages: &'a [WireMessage],
    pub tools: &'a [Value],
    pub schema: Option<&'a Value>,
    /// Sent only when the caller set it.
    pub temperature: Option<f64>,
    /// The reply limit in the provider's field (`None`: no field).
    pub reply_limit: Option<u32>,
    /// The effort string for Chat Completions and Responses (`None` for `default` or unset).
    pub effort: Option<&'a str>,
    /// The resolved thinking for Anthropic and Gemini.
    pub thinking: &'a Thinking,
    pub preserve_thinking: bool,
    /// Ask for the reasoning as readable summaries (`reasoning_display`).
    pub show_reasoning: bool,
    /// False once a server refused `thinking.display`.
    pub send_display: bool,
    /// Responses `store`.
    pub store: bool,
    pub caching: bool,
    /// Chat: `max_tokens` instead of `max_completion_tokens` (an endpoint's choice, kept).
    pub use_max_tokens_field: bool,
    /// Chat: `stream_options.include_usage`.
    pub include_usage: bool,
    /// Responses: `include: ["reasoning.encrypted_content"]` (off once an endpoint refused it).
    pub include_encrypted_reasoning: bool,
    /// Chat and Responses: `parallel_tool_calls: true` with tools (off once an endpoint refused it).
    pub parallel_tool_calls: bool,
    pub extra_body: Option<&'a Value>,
}

/// The usage a reply reported.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Usage {
    pub prompt: u64,
    pub cached: u64,
    pub cache_write: u64,
    pub completion: u64,
    pub reasoning: u64,
    /// The provider reported a prompt count.
    pub reported: bool,
    /// A price the provider reported for this attempt (set by the client, not the parsers).
    pub cost: Option<f64>,
}

/// What a parser hands back to the client while it reads.
#[derive(Debug, Default)]
pub(crate) struct StreamOut {
    pub text: Vec<String>,
    pub reasoning: Vec<String>,
}

/// A stream parser failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamFailure {
    /// The provider sent an error event that a retry can fix (overloaded, rate limited).
    Retryable(String),
    /// The provider sent an error event.
    Fatal(String),
}

/// The reply a stream parser assembled.
#[derive(Debug, Default)]
pub(crate) struct Parsed {
    pub text: String,
    pub reasoning: Vec<ReasoningPart>,
    pub tool_calls: Vec<ToolCall>,
    pub malformed: Vec<MalformedToolCall>,
    pub usage: Usage,
    pub finish: Option<FinishReason>,
}

pub(crate) trait StreamParser: Send {
    /// Handle one event: the SSE `event:` name and its JSON data (`[DONE]` is passed as a string).
    fn event(&mut self, name: &str, data: &Value, out: &mut StreamOut)
        -> Result<(), StreamFailure>;
    /// The stream's own terminal event was seen (Chat `[DONE]` or a `finish_reason`, Anthropic
    /// `message_stop`, Responses `response.completed` / `response.incomplete`, Gemini
    /// `finishReason`). A stream that ends without it is broken.
    fn terminal(&self) -> bool;
    /// Nothing more can follow: the stream's last event (Chat `[DONE]`, Anthropic `message_stop`,
    /// Responses `response.completed` / `response.incomplete`, Gemini's finish with its usage).
    /// Reading stops here even if the server keeps the connection open.
    fn ended(&self) -> bool {
        self.terminal()
    }
    /// The usage reported so far (read when an attempt fails).
    fn usage(&self) -> Usage;
    fn finish(self: Box<Self>) -> Parsed;
}

/// Parse a tool call's argument text: empty is `{}`; invalid JSON, or JSON that is not an object,
/// is malformed.
pub(crate) fn parse_arguments(id: &str, name: &str, raw: &str) -> Result<Value, MalformedToolCall> {
    if raw.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value) if value.is_object() => Ok(value),
        Ok(_) => Err(MalformedToolCall {
            id: id.to_string(),
            name: name.to_string(),
            raw_arguments: raw.to_string(),
            error: "the arguments are not a JSON object".to_string(),
        }),
        Err(error) => Err(MalformedToolCall {
            id: id.to_string(),
            name: name.to_string(),
            raw_arguments: raw.to_string(),
            error: format!("the arguments are not valid JSON: {error}"),
        }),
    }
}

/// Error kinds, in any provider's spelling, that a new request can fix: overload, rate limits
/// and server-side failures.
const RETRYABLE_ERROR_KINDS: [&str; 14] = [
    "overloaded",
    "overloaded_error",
    "rate_limit_error",
    "rate_limit_exceeded",
    "rate_limited",
    "too_many_requests",
    "server_error",
    "internal_error",
    "internal_server_error",
    "api_error",
    "service_unavailable",
    "unavailable",
    "resource_exhausted",
    "internal",
];

/// One rule for an error event that arrives inside a stream, the same for every protocol: it is
/// retryable when any of its `type` / `code` / `status` values names overload, a rate limit or a
/// server failure, or is an HTTP status that is retried before a stream starts (429, 5xx).
pub(crate) fn stream_error(text: String, signals: &[Option<&Value>]) -> StreamFailure {
    let retryable = signals.iter().flatten().any(|value| match value {
        Value::String(kind) => {
            let kind = kind.to_ascii_lowercase();
            RETRYABLE_ERROR_KINDS.contains(&kind.as_str())
                || kind
                    .parse::<u16>()
                    .is_ok_and(crate::transport::is_retryable_status)
        }
        Value::Number(number) => number
            .as_u64()
            .and_then(|code| u16::try_from(code).ok())
            .is_some_and(crate::transport::is_retryable_status),
        _ => false,
    });
    if retryable {
        StreamFailure::Retryable(text)
    } else {
        StreamFailure::Fatal(text)
    }
}

/// Give every tool call of a reply an id that is unique within the run: a call the provider sent
/// without an id, or with an id an earlier call of the same reply already has, gets a generated
/// one. Ids are matched by the loop, approvals and the session log, so a repeat would join two
/// calls.
pub(crate) fn assign_call_ids(parsed: &mut Parsed) {
    let mut seen = std::collections::HashSet::new();
    let ids = parsed
        .tool_calls
        .iter_mut()
        .map(|call| &mut call.id)
        .chain(parsed.malformed.iter_mut().map(|call| &mut call.id));
    for id in ids {
        if id.is_empty() || !seen.insert(id.clone()) {
            *id = generated_call_id();
            seen.insert(id.clone());
        }
    }
}

/// `call_` and 24 random hex digits: accepted back by every provider (letters, digits, `_`; well
/// under the 40-character limit some endpoints set).
pub(crate) fn generated_call_id() -> String {
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("call_{}", &random[..24])
}

pub(crate) fn usage_u64(value: &Value, pointer: &str) -> Option<u64> {
    value.pointer(pointer).and_then(Value::as_u64)
}

/// Image data URL for providers that take one.
pub(crate) fn data_url(media_type: &str, data: &str) -> String {
    format!("data:{media_type};base64,{data}")
}

/// The plain text of a tool result message with a note for each image it carried, for providers
/// whose tool results are text only.
pub(crate) fn tool_text_with_image_note(message: &WireMessage) -> String {
    let mut text = message.text_content();
    let images = message.images().count();
    if images > 0 {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!(
            "[{images} image{} attached in the next message]",
            if images == 1 { "" } else { "s" }
        ));
    }
    text
}
