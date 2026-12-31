//! The provider-neutral message form the request builders read, and the reasoning carried through
//! a conversation.
//!
//! A reply's reasoning is kept exactly as the provider sent it (`provider_data`) together with the
//! field it came from, so the request builders send it back in that same field and shape.
//! [`from_chat`] is the single place where a `ChatMessage` is turned into a [`WireMessage`].

use crate::types::{ChatMessage, MessagePart, ToolCall};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The provider fields a reasoning part can have come from (`provider_data.field`).
pub mod field {
    /// Chat Completions `reasoning` (a string).
    pub const CHAT_REASONING: &str = "reasoning";
    /// Chat Completions `reasoning_content` (a string).
    pub const CHAT_REASONING_CONTENT: &str = "reasoning_content";
    /// Chat Completions `reasoning_details` (an array of fragments assembled by index).
    pub const CHAT_REASONING_DETAILS: &str = "reasoning_details";
    /// A Responses `reasoning` output item, verbatim.
    pub const RESPONSES_ITEM: &str = "responses_reasoning_item";
    /// An Anthropic `thinking` or `redacted_thinking` content block, verbatim.
    pub const ANTHROPIC_BLOCK: &str = "anthropic_thinking_block";
    /// A Gemini part with `thought: true`, verbatim.
    pub const GEMINI_THOUGHT_PART: &str = "gemini_thought_part";
    /// A Gemini `thoughtSignature` that sat on a non-thought part (`anchor`: `text` or
    /// `functionCall:<index of the call in the reply>`).
    pub const GEMINI_SIGNATURE: &str = "gemini_thought_signature";
}

/// The member of a reasoning part's `provider_data` that says it holds a secret (`true`): it goes
/// back to the provider it came from and nowhere else.
pub const HOLDS_SECRET: &str = "holds_secret";

/// One piece of a reply's reasoning.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReasoningPart {
    /// Readable reasoning text when the provider gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// An Anthropic or Gemini signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Responses encrypted reasoning content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<String>,
    /// The provider's original item and the field it came from:
    /// `{"field": <one of [`field`]>, "value": <the item or fragment array>, ...}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_data: Option<Value>,
}

impl ReasoningPart {
    pub fn field(&self) -> Option<&str> {
        self.provider_data
            .as_ref()
            .and_then(|data| data.get("field"))
            .and_then(Value::as_str)
    }

    pub fn value(&self) -> Option<&Value> {
        self.provider_data
            .as_ref()
            .and_then(|data| data.get("value"))
    }

    pub fn anchor(&self) -> Option<&str> {
        self.provider_data
            .as_ref()
            .and_then(|data| data.get("anchor"))
            .and_then(Value::as_str)
    }

    pub(crate) fn with_field(field: &str, value: Value) -> Self {
        Self {
            provider_data: Some(serde_json::json!({"field": field, "value": value})),
            ..Self::default()
        }
    }
}

/// A typed part of a message.
#[derive(Debug, Clone, PartialEq)]
pub enum WirePart {
    Text(String),
    /// A validated image: media type and base64 data.
    Image {
        media_type: String,
        data: String,
    },
    Reasoning(ReasoningPart),
}

/// One conversation message in the form the request builders read.
#[derive(Debug, Clone, PartialEq)]
pub struct WireMessage {
    pub role: String,
    pub parts: Vec<WirePart>,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
    pub name: Option<String>,
}

impl WireMessage {
    pub fn new(role: &str) -> Self {
        Self {
            role: role.to_string(),
            parts: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }
    }

    pub fn text(role: &str, text: impl Into<String>) -> Self {
        let mut message = Self::new(role);
        message.parts.push(WirePart::Text(text.into()));
        message
    }

    pub fn with_part(mut self, part: WirePart) -> Self {
        self.parts.push(part);
        self
    }

    pub fn with_tool_calls(mut self, calls: Vec<ToolCall>) -> Self {
        self.tool_calls = calls;
        self
    }

    pub fn tool_result(call_id: &str, name: Option<&str>, text: impl Into<String>) -> Self {
        let mut message = Self::text("tool", text);
        message.tool_call_id = Some(call_id.to_string());
        message.name = name.map(str::to_string);
        message
    }

    /// The text parts joined (no separator), empty when there is none.
    pub fn text_content(&self) -> String {
        self.parts
            .iter()
            .filter_map(|part| match part {
                WirePart::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    pub fn reasoning(&self) -> impl Iterator<Item = &ReasoningPart> {
        self.parts.iter().filter_map(|part| match part {
            WirePart::Reasoning(reasoning) => Some(reasoning),
            _ => None,
        })
    }

    pub fn images(&self) -> impl Iterator<Item = (&str, &str)> {
        self.parts.iter().filter_map(|part| match part {
            WirePart::Image { media_type, data } => Some((media_type.as_str(), data.as_str())),
            _ => None,
        })
    }

    /// Non-empty text parts, in order.
    pub(crate) fn texts(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().filter_map(|part| match part {
            WirePart::Text(text) if !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
    }
}

impl From<&MessagePart> for WirePart {
    fn from(part: &MessagePart) -> Self {
        match part {
            MessagePart::Text { text } => WirePart::Text(text.clone()),
            MessagePart::Image { media_type, data } => WirePart::Image {
                media_type: media_type.clone(),
                data: data.clone(),
            },
            MessagePart::Reasoning {
                text,
                signature,
                encrypted,
                provider_data,
            } => WirePart::Reasoning(ReasoningPart {
                text: text.clone(),
                signature: signature.clone(),
                encrypted: encrypted.clone(),
                provider_data: provider_data.clone(),
            }),
        }
    }
}

impl From<&WirePart> for MessagePart {
    fn from(part: &WirePart) -> Self {
        match part {
            WirePart::Text(text) => MessagePart::Text { text: text.clone() },
            WirePart::Image { media_type, data } => MessagePart::Image {
                media_type: media_type.clone(),
                data: data.clone(),
            },
            WirePart::Reasoning(reasoning) => MessagePart::Reasoning {
                text: reasoning.text.clone(),
                signature: reasoning.signature.clone(),
                encrypted: reasoning.encrypted.clone(),
                provider_data: reasoning.provider_data.clone(),
            },
        }
    }
}

impl From<&ReasoningPart> for MessagePart {
    fn from(reasoning: &ReasoningPart) -> Self {
        (&WirePart::Reasoning(reasoning.clone())).into()
    }
}

/// Convert the conversation's messages to the provider-neutral form. The one place that reads
/// `ChatMessage`'s content shape.
pub fn from_chat(history: &[ChatMessage]) -> Vec<WireMessage> {
    history
        .iter()
        .map(|message| {
            let mut wire = WireMessage::new(&message.role);
            wire.parts = message.content.iter().map(WirePart::from).collect();
            wire.tool_calls = message.tool_calls.clone().unwrap_or_default();
            wire.tool_call_id = message.tool_call_id.clone();
            wire.name = message.name.clone();
            wire
        })
        .collect()
}

/// The chat form of wire messages (parts kept).
pub fn to_chat(messages: &[WireMessage]) -> Vec<ChatMessage> {
    messages
        .iter()
        .map(|message| ChatMessage {
            role: message.role.clone(),
            content: message.parts.iter().map(MessagePart::from).collect(),
            name: message.name.clone(),
            tool_calls: (!message.tool_calls.is_empty()).then(|| message.tool_calls.clone()),
            tool_call_id: message.tool_call_id.clone(),
        })
        .collect()
}
