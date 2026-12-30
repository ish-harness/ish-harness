use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// One typed part of a message or of a tool result: text, an image, or the model's reasoning.
/// Serialized with a `type` tag; the schema name is `ContentPart`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum MessagePart {
    Text {
        text: String,
    },
    Image {
        /// The image's media type, for example `image/png`.
        media_type: String,
        /// The image bytes, base64.
        data: String,
    },
    Reasoning {
        /// Readable reasoning, when the provider gives it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// An Anthropic or Gemini signature.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// A Responses encrypted reasoning payload.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted: Option<String>,
        /// The provider's original item exactly, with the field it came from, so it is sent back
        /// in that field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<serde_json::Value>,
    },
}

impl MessagePart {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn image(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self::Image {
            media_type: media_type.into(),
            data: data.into(),
        }
    }
}

/// The text parts of `parts` joined with no separator.
pub fn parts_text(parts: &[MessagePart]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "ReceivedMessage")]
pub struct ChatMessage {
    pub role: String,
    /// The message's typed parts (a plain string is not accepted). Empty for an assistant message
    /// that only carries tool calls, which may also be given as null.
    pub content: Vec<MessagePart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// A message as a caller or a store gives it. `content` may be null only for an assistant message with tool calls; one left
/// out is null (a host's encoding may drop a null member).
#[derive(Deserialize)]
struct ReceivedMessage {
    role: String,
    content: Option<Vec<MessagePart>>,
    name: Option<String>,
    tool_calls: Option<Vec<ToolCall>>,
    tool_call_id: Option<String>,
}

impl TryFrom<ReceivedMessage> for ChatMessage {
    type Error = String;

    fn try_from(message: ReceivedMessage) -> Result<Self, String> {
        let calls_tools = message.tool_calls.as_ref().is_some_and(|c| !c.is_empty());
        let content = match message.content {
            Some(content) => content,
            None if message.role == "assistant" && calls_tools => Vec::new(),
            None => {
                return Err(format!(
                    "invalid value: null content in a message of role '{}', expected a list of \
                     parts (null is only for an assistant message with tool calls)",
                    message.role
                ))
            }
        };
        Ok(Self {
            role: message.role,
            content,
            name: message.name,
            tool_calls: message.tool_calls,
            tool_call_id: message.tool_call_id,
        })
    }
}

impl ChatMessage {
    fn with_text(role: &str, content: String) -> Self {
        Self {
            role: role.to_string(),
            content: vec![MessagePart::Text { text: content }],
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::with_text("system", content.into())
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::with_text("user", content.into())
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::with_text("assistant", content.into())
    }

    pub fn tool(
        content: impl Into<String>,
        tool_call_id: impl Into<String>,
        name: Option<String>,
    ) -> Self {
        Self::tool_parts(vec![MessagePart::text(content)], tool_call_id, name)
    }

    /// A tool result made of parts (text and images).
    pub fn tool_parts(
        content: Vec<MessagePart>,
        tool_call_id: impl Into<String>,
        name: Option<String>,
    ) -> Self {
        Self {
            role: "tool".to_string(),
            content,
            name,
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
        }
    }

    /// A message with the given role and parts.
    pub fn with_parts(role: impl Into<String>, content: Vec<MessagePart>) -> Self {
        Self {
            role: role.into(),
            content,
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    /// The text parts joined (empty when the message has none).
    pub fn text(&self) -> String {
        parts_text(&self.content)
    }

    /// Whether the message holds any part with visible content (text that is not empty, or an image).
    pub fn has_text_or_image(&self) -> bool {
        self.content.iter().any(|part| match part {
            MessagePart::Text { text } => !text.is_empty(),
            MessagePart::Image { .. } => true,
            MessagePart::Reasoning { .. } => false,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub prompt_tokens: u64,
    /// Prompt tokens served from a cache. Included in `prompt_tokens`.
    #[serde(default)]
    pub cached_prompt_tokens: u64,
    /// Prompt tokens written into a cache. Included in `prompt_tokens`.
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub latency_ms: f64,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_rate_provenance: Option<CostRateProvenance>,
}

/// Caller-supplied metadata describing the rate card used for an estimate.
/// This does not represent provider-billed cost; it makes the estimate's
/// source, revision, and freshness visible and enforceable for cost budgets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CostRateProvenance {
    pub source: String,
    pub revision: String,
    pub expires_at_unix: f64,
}

impl CostRateProvenance {
    pub fn validate(&self, now_unix: f64) -> Result<(), String> {
        if self.source.trim().is_empty() {
            return Err("cost_rate_provenance.source must be non-empty".into());
        }
        if self.revision.trim().is_empty() {
            return Err("cost_rate_provenance.revision must be non-empty".into());
        }
        if !self.expires_at_unix.is_finite() || self.expires_at_unix <= now_unix {
            return Err("cost_rate_provenance is expired or has invalid expiry".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelUsage {
    pub prompt_tokens: u64,
    #[serde(default)]
    pub cached_prompt_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    #[serde(default)]
    pub latency_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_rate_provenance: Option<CostRateProvenance>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentResult {
    pub trace_id: String,
    pub content: String,
    pub history: Vec<ChatMessage>,
    pub tool_calls_count: usize,
    pub duration_ms: f64,
    pub total_tokens: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    pub total_cost_usd: f64,
    /// Cost is currently computed from configured token rates; providers do not
    /// report billed currency amounts through the shared model interface yet.
    pub cost_is_estimate: bool,
    /// False when at least one turn reported usage that could not be priced.
    #[serde(default = "default_true")]
    pub cost_estimate_complete: bool,
    pub data: Option<serde_json::Value>,
    /// Per-turn estimates and their rate-card provenance.
    #[serde(default)]
    pub model_usages: Vec<ModelUsage>,
    /// Observable evidence for configured output and artifact checks.
    #[serde(default)]
    pub verification: VerificationReport,
    /// How the run ended: by the model's choice, a limit or the
    /// caller's cancel.
    #[serde(default)]
    pub stop_reason: StopReason,
    /// The run's `warning` events and each host warning (code `host`).
    #[serde(default)]
    pub warnings: Vec<Warning>,
}

/// A non-fatal condition of a run (`small_window`, `usage_missing`,
/// `ceiling_unattainable`, `thinking_skipped`, `thinking_dropped`, `temperature_dropped`,
/// `host`, ...).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Warning {
    pub code: String,
    pub message: String,
}

impl Warning {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Why a run returned a result. `context_overflow`, `interrupted` and
/// provider failures are errors, not stop reasons.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    #[default]
    EndTurn,
    EmptyFinal,
    MaxTurns,
    LengthError,
    Refusal,
    Cancelled,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::EmptyFinal => "empty_final",
            Self::MaxTurns => "max_turns",
            Self::LengthError => "length_error",
            Self::Refusal => "refusal",
            Self::Cancelled => "cancelled",
        }
    }
}

/// A history from a caller, a store or a hook may hold tool call arguments that are no object. Text that holds an
/// object is that object (read once); everything else becomes `{}`, as a run's own unreadable calls do. It is done
/// where the history enters the run, so results, events, snapshots and the model's requests hold each call as a tool
/// call is declared. No call of such a history is executed: each has its result, or is given one.
pub fn object_arguments(history: &mut [ChatMessage]) {
    let calls = history
        .iter_mut()
        .flat_map(|message| &mut message.tool_calls);
    for call in calls.flatten() {
        if !call.arguments.is_object() {
            let held = call.arguments.as_str();
            call.arguments = held
                .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                .filter(serde_json::Value::is_object)
                .unwrap_or_else(|| serde_json::json!({}));
        }
    }
}

pub fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationReport {
    /// `passed`, `incomplete`, or `not_configured`.
    pub status: String,
    #[serde(default)]
    pub structured_output_configured: bool,
    #[serde(default)]
    pub structured_output_validated: bool,
    #[serde(default)]
    pub expected_artifacts: Vec<String>,
    #[serde(default)]
    pub missing_artifacts: Vec<String>,
}

/// The report of a run that asked for no verification.
impl Default for VerificationReport {
    fn default() -> Self {
        Self {
            status: "not_configured".into(),
            structured_output_configured: false,
            structured_output_validated: false,
            expected_artifacts: Vec::new(),
            missing_artifacts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StreamEvent {
    pub event_type: String, // "token", "tool_call", "observation", "done"
    pub data: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// For `token` and `reasoning` events: the attempt of the model call the chunk belongs to,
    /// from 1. A `stream_retry` event with `data.attempt = n` comes before the first chunk of
    /// attempt `n`. Absent for other events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
}
