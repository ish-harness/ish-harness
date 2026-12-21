//! OpenAI Responses: request body and streamed reply parser.

use crate::call::FinishReason;
use crate::proto::{
    data_url, parse_arguments, usage_u64, BuildInput, Parsed, StreamFailure, StreamOut,
    StreamParser, Usage,
};
use crate::types::ToolCall;
use crate::wire::{field, ReasoningPart, WireMessage};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn user_content(message: &WireMessage) -> Value {
    let images: Vec<_> = message.images().collect();
    if images.is_empty() {
        return json!(message.text_content());
    }
    let mut parts: Vec<Value> = message
        .texts()
        .map(|text| json!({"type": "input_text", "text": text}))
        .collect();
    for (media_type, data) in images {
        parts.push(json!({"type": "input_image", "image_url": data_url(media_type, data)}));
    }
    Value::Array(parts)
}

/// The `input` items: reasoning items first (verbatim, in order), then the message text, then the
/// function calls; tool results carry their images inside the output.
pub(crate) fn input_items(messages: &[WireMessage]) -> Vec<Value> {
    let mut input = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "tool" => {
                let images: Vec<_> = message.images().collect();
                let output = if images.is_empty() {
                    json!(message.text_content())
                } else {
                    let mut parts: Vec<Value> = message
                        .texts()
                        .map(|text| json!({"type": "input_text", "text": text}))
                        .collect();
                    for (media_type, data) in images {
                        parts.push(
                            json!({"type": "input_image", "image_url": data_url(media_type, data)}),
                        );
                    }
                    Value::Array(parts)
                };
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": message.tool_call_id.as_deref().unwrap_or(""),
                    "output": output,
                }));
            }
            "assistant" => {
                for part in message.reasoning() {
                    if part.field() == Some(field::RESPONSES_ITEM) {
                        if let Some(item) = part.value() {
                            input.push(item.clone());
                        }
                    }
                }
                let text = message.text_content();
                if !text.is_empty() {
                    input.push(json!({"role": "assistant", "content": text}));
                }
                for call in &message.tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments.to_string(),
                    }));
                }
            }
            role => {
                let content = user_content(message);
                let empty = content.as_str().is_some_and(str::is_empty);
                if !empty {
                    input.push(json!({"role": role, "content": content}));
                }
            }
        }
    }
    input
}

pub(crate) fn request_body(input: &BuildInput<'_>) -> Result<Value, String> {
    let mut body = json!({
        "model": input.model,
        "input": input_items(input.messages),
        "stream": true,
        "store": input.store,
        "include": ["reasoning.encrypted_content"],
    });
    if let Some(temperature) = input.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(effort) = input.effort {
        body["reasoning"] = json!({"effort": effort});
    }
    if let Some(limit) = input.reply_limit {
        body["max_output_tokens"] = json!(limit);
    }
    if let Some(format) = input
        .schema
        .and_then(crate::schema_formats::openai_json_schema_format)
    {
        body["text"] = json!({"format": {
            "type": "json_schema",
            "name": format["json_schema"]["name"],
            "strict": true,
            "schema": format["json_schema"]["schema"],
        }});
    }
    let declarations: Vec<Value> = input
        .tools
        .iter()
        .filter_map(|tool| tool.get("function"))
        .map(|function| {
            json!({
                "type": "function",
                "name": function.get("name"),
                "description": function.get("description").and_then(Value::as_str).unwrap_or(""),
                "parameters": function.get("parameters").cloned()
                    .map(crate::schema_annotations::strip_provider_annotations)
                    .unwrap_or(json!({"type": "object", "properties": {}})),
                "strict": false,
            })
        })
        .collect();
    if !declarations.is_empty() {
        body["tools"] = json!(declarations);
        body["parallel_tool_calls"] = json!(true);
    }
    crate::merge_extra_body(&mut body, input.extra_body)?;
    Ok(body)
}

#[derive(Default)]
struct PartialCall {
    call_id: String,
    name: String,
    arguments: String,
    order: usize,
    complete: bool,
}

#[derive(Default)]
pub(crate) struct ResponsesStream {
    text: String,
    reasoning: Vec<ReasoningPart>,
    calls: BTreeMap<String, PartialCall>,
    usage: Usage,
    finish: Option<FinishReason>,
    refusal: bool,
    terminal: bool,
    next_order: usize,
}

impl ResponsesStream {
    fn call_entry(&mut self, item_id: &str) -> &mut PartialCall {
        let order = self.next_order;
        if !self.calls.contains_key(item_id) {
            self.next_order += 1;
        }
        self.calls
            .entry(item_id.to_string())
            .or_insert_with(|| PartialCall {
                order,
                ..PartialCall::default()
            })
    }

    fn take_usage(&mut self, usage: &Value) {
        if let Some(input) = usage_u64(usage, "/input_tokens") {
            self.usage.prompt = input;
            self.usage.reported = true;
        }
        if let Some(output) = usage_u64(usage, "/output_tokens") {
            self.usage.completion = output;
        }
        self.usage.cached =
            usage_u64(usage, "/input_tokens_details/cached_tokens").unwrap_or(self.usage.cached);
        self.usage.reasoning = usage_u64(usage, "/output_tokens_details/reasoning_tokens")
            .unwrap_or(self.usage.reasoning);
    }

    fn take_item(&mut self, item: &Value) {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                let summary: String = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                let mut part = ReasoningPart::with_field(field::RESPONSES_ITEM, item.clone());
                if !summary.is_empty() {
                    part.text = Some(summary);
                }
                part.encrypted = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                // The same item can arrive through both `output_item.done` and the final response.
                let id = item.get("id").and_then(Value::as_str);
                let known = id.is_some()
                    && self.reasoning.iter().any(|existing| {
                        existing
                            .value()
                            .and_then(|value| value.get("id"))
                            .and_then(Value::as_str)
                            == id
                    });
                if !known {
                    self.reasoning.push(part);
                }
            }
            Some("function_call") => {
                let key = item
                    .get("id")
                    .or_else(|| item.get("call_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let entry = self.call_entry(&key);
                if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                    entry.call_id = call_id.to_string();
                }
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    entry.name = name.to_string();
                }
                if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
                    entry.arguments = arguments.to_string();
                }
                entry.complete = true;
            }
            Some("message") => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    if parts
                        .iter()
                        .any(|part| part.get("type").and_then(Value::as_str) == Some("refusal"))
                    {
                        self.refusal = true;
                    }
                }
            }
            _ => {}
        }
    }
}

impl StreamParser for ResponsesStream {
    fn event(
        &mut self,
        name: &str,
        data: &Value,
        out: &mut StreamOut,
    ) -> Result<(), StreamFailure> {
        if data.as_str() == Some("[DONE]") {
            return Ok(());
        }
        let kind = data
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .unwrap_or(name);
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = data.get("delta").and_then(Value::as_str) {
                    self.text.push_str(delta);
                    out.text.push(delta.to_string());
                }
            }
            "response.refusal.delta" | "response.refusal.done" => self.refusal = true,
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = data.get("delta").and_then(Value::as_str) {
                    out.reasoning.push(delta.to_string());
                }
            }
            "response.output_item.added" => {
                if let Some(item) = data.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let key = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let entry = self.call_entry(&key);
                        if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                            entry.call_id = call_id.to_string();
                        }
                        if let Some(name) = item.get("name").and_then(Value::as_str) {
                            entry.name = name.to_string();
                        }
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let key = data
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let delta = data.get("delta").and_then(Value::as_str).unwrap_or("");
                self.call_entry(&key).arguments.push_str(delta);
            }
            "response.function_call_arguments.done" => {
                let key = data
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(arguments) = data.get("arguments").and_then(Value::as_str) {
                    self.call_entry(&key).arguments = arguments.to_string();
                }
            }
            "response.output_item.done" => {
                if let Some(item) = data.get("item") {
                    self.take_item(item);
                }
            }
            "response.completed" | "response.incomplete" => {
                self.terminal = true;
                let response = data.get("response").unwrap_or(data);
                if let Some(usage) = response.get("usage").filter(|usage| usage.is_object()) {
                    self.take_usage(usage);
                }
                if let Some(output) = response.get("output").and_then(Value::as_array) {
                    for item in output {
                        let is_call =
                            item.get("type").and_then(Value::as_str) == Some("function_call");
                        let known = is_call && {
                            let key = item
                                .get("id")
                                .or_else(|| item.get("call_id"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            self.calls.get(key).is_some_and(|call| call.complete)
                        };
                        if !known {
                            self.take_item(item);
                        }
                    }
                }
                let incomplete = response
                    .pointer("/incomplete_details/reason")
                    .and_then(Value::as_str);
                self.finish = Some(match incomplete {
                    Some("max_output_tokens") => FinishReason::Length,
                    Some("content_filter") => FinishReason::Refusal,
                    Some(other) => FinishReason::Other(other.to_string()),
                    None => FinishReason::Stop,
                });
            }
            "response.failed" | "error" => {
                let message = data
                    .pointer("/response/error/message")
                    .or_else(|| data.pointer("/error/message"))
                    .or_else(|| data.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("the provider reported a failed response");
                let code = data
                    .pointer("/response/error/code")
                    .or_else(|| data.pointer("/error/code"))
                    .or_else(|| data.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let text = format!("Provider stream error: {code} {message}");
                return Err(if matches!(code, "server_error" | "rate_limit_exceeded") {
                    StreamFailure::Retryable(text)
                } else {
                    StreamFailure::Fatal(text)
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn terminal(&self) -> bool {
        self.terminal
    }

    fn usage(&self) -> Usage {
        self.usage
    }

    fn finish(self: Box<Self>) -> Parsed {
        let mut parsed = Parsed {
            text: self.text,
            reasoning: self.reasoning,
            usage: self.usage,
            finish: self.finish,
            ..Parsed::default()
        };
        let mut calls: Vec<_> = self.calls.into_iter().collect();
        calls.sort_by_key(|(_, call)| call.order);
        for (key, call) in calls {
            let id = if call.call_id.is_empty() {
                key
            } else {
                call.call_id
            };
            match parse_arguments(&id, &call.name, &call.arguments) {
                Ok(arguments) => parsed.tool_calls.push(ToolCall {
                    id,
                    name: call.name,
                    arguments,
                }),
                Err(malformed) => parsed.malformed.push(malformed),
            }
        }
        if self.refusal {
            parsed.finish = Some(FinishReason::Refusal);
        } else if parsed.finish == Some(FinishReason::Stop)
            && (!parsed.tool_calls.is_empty() || !parsed.malformed.is_empty())
        {
            parsed.finish = Some(FinishReason::ToolCalls);
        }
        parsed
    }
}
