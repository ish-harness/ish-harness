//! Gemini generateContent: request body and streamed reply parser.

use crate::call::FinishReason;
use crate::effort::Thinking;
use crate::proto::{BuildInput, Parsed, StreamFailure, StreamOut, StreamParser, Usage};
use crate::types::ToolCall;
use crate::wire::{field, ReasoningPart, WireMessage};
use serde_json::{json, Value};

fn inline_data(media_type: &str, data: &str) -> Value {
    json!({"inlineData": {"mimeType": media_type, "data": data}})
}

fn signature_for<'a>(message: &'a WireMessage, anchor: &str) -> Option<&'a str> {
    message
        .reasoning()
        .filter(|part| {
            part.field() == Some(field::GEMINI_SIGNATURE) && part.anchor() == Some(anchor)
        })
        .find_map(|part| part.signature.as_deref())
}

/// The `contents` array. A model turn is rebuilt with its thought parts and every
/// `thoughtSignature` exactly where it came; consecutive tool results share one user turn, with a
/// tool result's images in the function response's parts on the 3 family, which takes multimodal
/// function responses, and as `inlineData` parts after the function response on earlier models,
/// which refuse them.
pub(crate) fn contents_json(messages: &[WireMessage], multimodal_responses: bool) -> Vec<Value> {
    let mut contents: Vec<Value> = Vec::new();
    let mut last_was_tool = false;
    for message in messages.iter().filter(|message| message.role != "system") {
        let is_tool = message.role == "tool";
        if is_tool {
            let response = json!({
                "functionResponse": {
                    "name": message.name.as_deref().unwrap_or("tool"),
                    "response": {"content": message.text_content()},
                }
            });
            let images: Vec<Value> = message
                .images()
                .map(|(media_type, data)| inline_data(media_type, data))
                .collect();
            let mut new_parts = vec![response];
            if !images.is_empty() {
                if multimodal_responses {
                    new_parts[0]["functionResponse"]["parts"] = Value::Array(images);
                } else {
                    new_parts.extend(images);
                }
            }
            if last_was_tool {
                if let Some(parts) = contents
                    .last_mut()
                    .and_then(|content| content.get_mut("parts"))
                    .and_then(Value::as_array_mut)
                {
                    parts.extend(new_parts);
                    continue;
                }
            }
            contents.push(json!({"role": "user", "parts": new_parts}));
            last_was_tool = true;
            continue;
        }
        last_was_tool = false;
        let mut parts: Vec<Value> = Vec::new();
        if message.role == "assistant" {
            for part in message.reasoning() {
                if part.field() == Some(field::GEMINI_THOUGHT_PART) {
                    if let Some(value) = part.value() {
                        parts.push(value.clone());
                    }
                }
            }
            for text in message.texts() {
                let mut part = json!({"text": text});
                if let Some(signature) = signature_for(message, "text") {
                    part["thoughtSignature"] = json!(signature);
                }
                parts.push(part);
            }
            for (index, call) in message.tool_calls.iter().enumerate() {
                let mut part = json!({"functionCall": {"name": call.name, "args": call.arguments}});
                if let Some(signature) = signature_for(message, &format!("functionCall:{index}")) {
                    part["thoughtSignature"] = json!(signature);
                }
                parts.push(part);
            }
        } else {
            for text in message.texts() {
                parts.push(json!({"text": text}));
            }
            for (media_type, data) in message.images() {
                parts.push(inline_data(media_type, data));
            }
        }
        if parts.is_empty() {
            continue;
        }
        let role = if message.role == "assistant" {
            "model"
        } else {
            "user"
        };
        contents.push(json!({"role": role, "parts": parts}));
    }
    contents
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
    let mut config = json!({});
    if let Some(temperature) = input.temperature {
        config["temperature"] = json!(temperature);
    }
    if let Some(limit) = input.reply_limit {
        config["maxOutputTokens"] = json!(limit);
    }
    match input.thinking {
        Thinking::Budget(budget) => {
            config["thinkingConfig"] =
                json!({"thinkingBudget": budget, "includeThoughts": input.show_reasoning});
        }
        Thinking::Level(level) => {
            config["thinkingConfig"] =
                json!({"thinkingLevel": level, "includeThoughts": input.show_reasoning});
        }
        Thinking::Disabled => {
            config["thinkingConfig"] = json!({"thinkingBudget": 0});
        }
        Thinking::LowestLevel(level) => {
            config["thinkingConfig"] = json!({"thinkingLevel": level});
        }
        Thinking::None
        | Thinking::Skipped { .. }
        | Thinking::Adaptive(_)
        | Thinking::BetweenTools => {}
    }
    if let Some(schema) = input
        .schema
        .and_then(crate::schema_formats::gemini_schema_type)
    {
        config["responseMimeType"] = json!("application/json");
        config["responseSchema"] = schema;
    }
    // Assigned, here and below, so the built trees are moved and not copied by `json!`.
    let mut body = json!({ "contents": null });
    body["contents"] = Value::from(contents_json(
        input.messages,
        crate::effort::gemini_has_thinking_levels(input.model),
    ));
    if config.as_object().is_some_and(|object| !object.is_empty()) {
        body["generationConfig"] = config;
    }
    if !system.is_empty() {
        body["systemInstruction"] = json!({"parts": [{"text": system}]});
    }
    let declarations: Vec<Value> = input
        .tools
        .iter()
        .filter_map(|tool| tool.get("function"))
        .map(|function| {
            let mut declaration = json!({
                "name": function.get("name"),
                "description": function.get("description").and_then(Value::as_str).unwrap_or(""),
                // JSON Schema as written: `parameters` takes only the OpenAPI subset and
                // refuses common keywords such as `additionalProperties`.
                "parametersJsonSchema": null,
            });
            declaration["parametersJsonSchema"] =
                crate::schema_annotations::parameters_of(function);
            declaration
        })
        .collect();
    if !declarations.is_empty() {
        body["tools"] = json!([{ "functionDeclarations": null }]);
        body["tools"][0]["functionDeclarations"] = Value::Array(declarations);
    }
    Ok(body)
}

#[derive(Default)]
pub(crate) struct GeminiStream {
    text: String,
    /// Thought parts, consecutive thought text merged.
    thoughts: Vec<Value>,
    signatures: Vec<ReasoningPart>,
    calls: Vec<ToolCall>,
    usage: Usage,
    finish: Option<FinishReason>,
    blocked: bool,
    terminal: bool,
}

impl GeminiStream {
    fn take_part(&mut self, part: &Value, out: &mut StreamOut) {
        let signature = part.get("thoughtSignature").and_then(Value::as_str);
        if part.get("thought").and_then(Value::as_bool) == Some(true) {
            let text = part.get("text").and_then(Value::as_str).unwrap_or("");
            if !text.is_empty() {
                out.reasoning.push(text.to_string());
            }
            match self.thoughts.last_mut() {
                Some(last) if last.get("thoughtSignature").is_none() => {
                    let merged = format!(
                        "{}{}",
                        last.get("text").and_then(Value::as_str).unwrap_or(""),
                        text
                    );
                    last["text"] = json!(merged);
                    if let Some(signature) = signature {
                        last["thoughtSignature"] = json!(signature);
                    }
                }
                _ => self.thoughts.push(part.clone()),
            }
            return;
        }
        if let Some(call) = part.get("functionCall") {
            let index = self.calls.len();
            // Gemini may send no id: one is generated when the reply is complete
            // (`assign_call_ids`).
            self.calls.push(ToolCall {
                id: call
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                name: call
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                arguments: call
                    .get("args")
                    .filter(|args| args.as_str() != Some(""))
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            });
            if let Some(signature) = signature {
                self.push_signature(signature, format!("functionCall:{index}"));
            }
            return;
        }
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if !text.is_empty() {
                self.text.push_str(text);
                out.text.push(text.to_string());
            }
            if let Some(signature) = signature {
                self.push_signature(signature, "text".to_string());
            }
        }
    }

    fn push_signature(&mut self, signature: &str, anchor: String) {
        let mut part = ReasoningPart {
            signature: Some(signature.to_string()),
            provider_data: Some(json!({
                "field": field::GEMINI_SIGNATURE,
                "anchor": anchor,
                "value": signature,
            })),
            ..ReasoningPart::default()
        };
        part.text = None;
        self.signatures.push(part);
    }
}

impl StreamParser for GeminiStream {
    fn event(
        &mut self,
        _name: &str,
        data: &Value,
        out: &mut StreamOut,
    ) -> Result<(), StreamFailure> {
        if data.as_str() == Some("[DONE]") {
            return Ok(());
        }
        if let Some(error) = data.get("error").filter(|error| !error.is_null()) {
            return Err(crate::proto::stream_error(
                format!("Provider stream error: {error}"),
                &[error.get("status"), error.get("code"), error.get("type")],
            ));
        }
        if let Some(reason) = data
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
        {
            if !reason.is_empty() {
                self.blocked = true;
                self.terminal = true;
            }
        }
        if let Some(usage) = data.get("usageMetadata").filter(|usage| usage.is_object()) {
            let get = |key: &str| usage.get(key).and_then(Value::as_u64);
            if let Some(prompt) = get("promptTokenCount") {
                self.usage.prompt = prompt;
                self.usage.reported = true;
            }
            let candidates = get("candidatesTokenCount");
            let thoughts = get("thoughtsTokenCount");
            if let Some(thoughts) = thoughts {
                self.usage.reasoning = thoughts;
            }
            if let Some(candidates) = candidates {
                // Thought tokens are billed as output: they stay inside the completion count and
                // are also reported as reasoning tokens.
                self.usage.completion = candidates.saturating_add(self.usage.reasoning);
            } else if let Some(thoughts) = thoughts {
                self.usage.completion = self.usage.completion.max(thoughts);
            }
            if let Some(cached) = get("cachedContentTokenCount") {
                self.usage.cached = cached;
            }
        }
        if let Some(candidate) = data.pointer("/candidates/0") {
            if let Some(parts) = candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
            {
                for part in parts {
                    self.take_part(part, out);
                }
            }
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                if !reason.is_empty() && reason != "FINISH_REASON_UNSPECIFIED" {
                    self.terminal = true;
                    let mapped = match reason {
                        "STOP" => FinishReason::Stop,
                        "MAX_TOKENS" => FinishReason::Length,
                        "SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST" => FinishReason::Refusal,
                        other => FinishReason::Other(other.to_string()),
                    };
                    // repeated finish reasons are tolerated: a refusal or length is not overwritten
                    if self.finish.is_none() || self.finish == Some(FinishReason::Stop) {
                        self.finish = Some(mapped);
                    }
                }
            }
        }
        Ok(())
    }

    fn terminal(&self) -> bool {
        self.terminal
    }

    /// Gemini sends no end marker: the chunk with the finish reason carries the usage, and
    /// nothing follows it.
    fn ended(&self) -> bool {
        self.terminal && self.usage.reported
    }

    fn usage(&self) -> Usage {
        self.usage
    }

    fn finish(self: Box<Self>) -> Parsed {
        let mut parsed = Parsed {
            text: self.text,
            tool_calls: self.calls,
            usage: self.usage,
            finish: self.finish,
            ..Parsed::default()
        };
        for thought in self.thoughts {
            let mut part = ReasoningPart::with_field(field::GEMINI_THOUGHT_PART, thought.clone());
            part.text = thought
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string);
            part.signature = thought
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .map(str::to_string);
            parsed.reasoning.push(part);
        }
        parsed.reasoning.extend(self.signatures);
        if self.blocked {
            parsed.finish = Some(FinishReason::Refusal);
        } else if parsed.finish == Some(FinishReason::Stop) && !parsed.tool_calls.is_empty() {
            parsed.finish = Some(FinishReason::ToolCalls);
        }
        parsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_function_call_with_empty_argument_text_has_no_arguments() {
        let mut stream = GeminiStream::default();
        let mut out = StreamOut::default();
        stream.take_part(
            &json!({"functionCall": {"name": "t", "args": ""}}),
            &mut out,
        );
        stream.take_part(
            &json!({"functionCall": {"name": "t", "args": [1]}}),
            &mut out,
        );
        assert_eq!(stream.calls[0].arguments, json!({}));
        assert_eq!(stream.calls[1].arguments, json!([1]));
    }
}
