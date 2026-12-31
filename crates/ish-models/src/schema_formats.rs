//! Structured-output schema forms each provider accepts.

use serde_json::{json, Value};

pub(crate) fn strict_openai_schema_is_supported(schema: &Value) -> bool {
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

pub(crate) fn openai_json_schema_format(schema: &Value) -> Option<Value> {
    strict_openai_schema_is_supported(schema).then(|| {
        json!({
            "type": "json_schema",
            "json_schema": {"name": "ish_structured_output", "strict": true, "schema": schema}
        })
    })
}

pub(crate) fn gemini_schema_type(schema: &Value) -> Option<Value> {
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
