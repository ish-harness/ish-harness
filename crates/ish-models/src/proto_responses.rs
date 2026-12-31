//! OpenAI Responses: request body and streamed reply parser.

use crate::call::FinishReason;
use crate::proto::{
    data_url, parse_arguments, usage_u64, BuildInput, Parsed, StreamFailure, StreamOut,
    StreamParser, Usage,
};
use crate::types::ToolCall;
use crate::wire::{field, ReasoningPart, WireMessage};
use serde_json::{json, Value};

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
                        "arguments": crate::json_text(&call.arguments),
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
        "input": null,
        "stream": true,
        "store": input.store,
    });
    // Assigned, here and below, so the built trees are moved and not copied by `json!`.
    body["input"] = Value::Array(input_items(input.messages));
    if input.include_encrypted_reasoning {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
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
            let mut declaration = json!({
                "type": "function",
                "name": function.get("name"),
                "description": function.get("description").and_then(Value::as_str).unwrap_or(""),
                "parameters": null,
                "strict": false,
            });
            declaration["parameters"] = crate::schema_annotations::parameters_of(function);
            declaration
        })
        .collect();
    if !declarations.is_empty() {
        body["tools"] = Value::Array(declarations);
        if input.parallel_tool_calls {
            body["parallel_tool_calls"] = json!(true);
        }
    }
    crate::merge_extra_body(&mut body, input.extra_body)?;
    Ok(body)
}

#[derive(Default)]
struct PartialCall {
    /// The output item's `id`.
    item_id: String,
    call_id: String,
    /// The item's position in the response's `output`.
    output_index: Option<u64>,
    name: String,
    arguments: String,
    complete: bool,
}

/// What names a function-call item in an event: its item id, its call id and its output index.
#[derive(Clone, Copy, Default)]
struct CallKey<'a> {
    item_id: Option<&'a str>,
    call_id: Option<&'a str>,
    output_index: Option<u64>,
}

impl<'a> CallKey<'a> {
    fn of_item(item: &'a Value, output_index: Option<u64>) -> Self {
        let text = |key: &str| {
            item.get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        };
        Self {
            item_id: text("id"),
            call_id: text("call_id"),
            output_index,
        }
    }

    fn of_event(data: &'a Value) -> Self {
        Self {
            item_id: data
                .get("item_id")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty()),
            call_id: None,
            output_index: data.get("output_index").and_then(Value::as_u64),
        }
    }
}

#[derive(Default)]
pub(crate) struct ResponsesStream {
    text: String,
    /// The text of the message items that were done, in case none of it came as deltas.
    item_text: String,
    reasoning: Vec<ReasoningPart>,
    /// Function calls in the order they started.
    calls: Vec<PartialCall>,
    usage: Usage,
    finish: Option<FinishReason>,
    refusal: bool,
    terminal: bool,
}

impl ResponsesStream {
    /// The text of a message item.
    fn message_text(item: &Value) -> String {
        let parts = item.get("content").and_then(Value::as_array);
        parts
            .into_iter()
            .flatten()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("output_text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect()
    }

    /// The call an event names: by item id, then call id, then output index. A server may leave
    /// out the item id, so `output_item.added`, the argument events, `output_item.done` and the
    /// final response's output must still meet on one call.
    fn find_call(&self, key: CallKey) -> Option<usize> {
        let by = |matches: &dyn Fn(&PartialCall) -> bool| self.calls.iter().position(matches);
        key.item_id
            .and_then(|id| by(&|call| call.item_id == id))
            .or_else(|| key.call_id.and_then(|id| by(&|call| call.call_id == id)))
            .or_else(|| {
                key.output_index
                    .and_then(|index| by(&|call| call.output_index == Some(index)))
            })
    }

    /// The call `key` names, or a new one. `continues`: an event about a call already started
    /// (the argument events), which goes to the latest call when it names none.
    fn call_entry(&mut self, key: CallKey, continues: bool) -> &mut PartialCall {
        let slot = match self.find_call(key) {
            Some(slot) => slot,
            None if continues && !self.calls.is_empty() => self.calls.len() - 1,
            None => {
                self.calls.push(PartialCall::default());
                self.calls.len() - 1
            }
        };
        let entry = &mut self.calls[slot];
        if let Some(id) = key.item_id {
            if entry.item_id.is_empty() {
                entry.item_id = id.to_string();
            }
        }
        if let Some(id) = key.call_id {
            entry.call_id = id.to_string();
        }
        if entry.output_index.is_none() {
            entry.output_index = key.output_index;
        }
        entry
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

    fn take_item(&mut self, item: &Value, output_index: Option<u64>) {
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
                // The same item can arrive through both `output_item.done` and the final response:
                // known by its id, or, for an item without one, by being the same item.
                let id = item.get("id").and_then(Value::as_str);
                let known = self.reasoning.iter().any(|existing| match id {
                    Some(_) => {
                        existing
                            .value()
                            .and_then(|value| value.get("id"))
                            .and_then(Value::as_str)
                            == id
                    }
                    None => existing.value() == Some(item),
                });
                if !known {
                    self.reasoning.push(part);
                }
            }
            Some("function_call") => {
                let entry = self.call_entry(CallKey::of_item(item, output_index), false);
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
                        let output_index = data.get("output_index").and_then(Value::as_u64);
                        let entry = self.call_entry(CallKey::of_item(item, output_index), false);
                        if let Some(name) = item.get("name").and_then(Value::as_str) {
                            entry.name = name.to_string();
                        }
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let delta = data.get("delta").and_then(Value::as_str).unwrap_or("");
                self.call_entry(CallKey::of_event(data), true)
                    .arguments
                    .push_str(delta);
            }
            "response.function_call_arguments.done" => {
                if let Some(arguments) = data.get("arguments").and_then(Value::as_str) {
                    self.call_entry(CallKey::of_event(data), true).arguments =
                        arguments.to_string();
                }
            }
            "response.output_item.done" => {
                if let Some(item) = data.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("message") {
                        self.item_text.push_str(&Self::message_text(item));
                    }
                    self.take_item(item, data.get("output_index").and_then(Value::as_u64));
                }
            }
            "response.completed" | "response.incomplete" => {
                self.terminal = true;
                let response = data.get("response").unwrap_or(data);
                if let Some(usage) = response.get("usage").filter(|usage| usage.is_object()) {
                    self.take_usage(usage);
                }
                if let Some(output) = response.get("output").and_then(Value::as_array) {
                    for (index, item) in output.iter().enumerate() {
                        let output_index = Some(index as u64);
                        let is_call =
                            item.get("type").and_then(Value::as_str) == Some("function_call");
                        let known = is_call
                            && self
                                .find_call(CallKey::of_item(item, output_index))
                                .is_some_and(|slot| self.calls[slot].complete);
                        if !known {
                            self.take_item(item, output_index);
                        }
                    }
                }
                // A server may send no `output_text.delta`: the text is then in the message items only.
                if self.text.is_empty() {
                    let output = response.get("output").and_then(Value::as_array);
                    let mut text: String = output
                        .into_iter()
                        .flatten()
                        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
                        .map(Self::message_text)
                        .collect();
                    if text.is_empty() {
                        text = std::mem::take(&mut self.item_text);
                    }
                    if !text.is_empty() {
                        self.text.push_str(&text);
                        out.text.push(text);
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
                // a failed response still reports what it was billed for
                if let Some(usage) = data
                    .pointer("/response/usage")
                    .filter(|usage| usage.is_object())
                {
                    self.take_usage(usage);
                }
                let message = data
                    .pointer("/response/error/message")
                    .or_else(|| data.pointer("/error/message"))
                    .or_else(|| data.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("the provider reported a failed response");
                let error = data
                    .pointer("/response/error")
                    .or_else(|| data.get("error"))
                    .unwrap_or(data);
                let code = error
                    .get("code")
                    .or_else(|| data.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return Err(crate::proto::stream_error(
                    format!("Provider stream error: {code} {message}"),
                    &[
                        error.get("code"),
                        error.get("type"),
                        error.get("status"),
                        data.get("code"),
                    ],
                ));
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
        for call in self.calls {
            // Without a call id the item id is the one to answer; with neither, one is generated
            // when the reply is complete (`assign_call_ids`).
            let id = if call.call_id.is_empty() {
                call.item_id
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
