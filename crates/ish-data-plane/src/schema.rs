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

/// Parameter names that mark a tool argument as a secret input (`x-ish-secret-input`).
const SECRET_PARAMETER_MARKERS: &[&str] =
    &["token", "secret", "key", "password", "auth", "credential"];

/// The name, description and parameters schema of a host function tool, from the facts a host
/// SDK reads off its function (name, docstring and parameters) and the values the caller gave
/// explicitly, which always win.
///
/// `args`: `{name?, description?, parameters_schema?, entity_type?, function?}` where `function` is
/// `{name?, doc?, parameters?: [{name, kind?, annotation?, has_default?, default?}]}` (null:
/// there is no function, and only the explicit values are returned; `parameters` null: the
/// signature could not be read, so the schema has no properties). An annotation is a type
/// descriptor: `{type: "str"|"int"|"float"|"bool"|"Any"|"list"|"dict"|...}`,
/// `{origin: "Union"|"UnionType"|"list"|"List"|"Sequence"|"dict"|"Dict"|"Mapping"|..., args: [descriptor]}`
/// or `{origin: "Literal", values: [json]}`; null is unannotated (a string).
///
/// Rules: the name defaults to the function name, else `primitive`; the description to the
/// docstring, else `<entity_type>: <name>`; `self`, `cls` and variadic parameters
/// (`VAR_POSITIONAL`, `VAR_KEYWORD`) are skipped; a parameter whose name contains token, secret,
/// key, password, auth or credential is marked `x-ish-secret-input`; one without a default is
/// required; a non-null default is the property's `default`; `required` is omitted when empty.
pub fn schema_from_signature(args: &Value) -> Result<Value, String> {
    let explicit = |name: &str| args.get(name).filter(|value| !value.is_null()).cloned();
    let function = args.get("function").filter(|value| !value.is_null());
    let Some(function) = function else {
        return Ok(serde_json::json!({
            "name": explicit("name").unwrap_or(Value::Null),
            "description": explicit("description").unwrap_or(Value::Null),
            "parameters_schema": explicit("parameters_schema").unwrap_or(Value::Null),
        }));
    };
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let name = text(args.get("name"))
        .or_else(|| text(function.get("name")))
        .unwrap_or_else(|| "primitive".to_string());
    let entity_type = text(args.get("entity_type")).unwrap_or_else(|| "tool".to_string());
    let description = text(args.get("description"))
        .or_else(|| text(function.get("doc")))
        .unwrap_or_else(|| format!("{entity_type}: {name}"));
    let parameters_schema = match explicit("parameters_schema") {
        Some(schema) => schema,
        None => signature_schema(function.get("parameters"))?,
    };
    Ok(serde_json::json!({
        "name": name,
        "description": description,
        "parameters_schema": parameters_schema,
    }))
}

fn signature_schema(parameters: Option<&Value>) -> Result<Value, String> {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    let parameters = match parameters {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(items)) => items.as_slice(),
        Some(_) => return Err("function.parameters must be an array or null".to_string()),
    };
    for parameter in parameters {
        let name = parameter
            .get("name")
            .and_then(Value::as_str)
            .ok_or("every function parameter needs a name")?;
        let kind = parameter.get("kind").and_then(Value::as_str).unwrap_or("");
        if matches!(name, "self" | "cls") || matches!(kind, "VAR_POSITIONAL" | "VAR_KEYWORD") {
            continue;
        }
        let mut schema = annotation_schema(parameter.get("annotation"));
        let lower = name.to_lowercase();
        if SECRET_PARAMETER_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
        {
            schema.insert("x-ish-secret-input".to_string(), Value::Bool(true));
        }
        let has_default = parameter
            .get("has_default")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match parameter.get("default") {
            _ if !has_default => required.push(Value::String(name.to_string())),
            Some(default) if !default.is_null() => {
                schema.insert("default".to_string(), default.clone());
            }
            _ => {}
        }
        properties.insert(name.to_string(), Value::Object(schema));
    }
    let mut schema = serde_json::Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("properties".to_string(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".to_string(), Value::Array(required));
    }
    Ok(Value::Object(schema))
}

fn typed(name: &str) -> serde_json::Map<String, Value> {
    let mut schema = serde_json::Map::new();
    schema.insert("type".to_string(), Value::String(name.to_string()));
    schema
}

/// JSON Schema of one parameter annotation (see `schema_from_signature`); anything unknown is a string.
fn annotation_schema(annotation: Option<&Value>) -> serde_json::Map<String, Value> {
    let Some(annotation) = annotation.filter(|value| !value.is_null()) else {
        return typed("string");
    };
    let args: &[Value] = annotation
        .get("args")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    match (
        annotation.get("type").and_then(Value::as_str),
        annotation.get("origin").and_then(Value::as_str),
    ) {
        (Some("int"), _) => typed("integer"),
        (Some("float"), _) => typed("number"),
        (Some("bool"), _) => typed("boolean"),
        (Some("list" | "List"), _) => {
            let mut schema = typed("array");
            schema.insert("items".to_string(), Value::Object(typed("string")));
            schema
        }
        (Some("dict" | "Dict"), _) => typed("object"),
        (_, Some("Literal")) => {
            let values = annotation
                .get("values")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut schema = match values.first() {
                Some(Value::Bool(_)) => typed("boolean"),
                Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
                    typed("integer")
                }
                Some(Value::Number(_)) => typed("number"),
                _ => typed("string"),
            };
            if !values.is_empty() {
                schema.insert("enum".to_string(), Value::Array(values));
            }
            schema
        }
        (_, Some("Union" | "UnionType" | "Optional")) => {
            let is_none = |arg: &Value| arg.get("type").and_then(Value::as_str) == Some("NoneType");
            let mut variants: Vec<Value> = args
                .iter()
                .filter(|arg| !is_none(arg))
                .map(|arg| Value::Object(annotation_schema(Some(arg))))
                .collect();
            if args.iter().any(is_none) {
                variants.push(Value::Object(typed("null")));
            }
            match variants.len() {
                1 => match variants.pop() {
                    Some(Value::Object(schema)) => schema,
                    _ => typed("string"),
                },
                _ => {
                    let mut schema = serde_json::Map::new();
                    schema.insert("anyOf".to_string(), Value::Array(variants));
                    schema
                }
            }
        }
        (_, Some("list" | "List" | "Sequence" | "MutableSequence")) => {
            let mut schema = typed("array");
            schema.insert(
                "items".to_string(),
                Value::Object(annotation_schema(args.first())),
            );
            schema
        }
        (_, Some("dict" | "Dict" | "Mapping" | "MutableMapping")) => typed("object"),
        _ => typed("string"),
    }
}

#[cfg(test)]
mod tests {
    use super::{minify_json_schema, schema_from_signature};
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

    #[test]
    fn schema_from_signature_applies_the_function_tool_rules() {
        use serde_json::json;
        let facts = json!({"function": {
        "name": "get_weather", "doc": "Get weather for a city.",
        "parameters": [
            {"name": "self", "kind": "POSITIONAL_OR_KEYWORD", "annotation": null, "has_default": false},
            {"name": "city", "kind": "POSITIONAL_OR_KEYWORD", "annotation": {"type": "str"}, "has_default": false},
            {"name": "days", "kind": "POSITIONAL_OR_KEYWORD", "annotation": {"type": "int"}, "has_default": true, "default": 3},
            {"name": "units", "kind": "KEYWORD_ONLY", "annotation": {"origin": "Literal", "values": ["c", "f"]}, "has_default": true, "default": "c"},
            {"name": "api_key", "kind": "POSITIONAL_OR_KEYWORD", "annotation": {"origin": "Union", "args": [{"type": "str"}, {"type": "NoneType"}]}, "has_default": true, "default": null},
            {"name": "tags", "kind": "POSITIONAL_OR_KEYWORD", "annotation": {"origin": "list", "args": [{"type": "float"}]}, "has_default": false},
            {"name": "either", "kind": "POSITIONAL_OR_KEYWORD", "annotation": {"origin": "UnionType", "args": [{"type": "int"}, {"type": "bool"}]}, "has_default": false},
            {"name": "kwargs", "kind": "VAR_KEYWORD", "annotation": null, "has_default": false}
        ]}});
        let out = schema_from_signature(&facts).unwrap();
        assert_eq!(out["name"], "get_weather");
        assert_eq!(out["description"], "Get weather for a city.");
        assert_eq!(
            out["parameters_schema"],
            json!({"type": "object", "properties": {
                "city": {"type": "string"},
                "days": {"type": "integer", "default": 3},
                "units": {"type": "string", "enum": ["c", "f"], "default": "c"},
                "api_key": {"anyOf": [{"type": "string"}, {"type": "null"}], "x-ish-secret-input": true},
                "tags": {"type": "array", "items": {"type": "number"}},
                "either": {"anyOf": [{"type": "integer"}, {"type": "boolean"}]}
            }, "required": ["city", "tags", "either"]})
        );
        let explicit = schema_from_signature(&json!({
            "name": "weather", "description": "d", "parameters_schema": {"type": "object"},
            "function": facts["function"].clone(),
        }))
        .unwrap();
        assert_eq!(
            explicit,
            json!({"name": "weather", "description": "d", "parameters_schema": {"type": "object"}})
        );
        let bare = schema_from_signature(&json!({"entity_type": "workflow", "function": {"name": "f", "doc": null, "parameters": null}})).unwrap();
        assert_eq!(
            bare,
            json!({"name": "f", "description": "workflow: f", "parameters_schema": {"type": "object", "properties": {}}})
        );
        let none = schema_from_signature(&json!({"name": "n"})).unwrap();
        assert_eq!(
            none,
            json!({"name": "n", "description": null, "parameters_schema": null})
        );
        let optional = schema_from_signature(&json!({"function": {"name": "g", "parameters": [
            {"name": "x", "annotation": {"origin": "Union", "args": [{"type": "int"}, {"type": "NoneType"}]}, "has_default": true, "default": null}
        ]}}))
        .unwrap();
        assert_eq!(
            optional["parameters_schema"],
            json!({"type": "object", "properties": {"x": {"anyOf": [{"type": "integer"}, {"type": "null"}]}}})
        );
    }
}
