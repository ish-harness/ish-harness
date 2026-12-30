//! What the debug text of an SDK value shows of a secret member: its names, never a value (the `DebugText` answer of
//! `ish_ffi_union_variant`). Each SDK prints this in its own form and holds no rule of its own.

use serde_json::{json, Value};

/// What is shown instead of a value, shared with the SDK descriptions.
pub fn placeholder() -> &'static str {
    static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(include_str!("../../schemas/sdk-runtime.json"))
            .expect("the SDK runtime schema is valid")
    })["debug_text"]["placeholder"]
        .as_str()
        .expect("the debug placeholder is text")
}

/// The answer of `DebugText` and `DebugValues` for `raw`, the text a host's serializer wrote of a secret member, records and
/// marks included (the host asks nothing of Rust before this, so nothing is refused before this). It never fails: a value Rust
/// refuses (a lone surrogate, nesting past what Rust reads, a number no request may hold) is the placeholder.
pub(super) fn answer(union: &str, raw: &str) -> Value {
    let folded = if raw.contains("\\u0000ish") {
        super::host_wire::host_records_text(raw)
    } else {
        Ok(super::non_finite::floats(raw))
    };
    // A value the host's serializer could not write at all (it refers to itself) is hidden whole.
    let shown = folded
        .ok()
        .filter(|_| raw != UNWRITABLE)
        .and_then(|text| super::parse_host_json(&super::non_finite::bare_tokens(&text)).ok())
        .map_or_else(
            || json!(placeholder()),
            |value| shown(&value, union == "DebugText"),
        );
    json!({"variant": union, "text": display(&shown), "shown": shown})
}

/// What a host sends in place of a value its serializer cannot write.
const UNWRITABLE: &str = r#"{"unwritable":true}"#;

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
    let nested = input.get("nested").and_then(Value::as_array);
    let fields = keys
        .iter()
        .filter(|key| !dropped.contains(key))
        .map(|key| {
            let action = if nested.map_or(key == "m", |keys| keys.contains(key)) {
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

/// Plan a complete host object display in one answer. Host values are snapshots; kept members are
/// read from the original host object. Python also supplies native reprs for kept values.
pub(super) fn object(input: Value) -> Result<Value, String> {
    let members = input["members"]
        .as_array()
        .ok_or("members must be an array")?;
    let keys = members
        .iter()
        .map(|member| member["key"].clone())
        .collect::<Vec<_>>();
    let mut request = input.clone();
    request["keys"] = keys.into();
    let plan = fields(request)?;
    let mut result = Vec::new();
    let mut python = Vec::new();
    for field in plan["fields"].as_array().ok_or("missing fields")? {
        let key = field["key"].as_str().ok_or("key must be text")?;
        let member = members
            .iter()
            .find(|member| member["key"] == key)
            .ok_or("missing member")?;
        let action = field["action"].as_str().ok_or("missing action")?;
        let value = &member["value"];
        let action = if input["class"].is_null()
            && value.is_null()
            && member["unavailable"] != true
            && matches!(action, "secret" | "pairs")
        {
            "keep"
        } else {
            action
        };
        if input["class"].is_string()
            && member["unavailable"] == true
            && matches!(action, "secret" | "pairs")
        {
            return Ok(json!({"fields": [], "text": placeholder()}));
        }
        let shown = if member["unavailable"] == true {
            json!(placeholder())
        } else {
            match action {
                "secret" | "pairs" => shown(value, action == "pairs"),
                _ => Value::Null,
            }
        };
        let children = if action == "nested" {
            let nested = value
                .as_object()
                .into_iter()
                .flatten()
                .map(|(key, value)| json!({"key": key, "value": value}))
                .collect::<Vec<_>>();
            let mut next = input.clone();
            next["members"] = nested.into();
            next["dropped"] = json!([]);
            object(next)?["fields"].clone()
        } else {
            json!([])
        };
        let rendered = match action {
            "keep" => member["repr"].as_str().unwrap_or(placeholder()).to_owned(),
            _ => python_repr(&shown),
        };
        python.push(format!("{key}={rendered}"));
        result.push(
            json!({"key": key, "action": action, "shown": shown, "children": children,
                           "undefined": member["undefined"]}),
        );
    }
    let text = format!(
        "{}({})",
        input["class"].as_str().unwrap_or(""),
        python.join(", ")
    );
    Ok(json!({"fields": result, "text": text}))
}

// Python's display of JSON values produced by the redaction plan. Kept values use the host's repr.
fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(text) => {
            let quote = if text.contains('\'') && !text.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::from(quote);
            for ch in text.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push(quote);
            out
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(python_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(key, value)| format!("{}: {}", python_repr(&json!(key)), python_repr(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => value.to_string(),
    }
}

/// A secret member as debug text shows it: an unset member or an empty text as it is; a text (or a number) as the placeholder;
/// an object as its keys, each with the placeholder; a list as its items by this rule. With `pairs`, an item that is a
/// name-value pair shows its name, with the placeholder for the value.
pub(super) fn shown(value: &Value, pairs: bool) -> Value {
    if depth(value) > DEPTH {
        return json!(placeholder());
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
            .map(|key| (key.clone(), json!(placeholder())))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        Value::Array(items) => items.iter().map(hidden).collect::<Vec<_>>().into(),
        Value::Null => Value::Null,
        Value::String(text) if text.is_empty() => value.clone(),
        _ => json!(placeholder()),
    }
}

fn shown_pair(item: &Value) -> Value {
    // a name-value pair shows its name; any other object (a provider entry) shows its keys
    match item {
        Value::Object(pair) if pair.contains_key("value") => {
            json!({"name": pair.get("name"), "value": placeholder()})
        }
        _ => hidden(item),
    }
}

#[cfg(test)]
mod tests {
    use super::shown;
    use serde_json::json;

    #[test]
    fn a_value_no_serializer_can_write_is_the_placeholder() {
        for union in ["DebugText", "DebugValues"] {
            let answer = super::answer(union, r#"{"unwritable":true}"#);
            assert_eq!(answer["shown"], json!("<redacted>"), "{union}");
            assert_eq!(answer["text"], super::answer(union, "not json")["text"]);
        }
    }

    #[test]
    fn debug_text_never_fails_on_what_a_serializer_writes() {
        let shown_as = |raw: &str| super::answer("DebugValues", raw)["shown"].clone();
        let hidden = json!("<redacted>");
        for refused in [r#""\ud800""#, r#"{"n":"x","d":"\ud800"}"#, "not json"] {
            assert_eq!(shown_as(refused), hidden, "{refused}");
        }
        assert_eq!(
            shown_as(&format!("{}{}", "[".repeat(400), "]".repeat(400))),
            hidden
        );
        // records and the marks of floats are the serializer's own and name nothing
        assert_eq!(
            shown_as(
                r#"{"n":4614253070214989087e+9998,"o":{"\u0000ish":[1e+9990,{},{},[],[]],"k":"v"}}"#
            ),
            json!({"n": "<redacted>", "o": "<redacted>"})
        );
    }

    #[test]
    fn a_whole_object_is_planned_and_formatted_without_exposing_secrets() {
        let plan = super::object(json!({
            "class": "Config", "secret": ["token", "headers"], "pairs": ["headers"],
            "dropped": ["created"], "nested": [],
            "members": [
                {"key": "name", "repr": "'test'"},
                {"key": "token", "value": "private"},
                {"key": "headers", "value": [{"name": "auth", "value": "private"}]},
                {"key": "created", "value": "private"}
            ]
        }))
        .unwrap();
        assert_eq!(plan["text"], "Config(name='test', token='<redacted>', headers=[{'name': 'auth', 'value': '<redacted>'}])");
        assert!(!plan.to_string().contains("private"));
    }

    #[test]
    fn nested_host_objects_are_planned_in_the_same_answer() {
        let plan = super::object(json!({
            "secret": ["token"], "pairs": [], "dropped": [],
            "members": [{"key": "m", "value": {"token": "private", "name": "test"}}]
        }))
        .unwrap();
        assert_eq!(plan["fields"][0]["action"], "nested");
        assert_eq!(plan["fields"][0]["children"][0]["shown"], "<redacted>");
        assert!(!plan.to_string().contains("private"));
    }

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
