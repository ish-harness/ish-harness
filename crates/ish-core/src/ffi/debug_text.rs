//! What the debug text of an SDK value shows of a secret member: its names, never a value (the `DebugText` answer of
//! `ish_ffi_union_variant`). Each SDK prints this in its own form and holds no rule of its own.

use serde_json::{json, Value};

/// What is shown instead of a value.
const PLACEHOLDER: &str = "<redacted>";

/// A secret member as debug text shows it: an unset member or an empty text as it is; a text (or a number) as the placeholder;
/// an object as its keys, each with the placeholder; a list as its items by this rule; a name-value pair as its name, with the
/// placeholder for the value.
pub(super) fn shown(value: &Value) -> Value {
    match value {
        Value::Object(members) => members
            .keys()
            .map(|key| (key.clone(), json!(PLACEHOLDER)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        Value::Array(items) => items.iter().map(shown_item).collect::<Vec<_>>().into(),
        Value::Null => Value::Null,
        Value::String(text) if text.is_empty() => value.clone(),
        _ => json!(PLACEHOLDER),
    }
}

fn shown_item(item: &Value) -> Value {
    // a name-value pair shows its name; any other object (a provider entry) shows its keys
    match item {
        Value::Object(pair) if pair.contains_key("value") => {
            json!({"name": pair.get("name"), "value": PLACEHOLDER})
        }
        _ => shown(item),
    }
}

#[cfg(test)]
mod tests {
    use super::shown;
    use serde_json::json;

    #[test]
    fn debug_text_shows_names_and_never_a_value() {
        for (value, expected) in [
            (json!(null), json!(null)),
            (json!(""), json!("")),
            (json!("key"), json!("<redacted>")),
            (json!(7), json!("<redacted>")),
            (
                json!({"b": "x", "a": {"c": 1}}),
                json!({"b": "<redacted>", "a": "<redacted>"}),
            ),
            (
                json!([{"name": "h", "value": "x"}, {"api_key": "x", "model": "m"}, "x", null]),
                json!([{"name": "h", "value": "<redacted>"}, {"api_key": "<redacted>", "model": "<redacted>"}, "<redacted>", null]),
            ),
        ] {
            assert_eq!(shown(&value), expected, "{value}");
        }
    }
}
