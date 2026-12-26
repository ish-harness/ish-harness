//! Schema-directed wire normalization. Host bindings supply a type name and JSON
//! and materialize the resulting native values. The catalogue is shared by all
//! bindings and checked against the SDK description by the generator.

use serde_json::{json, Map, Number, Value};
use std::sync::OnceLock;

mod go_fields {
    include!("host_go_fields.rs");
}

fn catalogue() -> &'static Value {
    static TYPES: OnceLock<Value> = OnceLock::new();
    TYPES.get_or_init(|| {
        serde_json::from_str(include_str!("../../schemas/wire-types.json"))
            .expect("wire-types.json is valid JSON")
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Encode,
    Decode,
}

fn walk_ref(reference: &Value, value: Value, direction: Direction) -> Result<Value, String> {
    let kind = reference["k"].as_str().ok_or("missing type kind")?;
    let valid = match kind {
        "json" | "class" | "cancellation" => true,
        "json_object" => value.is_object(),
        "string" | "bytes" => value.is_string(),
        "integer" => value
            .as_number()
            .is_some_and(|n| !n.to_string().contains(['.', 'e', 'E'])),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "list" => {
            if let Value::Array(items) = value {
                return items
                    .into_iter()
                    .map(|item| walk_ref(&reference["of"], item, direction))
                    .collect::<Result<Vec<_>, _>>()
                    .map(Value::Array);
            }
            false
        }
        "map" => {
            if let Value::Object(items) = value {
                return items
                    .into_iter()
                    .map(|(key, item)| {
                        walk_ref(&reference["of"], item, direction).map(|item| (key, item))
                    })
                    .collect::<Result<Map<_, _>, _>>()
                    .map(Value::Object);
            }
            false
        }
        "type" => {
            return walk_named(
                reference["name"].as_str().ok_or("missing type name")?,
                value,
                direction,
            )
        }
        _ => return Err("unknown type kind".into()),
    };
    if direction == Direction::Decode && !valid {
        return Err("unexpected wire value".into());
    }
    if direction == Direction::Encode && kind == "number" {
        if let Some(number) = value.as_f64().and_then(Number::from_f64) {
            return Ok(Value::Number(number));
        }
    }
    Ok(value)
}

fn fields_for(
    name: &str,
    value: &Value,
    direction: Direction,
) -> Result<Map<String, Value>, String> {
    let shape = catalogue().get(name).ok_or("unknown wire type")?;
    match shape["kind"].as_str() {
        Some("struct") => Ok(shape["fields"]
            .as_object()
            .cloned()
            .ok_or("missing fields")?),
        Some("union") if direction == Direction::Decode => {
            let variant = super::c_api::union_variant(name, value)?;
            if !shape["variants"]
                .as_array()
                .is_some_and(|v| v.contains(&json!(variant)))
            {
                return Err("unexpected union variant".into());
            }
            fields_for(variant, value, direction)
        }
        Some("union") => {
            let mut fields = Map::new();
            for variant in shape["variants"].as_array().ok_or("missing variants")? {
                fields.extend(fields_for(
                    variant.as_str().ok_or("invalid variant")?,
                    value,
                    direction,
                )?);
            }
            Ok(fields)
        }
        Some("enum") => Ok(Map::new()),
        _ => Err("unknown wire kind".into()),
    }
}

fn walk_named(name: &str, value: Value, direction: Direction) -> Result<Value, String> {
    let shape = catalogue().get(name).ok_or("unknown wire type")?;
    if shape["kind"] == "enum" {
        return if direction == Direction::Decode && !value.is_string() {
            Err("unexpected enum value".into())
        } else {
            Ok(value)
        };
    }
    if !value.is_object() {
        return if direction == Direction::Encode {
            Ok(value)
        } else {
            Err("expected an object".into())
        };
    }
    let fields = fields_for(name, &value, direction)?;
    let mut out = Map::new();
    for (key, item) in value.as_object().ok_or("expected an object")? {
        match fields.get(key) {
            Some(field) => {
                if direction == Direction::Encode {
                    if item.is_null() {
                        if field["sent"] == true {
                            out.insert(key.clone(), Value::Null);
                        }
                        continue;
                    }
                    if field["unset"] == true && item.as_str() == Some("") {
                        continue;
                    }
                } else if item.is_null() {
                    out.insert(key.clone(), Value::Null);
                    continue;
                }
                out.insert(
                    key.clone(),
                    walk_ref(&field["type"], item.clone(), direction)?,
                );
            }
            None if direction == Direction::Encode || shape["open"] == true => {
                out.insert(key.clone(), item.clone());
            }
            None => {}
        }
    }
    Ok(Value::Object(out))
}

/// Normalize a request or response according to the named Rust wire type.
pub(super) fn normalize(input: Value) -> Result<Value, String> {
    normalize_inner(input).map_err(|_| {
        let failure = super::host_failure::host_code_envelope("decode_failed", json!({}));
        super::coded_error(
            "decode_failed",
            failure["error"].as_str().unwrap_or_default(),
        )
    })
}

fn normalize_inner(input: Value) -> Result<Value, String> {
    if input["direction"] == "go_fields" {
        return go_fields::select(input);
    }
    if input["direction"] == "go_field" {
        return go_fields::disposition(input);
    }
    if input["direction"] == "partition" {
        let mut value = input
            .get("value")
            .and_then(Value::as_object)
            .cloned()
            .ok_or("expected an object")?;
        let known = input["known"].as_array().ok_or("missing known fields")?;
        value.retain(|key, _| !known.contains(&json!(key)));
        return Ok(Value::Object(value));
    }
    let direction = match input["direction"].as_str() {
        Some("encode") => Direction::Encode,
        Some("decode") => Direction::Decode,
        _ => return Err("missing wire direction".into()),
    };
    let value = input.get("value").cloned().ok_or("missing wire value")?;
    let original = value.clone();
    let mut normalized = if let Some(name) = input["type"].as_str() {
        walk_named(name, value, direction)?
    } else {
        walk_ref(&host_ref(&input["ref"])?, value, direction)?
    };
    if direction == Direction::Encode {
        for path in input["recorded_nulls"].as_array().into_iter().flatten() {
            let Some(parts) = path.as_array() else {
                continue;
            };
            let Some((last, parent)) = parts.split_last() else {
                continue;
            };
            let Some(key) = last.as_str() else { continue };
            let escape = |s: &str| s.replace('~', "~0").replace('/', "~1");
            let pointer = parent
                .iter()
                .filter_map(Value::as_str)
                .map(|s| format!("/{}", escape(s)))
                .collect::<String>();
            let full = format!("{pointer}/{}", escape(key));
            if original.pointer(&full).is_some_and(Value::is_null) {
                if let Some(object) = normalized
                    .pointer_mut(&pointer)
                    .and_then(Value::as_object_mut)
                {
                    object.entry(key).or_insert(Value::Null);
                }
            }
        }
    }
    Ok(normalized)
}

// The TypeScript binding uses the compact references published in its type declarations.
fn host_ref(reference: &Value) -> Result<Value, String> {
    if reference == 0 {
        return Ok(json!({"k": "json"}));
    }
    if let Some(kind) = reference.as_str() {
        let kind = match kind {
            "s" => "string",
            "i" => "integer",
            "n" => "number",
            "b" => "boolean",
            "y" => "bytes",
            "e" => "string",
            _ => return Err("unknown scalar reference".into()),
        };
        return Ok(json!({"k": kind}));
    }
    let parts = reference.as_array().ok_or("invalid wire reference")?;
    let kind = parts
        .first()
        .and_then(Value::as_str)
        .ok_or("missing reference kind")?;
    let of = parts.get(1).ok_or("missing reference target")?;
    match kind {
        "s" | "u" => Ok(json!({"k": "type", "name": of})),
        "l" | "m" => {
            Ok(json!({"k": if kind == "l" { "list" } else { "map" }, "of": host_ref(of)?}))
        }
        _ => Err("unknown reference kind".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::normalize;
    use serde_json::json;

    #[test]
    fn request_omits_only_declared_unset_members() {
        let result = normalize(json!({"direction":"encode", "type":"AgentRunRequest",
            "value":{"model":"", "instructions":null, "unknown":{"a":null}}}))
        .unwrap();
        assert_eq!(result, json!({"unknown":{"a":null}}));
    }

    #[test]
    fn response_validates_nested_fields_and_keeps_open_members() {
        let input = json!({"direction":"decode", "type":"TextPart",
            "value":{"type":"text", "text":7}});
        assert!(normalize(input).is_err());
        let input = json!({"direction":"decode", "type":"AgentRunResponse",
            "value":{"content":"hello", "future":{"x":null}}});
        let result = normalize(input).unwrap();
        assert_eq!(result["content"], "hello");
        assert_eq!(result["future"], json!({"x":null}));
    }

    #[test]
    fn partition_rejects_null_and_preserves_unknown_nulls() {
        assert!(normalize(json!({"direction":"partition", "value":null, "known":[]})).is_err());
        let result =
            normalize(json!({"direction":"partition", "value":{"a":1,"b":null}, "known":["a"]}))
                .unwrap();
        assert_eq!(result, json!({"b":null}));
    }

    #[test]
    fn recorded_nulls_are_restored_without_sending_unset_values() {
        let input = json!({"direction":"encode", "type":"AgentRunRequest",
            "value":{"instructions":null,"model":null}, "recorded_nulls":[["instructions"]]});
        assert_eq!(normalize(input).unwrap(), json!({"instructions":null}));
    }

    #[test]
    fn union_selects_the_rust_variant() {
        let input = json!({"direction":"decode", "type":"ContentPart",
            "value":{"type":"text", "text":7}});
        assert!(normalize(input).is_err());
        let input = json!({"direction":"decode", "type":"ContentPart",
            "value":{"type":"text", "text":"hello"}});
        assert!(normalize(input).is_ok());
    }
}
