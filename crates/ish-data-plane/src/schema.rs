//! Shared JSON Schema transformations used by language bindings.

use serde_json::Value;

fn is_python_falsey(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(value) => value.as_f64() == Some(0.0),
        Value::String(value) => value.is_empty(),
        Value::Array(value) => value.is_empty(),
        Value::Object(value) => value.is_empty(),
    }
}

/// Remove non-essential schema metadata before sending a tool definition.
///
/// This mirrors the historical Python `minify_json_schema` contract: recurse
/// through objects and arrays, remove titles and `$schema`, omit empty
/// descriptions, and omit `additionalProperties: false`.
pub fn minify_json_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, value)| {
                    !matches!(key.as_str(), "title" | "$schema")
                        && !(key.as_str() == "additionalProperties"
                            && *value == &Value::Bool(false))
                        && !(key.as_str() == "description" && is_python_falsey(value))
                })
                .map(|(key, value)| (key.clone(), minify_json_schema(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(minify_json_schema).collect()),
        _ => schema.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::minify_json_schema;
    use serde_json::json;

    #[test]
    fn minifies_recursively_through_objects_and_arrays() {
        let schema = json!({
            "$schema": "draft",
            "title": "Root",
            "description": "",
            "properties": {
                "nested": {
                    "title": "Nested",
                    "additionalProperties": false,
                    "anyOf": [
                        {"type": "string", "title": "Variant"},
                        {"type": "null", "description": ""}
                    ]
                }
            },
            "default": {"title": "A value", "description": "kept"}
        });
        assert_eq!(
            minify_json_schema(&schema),
            json!({
                "properties": {"nested": {"anyOf": [{"type":"string"}, {"type":"null"}]}},
                "default": {"description":"kept"}
            })
        );
    }
}
