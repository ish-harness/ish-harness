//! Anthropic Messages: request body and streamed reply parser.

use crate::call::FinishReason;
use crate::effort::Thinking;
use crate::proto::{
    parse_arguments, BuildInput, Parsed, StreamFailure, StreamOut, StreamParser, Usage,
};
use crate::types::ToolCall;
use crate::wire::{field, ReasoningPart, WireMessage};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

fn image_block(media_type: &str, data: &str) -> Value {
    json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
}

fn push_blocks(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    let same_role = messages
        .last()
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str)
        == Some(role);
    if same_role {
        if let Some(content) = messages
            .last_mut()
            .and_then(|message| message.get_mut("content"))
            .and_then(Value::as_array_mut)
        {
            content.extend(blocks);
            return;
        }
    }
    messages.push(json!({"role": role, "content": blocks}));
}

/// The `messages` array. An empty text block is never produced (Anthropic rejects them): empty
/// text is left out, and a message left with no block is left out.
pub(crate) fn messages_json(messages: &[WireMessage]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in messages.iter().filter(|message| message.role != "system") {
        match message.role.as_str() {
            "tool" => {
                let images: Vec<_> = message.images().collect();
                let content = if images.is_empty() {
                    json!(message.text_content())
                } else {
                    let mut parts: Vec<Value> = message
                        .texts()
                        .map(|text| json!({"type": "text", "text": text}))
                        .collect();
                    for (media_type, data) in images {
                        parts.push(image_block(media_type, data));
                    }
                    Value::Array(parts)
                };
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.as_deref().unwrap_or(""),
                    "content": content,
                });
                push_blocks(&mut out, "user", vec![block]);
            }
            "assistant" => {
                let mut blocks = Vec::new();
                for part in message.reasoning() {
                    if part.field() == Some(field::ANTHROPIC_BLOCK) {
                        if let Some(block) = part.value() {
                            blocks.push(block.clone());
                        }
                    }
                }
                for text in message.texts() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
                for call in &message.tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": call.arguments,
                    }));
                }
                push_blocks(&mut out, "assistant", blocks);
            }
            _ => {
                let mut blocks: Vec<Value> = message
                    .texts()
                    .map(|text| json!({"type": "text", "text": text}))
                    .collect();
                for (media_type, data) in message.images() {
                    blocks.push(image_block(media_type, data));
                }
                push_blocks(&mut out, "user", blocks);
            }
        }
    }
    out
}

fn mark_last_block(messages: &mut [Value]) {
    let Some(blocks) = messages
        .last_mut()
        .and_then(|message| message.get_mut("content"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    if let Some(block) = blocks.iter_mut().rev().find(|block| {
        !matches!(
            block.get("type").and_then(Value::as_str),
            Some("thinking" | "redacted_thinking")
        )
    }) {
        block["cache_control"] = json!({"type": "ephemeral"});
    }
}

pub(crate) fn request_body(input: &BuildInput<'_>) -> Result<Value, String> {
    let system = input
        .messages
        .iter()
        .filter(|message| message.role == "system")
        .map(WireMessage::text_content)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut messages = messages_json(input.messages);
    let mut declarations: Vec<Value> = input
        .tools
        .iter()
        .filter_map(|tool| tool.get("function"))
        .map(|function| {
            json!({
                "name": function.get("name"),
                "description": function.get("description").and_then(Value::as_str).unwrap_or(""),
                "input_schema": function.get("parameters").cloned()
                    .map(crate::schema_annotations::strip_provider_annotations)
                    .unwrap_or(json!({"type": "object", "properties": {}})),
            })
        })
        .collect();
    if input.caching {
        // Anthropic's prefix order is tools -> system -> messages: one fixed breakpoint on the
        // system prompt covers both; with no system prompt it goes on the last tool. One more on
        // the last message of the request, which moves forward each turn.
        if system.is_empty() {
            if let Some(last_tool) = declarations.last_mut() {
                last_tool["cache_control"] = json!({"type": "ephemeral"});
            }
        }
        mark_last_block(&mut messages);
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(input.model));
    body.insert(
        "max_tokens".into(),
        json!(input
            .reply_limit
            .unwrap_or(crate::reply_limit::ANTHROPIC_DEFAULT_REPLY_LIMIT)),
    );
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    if !system.is_empty() {
        body.insert(
            "system".into(),
            if input.caching {
                json!([{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}])
            } else {
                json!(system)
            },
        );
    }
    if !declarations.is_empty() {
        body.insert("tools".into(), Value::Array(declarations));
    }
    if let Thinking::Budget(budget) = input.thinking {
        body.insert(
            "thinking".into(),
            json!({"type": "enabled", "budget_tokens": budget}),
        );
    }
    if let Some(temperature) = input.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    Ok(Value::Object(body))
}

enum Block {
    Text,
    Tool {
        id: String,
        name: String,
        arguments: String,
    },
    Thinking {
        text: String,
        signature: String,
    },
    Redacted(Value),
    Other,
}

#[derive(Default)]
pub(crate) struct AnthropicStream {
    blocks: BTreeMap<u64, Block>,
    text: String,
    reasoning: Vec<ReasoningPart>,
    usage: Usage,
    finish: Option<FinishReason>,
    terminal: bool,
}

impl AnthropicStream {
    fn take_usage(&mut self, usage: &Value) {
        let get = |key: &str| usage.get(key).and_then(Value::as_u64);
        let input = get("input_tokens");
        let read = get("cache_read_input_tokens");
        let write = get("cache_creation_input_tokens");
        if input.is_some() || read.is_some() || write.is_some() {
            if let Some(read) = read {
                self.usage.cached = read;
            }
            if let Some(write) = write {
                self.usage.cache_write = write;
            }
            if let Some(input) = input {
                // The reported prompt count is every input token: uncached + read + written.
                self.usage.prompt = input;
            }
            self.usage.reported = true;
        }
        if let Some(output) = get("output_tokens") {
            self.usage.completion = output;
        }
    }

    fn finish_block(&mut self, index: u64) {
        match self.blocks.remove(&index) {
            Some(Block::Thinking { text, signature }) => {
                let mut block = json!({"type": "thinking", "thinking": text});
                if !signature.is_empty() {
                    block["signature"] = json!(signature);
                }
                let mut part = ReasoningPart::with_field(field::ANTHROPIC_BLOCK, block);
                part.text = Some(text);
                if !signature.is_empty() {
                    part.signature = Some(signature);
                }
                self.reasoning.push(part);
            }
            Some(Block::Redacted(block)) => {
                self.reasoning
                    .push(ReasoningPart::with_field(field::ANTHROPIC_BLOCK, block));
            }
            Some(other) => {
                // keep tool blocks until the reply is finished
                self.blocks.insert(index, other);
            }
            None => {}
        }
    }
}

impl StreamParser for AnthropicStream {
    fn event(
        &mut self,
        name: &str,
        data: &Value,
        out: &mut StreamOut,
    ) -> Result<(), StreamFailure> {
        let kind = data
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .unwrap_or(name);
        let index = data.get("index").and_then(Value::as_u64).unwrap_or(0);
        match kind {
            "message_start" => {
                if let Some(usage) = data.pointer("/message/usage") {
                    self.take_usage(usage);
                }
            }
            "content_block_start" => {
                let block = data.get("content_block").cloned().unwrap_or_default();
                let entry = match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                self.text.push_str(text);
                                out.text.push(text.to_string());
                            }
                        }
                        Block::Text
                    }
                    Some("tool_use") => Block::Tool {
                        id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        arguments: String::new(),
                    },
                    Some("thinking") => Block::Thinking {
                        text: block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        signature: block
                            .get("signature")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    },
                    Some("redacted_thinking") => Block::Redacted(block),
                    _ => Block::Other,
                };
                self.blocks.insert(index, entry);
            }
            "content_block_delta" => {
                let delta = data.get("delta").cloned().unwrap_or_default();
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            self.text.push_str(text);
                            out.text.push(text.to_string());
                        }
                    }
                    Some("input_json_delta") => {
                        if let (Some(partial), Some(Block::Tool { arguments, .. })) = (
                            delta.get("partial_json").and_then(Value::as_str),
                            self.blocks.get_mut(&index),
                        ) {
                            arguments.push_str(partial);
                        }
                    }
                    Some("thinking_delta") => {
                        if let (Some(text), Some(Block::Thinking { text: acc, .. })) = (
                            delta.get("thinking").and_then(Value::as_str),
                            self.blocks.get_mut(&index),
                        ) {
                            acc.push_str(text);
                            out.reasoning.push(text.to_string());
                        }
                    }
                    Some("signature_delta") => {
                        if let (Some(sig), Some(Block::Thinking { signature, .. })) = (
                            delta.get("signature").and_then(Value::as_str),
                            self.blocks.get_mut(&index),
                        ) {
                            signature.push_str(sig);
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => self.finish_block(index),
            "message_delta" => {
                if let Some(reason) = data.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.finish = Some(match reason {
                        "end_turn" | "stop_sequence" => FinishReason::Stop,
                        "max_tokens" => FinishReason::Length,
                        "tool_use" => FinishReason::ToolCalls,
                        "refusal" => FinishReason::Refusal,
                        other => FinishReason::Other(other.to_string()),
                    });
                }
                if let Some(usage) = data.get("usage") {
                    self.take_usage(usage);
                }
            }
            "message_stop" => self.terminal = true,
            "error" => {
                let error_type = data
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let message = data
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("the provider reported an error");
                let text = format!("Provider stream error: {error_type}: {message}");
                return Err(
                    if matches!(
                        error_type,
                        "overloaded_error" | "api_error" | "rate_limit_error"
                    ) {
                        StreamFailure::Retryable(text)
                    } else {
                        StreamFailure::Fatal(text)
                    },
                );
            }
            _ => {}
        }
        Ok(())
    }

    fn terminal(&self) -> bool {
        self.terminal
    }

    fn usage(&self) -> Usage {
        self.finalized_usage()
    }

    fn finish(self: Box<Self>) -> Parsed {
        let usage = self.finalized_usage();
        let mut parsed = Parsed {
            text: self.text,
            reasoning: self.reasoning,
            usage,
            finish: self.finish,
            ..Parsed::default()
        };
        for block in self.blocks.into_values() {
            if let Block::Tool {
                id,
                name,
                arguments,
            } = block
            {
                match parse_arguments(&id, &name, &arguments) {
                    Ok(arguments) => parsed.tool_calls.push(ToolCall {
                        id,
                        name,
                        arguments,
                    }),
                    Err(malformed) => parsed.malformed.push(malformed),
                }
            }
        }
        parsed
    }
}

impl AnthropicStream {
    /// Anthropic reports uncached, cache-read and cache-creation input tokens separately; the
    /// common prompt count is their sum.
    fn finalized_usage(&self) -> Usage {
        let mut usage = self.usage;
        usage.prompt = self
            .usage
            .prompt
            .saturating_add(self.usage.cached)
            .saturating_add(self.usage.cache_write);
        usage
    }
}
