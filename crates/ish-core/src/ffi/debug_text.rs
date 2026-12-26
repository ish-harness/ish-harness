//! What the debug text of an SDK value shows of a secret member: its names, never a value (the `DebugText` answer of
//! `ish_ffi_union_variant`). Each SDK prints this in its own form and holds no rule of its own.

use serde_json::{json, Value};

/// What is shown instead of a value.
const PLACEHOLDER: &str = "<redacted>";

/// The deepest nesting of lists that is shown member by member; a value nested deeper is hidden whole.
const DEPTH: usize = 64;

/// Plans how a host's own properties are displayed without transporting their values.
pub(super) fn fields(input: Value) -> Result<Value, String> {
    let keys = input["keys"].as_array().ok_or("keys must be an array")?;
    let secret = input["secret"]
        .as_array()
        .ok_or("secret must be an array")?;
    let dropped = input["dropped"]
        .as_array()
        .ok_or("dropped must be an array")?;
    let pairs = input["pairs"].as_array().ok_or("pairs must be an array")?;
    let fields = keys
        .iter()
        .filter(|key| !dropped.contains(key))
        .map(|key| {
            let action = if key == "m" {
                "nested"
            } else if secret.contains(key) && pairs.contains(key) {
                "pairs"
            } else if secret.contains(key) {
                "secret"
            } else {
                "keep"
            };
            json!({"key": key, "action": action})
        })
        .collect::<Vec<_>>();
    Ok(json!({"fields": fields}))
}

/// A secret member as debug text shows it: an unset member or an empty text as it is; a text (or a number) as the placeholder;
/// an object as its keys, each with the placeholder; a list as its items by this rule. With `pairs`, an item that is a
/// name-value pair shows its name, with the placeholder for the value.
pub(super) fn shown(value: &Value, pairs: bool) -> Value {
    if depth(value) > DEPTH {
        return json!(PLACEHOLDER);
    }
    match value {
        Value::Array(items) if pairs => items.iter().map(shown_pair).collect::<Vec<_>>().into(),
        _ => hidden(value),
    }
}

/// Display a value already redacted by `shown`.
pub(super) fn display(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(display).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(members) => format!(
            "{{{}}}",
            members
                .iter()
                .map(|(key, value)| format!("{key} = {}", display(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => value.to_string(),
    }
}

fn depth(value: &Value) -> usize {
    value
        .as_array()
        .map_or(0, |items| 1 + items.iter().map(depth).max().unwrap_or(0))
}

fn hidden(value: &Value) -> Value {
    match value {
        Value::Object(members) => members
            .keys()
            .map(|key| (key.clone(), json!(PLACEHOLDER)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        Value::Array(items) => items.iter().map(hidden).collect::<Vec<_>>().into(),
        Value::Null => Value::Null,
        Value::String(text) if text.is_empty() => value.clone(),
        _ => json!(PLACEHOLDER),
    }
}

fn shown_pair(item: &Value) -> Value {
    // a name-value pair shows its name; any other object (a provider entry) shows its keys
    match item {
        Value::Object(pair) if pair.contains_key("value") => {
            json!({"name": pair.get("name"), "value": PLACEHOLDER})
        }
        _ => hidden(item),
    }
}

#[cfg(test)]
mod tests {
    use super::shown;
    use serde_json::json;

    #[test]
    fn host_fields_follow_the_same_display_rules() {
        let plan = super::fields(json!({"keys":["created","m","key","headers","name"],
            "secret":["key","headers"], "dropped":["created"], "pairs":["headers"]}))
        .unwrap();
        assert_eq!(
            plan["fields"],
            json!([
            {"key":"m","action":"nested"},
                {"key":"key","action":"secret"}, {"key":"headers","action":"pairs"},
                {"key":"name","action":"keep"}
            ])
        );
    }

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
            assert_eq!(shown(&value, true), expected, "{value}");
        }
    }

    #[test]
    fn a_callers_object_names_nothing_and_deep_nesting_is_hidden_whole() {
        let value = json!([{"name": "x", "value": "y"}]);
        assert_eq!(
            shown(&value, false),
            json!([{"name": "<redacted>", "value": "<redacted>"}])
        );
        let mut deep = json!("x");
        for _ in 0..100 {
            deep = json!([deep]);
        }
        assert_eq!(shown(&deep, true), json!("<redacted>"));
    }
}
