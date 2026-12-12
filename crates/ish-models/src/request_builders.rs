use super::{merge_extra_body, temperature_unsupported};
use crate::types::ChatMessage;
use serde_json::{json, Value};

pub(super) fn openai_chat_messages_json(history: &[ChatMessage]) -> Vec<serde_json::Value> {
    history
        .iter()
        .map(|message| {
            let mut map = serde_json::Map::new();
            map.insert("role".to_string(), json!(message.role));
            if let Some(content) = &message.content {
                map.insert("content".to_string(), json!(content));
            }
            if let Some(calls) = &message.tool_calls {
                let calls = calls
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
                    .collect::<Vec<_>>();
                map.insert("tool_calls".to_string(), json!(calls));
            }
            if let Some(tool_call_id) = &message.tool_call_id {
                map.insert("tool_call_id".to_string(), json!(tool_call_id));
            }
            if let Some(name) = &message.name {
                map.insert("name".to_string(), json!(name));
            }
            serde_json::Value::Object(map)
        })
        .collect()
}

pub(super) fn openai_chat_request_body(
    model: &str,
    history: &[ChatMessage],
    tools: &[serde_json::Value],
    temperature: f64,
    max_output_tokens: Option<u32>,
    reasoning_effort: Option<&str>,
) -> serde_json::Value {
    let mut body = json!({
        "model": model,
        "messages": openai_chat_messages_json(history),
        "temperature": temperature,
    });
    if let Some(max_tokens) = max_output_tokens {
        body["max_completion_tokens"] = json!(max_tokens);
    }
    if temperature_unsupported(model) {
        body.as_object_mut()
            .map(|object| object.remove("temperature"));
    }
    if let Some(effort) = reasoning_effort {
        body["reasoning_effort"] = json!(effort);
    }
    if !tools.is_empty() {
        body["tools"] = json!(crate::schema_annotations::strip_tool_annotations(tools));
    }
    body
}

pub(super) fn strict_openai_schema_is_supported(schema: &Value) -> bool {
    fn visit(schema: &Value) -> bool {
        let Some(object) = schema.as_object() else {
            return false;
        };
        if object.keys().any(|key| {
            ![
                "type",
                "properties",
                "required",
                "additionalProperties",
                "items",
                "enum",
                "description",
                "title",
            ]
            .contains(&key.as_str())
        }) {
            return false;
        }
        match object.get("type").and_then(Value::as_str) {
            Some("object") => {
                if object.get("additionalProperties") != Some(&Value::Bool(false)) {
                    return false;
                }
                let Some(properties) = object.get("properties").and_then(Value::as_object) else {
                    return false;
                };
                let Some(required) = object.get("required").and_then(Value::as_array) else {
                    return false;
                };
                if properties
                    .keys()
                    .any(|key| !required.iter().any(|item| item.as_str() == Some(key)))
                {
                    return false;
                }
                properties.values().all(visit)
            }
            Some("array") => object.get("items").is_some_and(visit),
            Some("string" | "number" | "integer" | "boolean") => true,
            _ => false,
        }
    }
    schema.get("type").and_then(Value::as_str) == Some("object") && visit(schema)
}

pub(super) fn openai_json_schema_format(schema: &Value) -> Option<Value> {
    strict_openai_schema_is_supported(schema).then(|| {
        json!({
            "type": "json_schema",
            "json_schema": {"name": "ish_structured_output", "strict": true, "schema": schema}
        })
    })
}

pub(super) fn gemini_schema_type(schema: &Value) -> Option<Value> {
    let object = schema.as_object()?;
    if object.keys().any(|key| {
        ![
            "type",
            "properties",
            "required",
            "items",
            "enum",
            "description",
            "title",
            "format",
            "nullable",
        ]
        .contains(&key.as_str())
    }) {
        return None;
    }
    let mut converted = serde_json::Map::new();
    let kind = object.get("type")?.as_str()?.to_ascii_uppercase();
    if ![
        "OBJECT", "ARRAY", "STRING", "NUMBER", "INTEGER", "BOOLEAN", "NULL",
    ]
    .contains(&kind.as_str())
    {
        return None;
    }
    converted.insert("type".into(), json!(kind));
    for key in [
        "description",
        "title",
        "format",
        "nullable",
        "enum",
        "required",
    ] {
        if let Some(value) = object.get(key) {
            converted.insert(key.into(), value.clone());
        }
    }
    if let Some(properties) = object.get("properties") {
        let properties = properties.as_object()?;
        let mut mapped = serde_json::Map::new();
        for (key, value) in properties {
            mapped.insert(key.clone(), gemini_schema_type(value)?);
        }
        converted.insert("properties".into(), Value::Object(mapped));
    }
    if let Some(items) = object.get("items") {
        converted.insert("items".into(), gemini_schema_type(items)?);
    }
    Some(Value::Object(converted))
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OpenAiChatStreamOptions<'a> {
    pub max_output_tokens: Option<u32>,
    pub base_url: &'a str,
    pub extra_body: Option<&'a Value>,
    pub include_usage: Option<bool>,
    pub reasoning_effort: Option<&'a str>,
}

pub(super) fn openai_chat_stream_request_body(
    model: &str,
    history: &[ChatMessage],
    tools: &[serde_json::Value],
    temperature: f64,
    options: OpenAiChatStreamOptions<'_>,
) -> Result<Value, String> {
    let mut body = openai_chat_request_body(
        model,
        history,
        tools,
        temperature,
        options.max_output_tokens,
        options.reasoning_effort,
    );
    body["stream"] = json!(true);
    if options.include_usage.is_none() && options.base_url.contains("api.openai.com") {
        body["stream_options"] = json!({"include_usage": true});
    }
    merge_extra_body(&mut body, options.extra_body)?;
    if let Some(include_usage) = options.include_usage {
        body["stream_options"]["include_usage"] = json!(include_usage);
    }
    Ok(body)
}
