//! OpenAI Chat Completions: request body and streamed reply parser.

use crate::call::FinishReason;
use crate::proto::{
    data_url, parse_arguments, tool_text_with_image_note, usage_u64, BuildInput, Parsed,
    StreamFailure, StreamOut, StreamParser, Usage,
};
use crate::types::ToolCall;
use crate::wire::{field, ReasoningPart, WireMessage};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

fn tool_calls_json(message: &WireMessage) -> Vec<Value> {
    message
        .tool_calls
        .iter()
        .map(|call| {
            json!({
                "id": call.id,
                "type": "function",
                "function": {
                    "name": call.name,
                    "arguments": serde_json::to_string(&call.arguments)
                        .unwrap_or_else(|_| "{}".to_string()),
                }
            })
        })
        .collect()
}

fn image_parts(message: &WireMessage) -> Vec<Value> {
    message
        .images()
        .map(|(media_type, data)| {
            json!({"type": "image_url", "image_url": {"url": data_url(media_type, data)}})
        })
        .collect()
}

/// The `messages` array. Reasoning goes back on assistant messages in the field it came in; a
/// tool result's images follow the turn's tool messages in one user message.
pub(crate) fn messages_json(messages: &[WireMessage]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut pending_images: Vec<(String, Vec<Value>)> = Vec::new();
    let flush = |out: &mut Vec<Value>, pending: &mut Vec<(String, Vec<Value>)>| {
        if pending.is_empty() {
            return;
        }
        let mut content = Vec::new();
        for (call_id, images) in pending.drain(..) {
            content.push(
                json!({"type": "text", "text": format!("Images returned by tool call {call_id}:")}),
            );
            content.extend(images);
        }
        out.push(json!({"role": "user", "content": content}));
    };
    for message in messages {
        if message.role != "tool" {
            flush(&mut out, &mut pending_images);
        }
        let mut map = Map::new();
        map.insert("role".into(), json!(message.role));
        match message.role.as_str() {
            "tool" => {
                map.insert("content".into(), json!(tool_text_with_image_note(message)));
                if let Some(id) = &message.tool_call_id {
                    map.insert("tool_call_id".into(), json!(id));
                }
                if let Some(name) = &message.name {
                    map.insert("name".into(), json!(name));
                }
                let images = image_parts(message);
                if !images.is_empty() {
                    pending_images.push((message.tool_call_id.clone().unwrap_or_default(), images));
                }
            }
            "user" => {
                let images = image_parts(message);
                if images.is_empty() {
                    map.insert("content".into(), json!(message.text_content()));
                } else {
                    let mut parts: Vec<Value> = message
                        .texts()
                        .map(|text| json!({"type": "text", "text": text}))
                        .collect();
                    parts.extend(images);
                    map.insert("content".into(), Value::Array(parts));
                }
            }
            _ => {
                let text = message.text_content();
                if !text.is_empty() || message.tool_calls.is_empty() {
                    map.insert("content".into(), json!(text));
                }
                if !message.tool_calls.is_empty() {
                    map.insert("tool_calls".into(), json!(tool_calls_json(message)));
                }
                if message.role == "assistant" {
                    for part in message.reasoning() {
                        if let (
                            Some(
                                name @ (field::CHAT_REASONING
                                | field::CHAT_REASONING_CONTENT
                                | field::CHAT_REASONING_DETAILS),
                            ),
                            Some(value),
                        ) = (part.field(), part.value())
                        {
                            map.insert(name.to_string(), value.clone());
                        }
                    }
                }
            }
        }
        out.push(Value::Object(map));
    }
    flush(&mut out, &mut pending_images);
    out
}

pub(crate) fn request_body(input: &BuildInput<'_>) -> Result<Value, String> {
    let mut body = json!({
        "model": input.model,
        "messages": null,
        "stream": true,
    });
    // Assigned, here and below, so the built trees are moved and not copied by `json!`.
    body["messages"] = Value::from(messages_json(input.messages));
    if let Some(temperature) = input.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(limit) = input.reply_limit {
        let name = if input.use_max_tokens_field {
            "max_tokens"
        } else {
            "max_completion_tokens"
        };
        body[name] = json!(limit);
    }
    if let Some(effort) = input.effort {
        body["reasoning_effort"] = json!(effort);
    }
    if input.include_usage {
        body["stream_options"] = json!({"include_usage": true});
    }
    if input.preserve_thinking {
        body["chat_template_kwargs"] = json!({"preserve_thinking": true});
    }
    if !input.tools.is_empty() {
        body["tools"] = Value::Array(crate::schema_annotations::strip_tool_annotations(
            input.tools,
        ));
        if input.parallel_tool_calls {
            body["parallel_tool_calls"] = json!(true);
        }
    }
    if let Some(format) = input
        .schema
        .and_then(crate::schema_formats::openai_json_schema_format)
    {
        body["response_format"] = format;
    }
    crate::merge_extra_body(&mut body, input.extra_body)?;
    Ok(body)
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl PartialCall {
    /// The call has its name and a complete JSON object as arguments, so nothing of it is missing.
    fn is_whole(&self) -> bool {
        !self.name.is_empty()
            && serde_json::from_str::<serde_json::Map<String, Value>>(&self.arguments).is_ok()
    }
}

#[derive(Default)]
pub(crate) struct ChatStream {
    text: String,
    reasoning: BTreeMap<&'static str, String>,
    details: Vec<Value>,
    details_by_index: BTreeMap<u64, usize>,
    /// Tool calls in the order they started.
    calls: Vec<PartialCall>,
    /// The call each `index` currently names.
    call_by_index: BTreeMap<u64, usize>,
    /// The call the last fragment went to (a fragment without `index` or `id` continues it).
    last_call: Option<usize>,
    usage: Usage,
    /// The reported `total_tokens`.
    total: Option<u64>,
    finish: Option<FinishReason>,
    refusal: bool,
    /// A finish reason was seen: the reply is complete.
    done: bool,
    /// `[DONE]` was seen: nothing follows.
    ended: bool,
}

const REASONING_FIELDS: [(&str, &str); 2] = [
    ("reasoning", field::CHAT_REASONING),
    ("reasoning_content", field::CHAT_REASONING_CONTENT),
];

impl ChatStream {
    /// The call a tool-call fragment belongs to. `index` names a call unless it arrives with an
    /// id other than that call's (a server that reuses one index for parallel calls). Without
    /// `index`, the id names the call; a fragment with neither continues the previous call,
    /// unless it is not the first in its chunk or carries a name while the previous call already
    /// has one, which starts a new call.
    fn call_slot(&mut self, call: &Value, position: usize) -> usize {
        let id = call
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let named = call
            .pointer("/function/name")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.is_empty());
        let found = match call.get("index").and_then(Value::as_u64) {
            Some(index) => self.call_by_index.get(&index).copied().filter(|&slot| {
                let existing = &self.calls[slot].id;
                id.is_none_or(|id| existing.is_empty() || existing == id)
            }),
            None => match id {
                Some(id) => self.calls.iter().position(|existing| existing.id == id),
                None => self
                    .last_call
                    .filter(|&slot| position == 0 && !(named && !self.calls[slot].name.is_empty())),
            },
        };
        let slot = found.unwrap_or_else(|| {
            self.calls.push(PartialCall::default());
            self.calls.len() - 1
        });
        if let Some(index) = call.get("index").and_then(Value::as_u64) {
            self.call_by_index.insert(index, slot);
        }
        self.last_call = Some(slot);
        slot
    }

    fn merge_detail(&mut self, fragment: &Value) {
        let index = fragment.get("index").and_then(Value::as_u64);
        let slot = index.and_then(|index| self.details_by_index.get(&index).copied());
        let Some(slot) = slot else {
            self.details.push(fragment.clone());
            if let Some(index) = index {
                self.details_by_index.insert(index, self.details.len() - 1);
            }
            return;
        };
        let (Some(target), Some(source)) =
            (self.details[slot].as_object_mut(), fragment.as_object())
        else {
            return;
        };
        for (key, value) in source {
            match (target.get_mut(key), value) {
                (Some(Value::String(existing)), Value::String(more))
                    if matches!(key.as_str(), "text" | "summary" | "data") =>
                {
                    existing.push_str(more);
                }
                _ => {
                    target.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

impl StreamParser for ChatStream {
    fn event(
        &mut self,
        _name: &str,
        data: &Value,
        out: &mut StreamOut,
    ) -> Result<(), StreamFailure> {
        if data.as_str() == Some("[DONE]") {
            // Servers that never send a finish reason exist: `[DONE]` ends their reply when every
            // tool call in it is whole. A gateway that closes an upstream failure with `[DONE]`
            // must not turn a cut-off call into one that runs: with one, the stream is broken and
            // retried like one that closed early.
            self.done = self.done || self.calls.iter().all(PartialCall::is_whole);
            self.ended = true;
            return Ok(());
        }
        let error = data.get("error").filter(|error| !error.is_null());
        if error.is_some() || data.get("type").and_then(Value::as_str) == Some("error") {
            let detail = error.unwrap_or(data);
            return Err(crate::proto::stream_error(
                format!("Provider stream error: {detail}"),
                &[
                    detail.get("type"),
                    detail.get("code"),
                    detail.get("status"),
                    data.get("code"),
                    data.get("status"),
                ],
            ));
        }
        if let Some(usage) = data.get("usage").filter(|usage| usage.is_object()) {
            if let Some(prompt) = usage_u64(usage, "/prompt_tokens") {
                self.usage.prompt = prompt;
                self.usage.reported = true;
            }
            if let Some(completion) = usage_u64(usage, "/completion_tokens") {
                self.usage.completion = completion;
            }
            self.usage.cached = usage_u64(usage, "/prompt_tokens_details/cached_tokens")
                .or_else(|| usage_u64(usage, "/prompt_cache_hit_tokens"))
                .unwrap_or(self.usage.cached);
            self.usage.reasoning = usage_u64(usage, "/completion_tokens_details/reasoning_tokens")
                .unwrap_or(self.usage.reasoning);
            self.total = usage_u64(usage, "/total_tokens").or(self.total);
        }
        let Some(choice) = data.pointer("/choices/0") else {
            return Ok(());
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() {
                    self.text.push_str(text);
                    out.text.push(text.to_string());
                }
            }
            // A server may carry the same reasoning in several fields of one delta (OpenRouter
            // sends `reasoning` and `reasoning_details`): each field is kept to be sent back in
            // its own place, but the text is streamed once, from `reasoning_details` when it has
            // text, else from the first field that has some.
            let mut streamed: Vec<String> = Vec::new();
            if let Some(fragments) = delta.get("reasoning_details").and_then(Value::as_array) {
                for fragment in fragments {
                    if let Some(text) = fragment.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            streamed.push(text.to_string());
                        }
                    }
                    self.merge_detail(fragment);
                }
            }
            for (key, name) in REASONING_FIELDS {
                if let Some(text) = delta.get(key).and_then(Value::as_str) {
                    if !text.is_empty() {
                        self.reasoning.entry(name).or_default().push_str(text);
                        if streamed.is_empty() {
                            streamed.push(text.to_string());
                        }
                    }
                }
            }
            out.reasoning.extend(streamed);
            if delta
                .get("refusal")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
            {
                self.refusal = true;
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for (position, call) in calls.iter().enumerate() {
                    let slot = self.call_slot(call, position);
                    let entry = &mut self.calls[slot];
                    if let Some(id) = call.get("id").and_then(Value::as_str) {
                        if !id.is_empty() {
                            entry.id = id.to_string();
                        }
                    }
                    if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                        if !name.is_empty() {
                            entry.name = name.to_string();
                        }
                    }
                    if let Some(arguments) =
                        call.pointer("/function/arguments").and_then(Value::as_str)
                    {
                        entry.arguments.push_str(arguments);
                    }
                }
            }
        }
        if let Some(message) = choice.get("message") {
            // A server that ignored `stream: true` for one chunk.
            if let Some(text) = message.get("content").and_then(Value::as_str) {
                self.text.push_str(text);
                out.text.push(text.to_string());
            }
        }
        if let Some(reason) = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
        {
            self.done = true;
            // A repeated finish reason is tolerated: the first one wins unless it was `stop`.
            let mapped = match reason {
                "stop" => FinishReason::Stop,
                "length" => FinishReason::Length,
                "tool_calls" | "function_call" => FinishReason::ToolCalls,
                "content_filter" => FinishReason::Refusal,
                other => FinishReason::Other(other.to_string()),
            };
            if self.finish.is_none() || self.finish == Some(FinishReason::Stop) {
                self.finish = Some(mapped);
            }
        }
        Ok(())
    }

    fn terminal(&self) -> bool {
        self.done
    }

    fn ended(&self) -> bool {
        self.ended
    }

    fn usage(&self) -> Usage {
        self.finalized_usage()
    }

    fn finish(self: Box<Self>) -> Parsed {
        let usage = self.finalized_usage();
        let mut parsed = Parsed {
            text: self.text,
            usage,
            finish: self.finish,
            ..Parsed::default()
        };
        // The readable reasoning text is held by one part only, as it was streamed: the
        // `reasoning_details` part when its fragments have text, else the first field's part.
        // Every part keeps its own value to be sent back.
        let details_text: String = self
            .details
            .iter()
            .filter_map(|detail| detail.get("text").and_then(Value::as_str))
            .collect();
        let mut text_given = !details_text.is_empty();
        for (field_name, text) in self.reasoning {
            let mut part = ReasoningPart::with_field(field_name, Value::String(text.clone()));
            if !text_given {
                part.text = Some(text);
                text_given = true;
            }
            parsed.reasoning.push(part);
        }
        if !self.details.is_empty() {
            let mut part = ReasoningPart::with_field(
                field::CHAT_REASONING_DETAILS,
                Value::Array(self.details),
            );
            if !details_text.is_empty() {
                part.text = Some(details_text);
            }
            parsed.reasoning.push(part);
        }
        // A call without an id gets one when the reply is complete (`assign_call_ids`).
        for call in self.calls {
            match parse_arguments(&call.id, &call.name, &call.arguments) {
                Ok(arguments) => parsed.tool_calls.push(ToolCall {
                    id: call.id,
                    name: call.name,
                    arguments,
                }),
                Err(malformed) => parsed.malformed.push(malformed),
            }
        }
        if self.refusal {
            parsed.finish = Some(FinishReason::Refusal);
        }
        parsed
    }
}

/// Count reasoning tokens reported outside the completion into it: see
/// [`ChatStream::finalized_usage`].
pub(crate) fn count_reasoning(usage: &mut Usage, total: Option<u64>) {
    let reasoning = usage.reasoning;
    let outside = reasoning > 0
        && (reasoning > usage.completion
            || total == Some(usage.prompt + usage.completion + reasoning));
    if outside {
        usage.completion += reasoning;
    }
}

impl ChatStream {
    /// The usage with reasoning counted in the completion. OpenAI counts reasoning tokens inside
    /// `completion_tokens`; some servers (xAI) report them outside it. They are added when the
    /// report itself shows they are outside: more reasoning than completion tokens, or a
    /// `total_tokens` of prompt + completion + reasoning. A report where they are inside never
    /// matches either.
    fn finalized_usage(&self) -> Usage {
        let mut usage = self.usage;
        count_reasoning(&mut usage, self.total);
        usage
    }
}
