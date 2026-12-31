//! Removal of ISH-private schema annotations before tool schemas reach a
//! model provider.
//!
//! `x-ish-unfoldable` and `x-ish-unfold-strategy` are read by the data plane
//! (`ish-data-plane`), so they must stay on schemas inside the runtime. They
//! are never meant for a provider, so every provider request builder applies
//! this function at the boundary. SDKs therefore need no stripping logic.

use serde_json::Value;

const PRIVATE_KEYS: [&str; 2] = ["x-ish-unfoldable", "x-ish-unfold-strategy"];

/// Recursively drop ISH-private annotation keys from a JSON schema value.
pub fn strip_provider_annotations(value: Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .filter(|(key, _)| !PRIVATE_KEYS.contains(&key.as_str()))
                .map(|(key, value)| (key, strip_provider_annotations(value)))
                .collect(),
        ),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(strip_provider_annotations).collect())
        }
        other => other,
    }
}

/// The parameter schema a declaration of `function` sends: its own without ish's annotations, or an object with none.
pub(crate) fn parameters_of(function: &Value) -> Value {
    function.get("parameters").cloned().map_or_else(
        || serde_json::json!({"type": "object", "properties": {}}),
        strip_provider_annotations,
    )
}

/// Strip annotations from the `function.parameters` schema of every tool in an
/// OpenAI-style tool list.
pub fn strip_tool_annotations(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .cloned()
        .map(|mut tool| {
            if let Some(parameters) = tool
                .get_mut("function")
                .and_then(|function| function.get_mut("parameters"))
            {
                *parameters = strip_provider_annotations(parameters.take());
            }
            tool
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strips_nested_private_keys_and_keeps_everything_else() {
        let schema = json!({
            "type": "object",
            "x-ish-unfoldable": true,
            "properties": {
                "body": {"type": "string", "x-ish-unfold-strategy": "head", "description": "x-ish-unfoldable"},
                "items": {"type": "array", "items": [{"x-ish-unfoldable": true, "type": "string"}]}
            }
        });
        assert_eq!(
            strip_provider_annotations(schema),
            json!({
                "type": "object",
                "properties": {
                    "body": {"type": "string", "description": "x-ish-unfoldable"},
                    "items": {"type": "array", "items": [{"type": "string"}]}
                }
            })
        );
    }

    #[test]
    fn strips_tool_parameters_without_touching_other_fields() {
        let tools = vec![json!({"type": "function", "function": {
            "name": "t", "parameters": {"type": "object", "x-ish-unfoldable": true}}})];
        let out = strip_tool_annotations(&tools);
        assert_eq!(out[0]["function"]["parameters"], json!({"type": "object"}));
        assert_eq!(out[0]["function"]["name"], "t");
        assert!(tools[0]["function"]["parameters"]["x-ish-unfoldable"]
            .as_bool()
            .unwrap());
    }
}
