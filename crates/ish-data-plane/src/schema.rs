//! Shared JSON Schema transformations used by language bindings.

use crate::tool_backend::{takes_a_secret, takes_text};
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

/// The keywords whose members are named by the schema's author (parameter and definition names).
const NAMED_SCHEMA_MAPS: [&str; 7] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependentRequired",
    "dependencies",
];

/// The keywords whose value is data, not a schema.
const DATA_KEYWORDS: [&str; 4] = ["default", "enum", "const", "examples"];

/// Remove non-essential schema metadata before sending a tool definition.
///
/// Recurses through subschemas, removes titles and `$schema`, omits empty descriptions, and omits
/// `additionalProperties: false`. Names are not keywords: a parameter or definition called `title` or `description` is
/// kept, and the values of `default`, `enum`, `const` and `examples` are left as they are.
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
                .map(|(key, value)| (key.clone(), minify_member(key, value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(minify_json_schema).collect()),
        _ => schema.clone(),
    }
}

fn minify_member(keyword: &str, value: &Value) -> Value {
    if DATA_KEYWORDS.contains(&keyword) {
        return value.clone();
    }
    match value {
        Value::Object(named) if NAMED_SCHEMA_MAPS.contains(&keyword) => Value::Object(
            named
                .iter()
                .map(|(name, schema)| (name.clone(), minify_json_schema(schema)))
                .collect(),
        ),
        _ => minify_json_schema(value),
    }
}

/// The JSON types a tool-parameter short form may name.
pub const SHORT_FORM_TYPES: [&str; 6] =
    ["string", "integer", "number", "boolean", "array", "object"];

/// The JSON Schema of a tool-parameter short form: `"city: string, days: integer?"`.
///
/// Each comma-separated member is `name: type`; the type is one of [`SHORT_FORM_TYPES`], and a trailing `?` makes the parameter
/// optional (every other parameter is required, in declaration order). An empty text is a tool without parameters. The result is
/// `{"type": "object", "properties": {...}, "required": [...]}` (`required` only when a parameter is required). A malformed member,
/// an unknown type name or a repeated parameter name is an error that names it.
pub fn parameters_from_short_form(text: &str) -> Result<Value, String> {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    if !text.trim().is_empty() {
        for member in text.split(',') {
            let member = member.trim();
            let (name, kind) = member.split_once(':').ok_or_else(|| {
                format!("tool parameter '{member}' must be written 'name: type' (for example \"city: string, days: integer?\")")
            })?;
            let (name, kind) = (name.trim(), kind.trim());
            let mut characters = name.chars();
            let valid_name = characters
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && characters.all(|next| next.is_ascii_alphanumeric() || next == '_');
            if !valid_name {
                return Err(format!(
                    "tool parameter name '{name}' must start with a letter or underscore and use letters, digits and underscores"
                ));
            }
            let (kind, optional) = match kind.strip_suffix('?') {
                Some(kind) => (kind.trim_end(), true),
                None => (kind, false),
            };
            if !SHORT_FORM_TYPES.contains(&kind) {
                return Err(format!(
                    "unknown type '{kind}' for tool parameter '{name}': use one of {}",
                    SHORT_FORM_TYPES.join(", ")
                ));
            }
            if properties
                .insert(name.to_string(), serde_json::json!({ "type": kind }))
                .is_some()
            {
                return Err(format!("tool parameter '{name}' is declared twice"));
            }
            if !optional {
                required.push(Value::String(name.to_string()));
            }
        }
    }
    let mut schema = serde_json::Map::new();
    schema.insert("type".into(), Value::String("object".into()));
    schema.insert("properties".into(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".into(), Value::Array(required));
    }
    Ok(Value::Object(schema))
}

/// The name, description and parameters schema of a host function tool, from the facts a host
/// SDK reads off its function (name, docstring and parameters) and the values the caller gave
/// explicitly, which always win.
///
/// `args`: `{name?, description?, parameters_schema?, entity_type?, function?}` where `function` is
/// `{name?, doc?, parameters?: [{name, kind?, annotation?, has_default?, default?, default_repr?}]}` (null:
/// there is no function, and only the explicit values are returned; `parameters` null: the
/// signature could not be read, so the schema has no properties). An annotation is a type
/// descriptor: `{type: "str"|"int"|"float"|"bool"|"Any"|"list"|"dict"|...}`,
/// `{origin: "Union"|"UnionType"|"list"|"List"|"Sequence"|"dict"|"Dict"|"Mapping"|..., args: [descriptor]}`
/// or `{origin: "Literal", values: [json]}`; null is unannotated (a string).
///
/// A parameter `kind` is language-neutral: `positional` (passed by position or by name; the
/// default when absent), `named` (by name only) or `variadic` (collects the rest). Any other kind is
/// refused. A default the host cannot write as JSON is reported as `default_repr` (its text) and
/// becomes the property's `default` string.
///
/// Rules: the name defaults to the function name, else `primitive`; the description to the
/// docstring, else `<entity_type>: <name>`; `self`, `cls` and `variadic` parameters
/// are skipped; a parameter that takes text is marked `x-ish-secret-input` when its name says that it
/// takes a secret, by the rule of argument paths (`api_key`, `password`, `ssh_key`, `auth_header`; not
/// `page_token` or `sort_key`, and not a boolean, number or list); one without a default is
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
        let kind = match parameter.get("kind") {
            None | Some(Value::Null) => "positional",
            Some(Value::String(kind)) => kind.as_str(),
            Some(_) => "",
        };
        if !matches!(kind, "positional" | "named" | "variadic") {
            return Err(format!(
                "parameter '{name}' kind must be positional, named or variadic"
            ));
        }
        if matches!(name, "self" | "cls") || kind == "variadic" {
            continue;
        }
        let annotation = parameter.get("annotation");
        let mut schema = annotation_schema(annotation);
        // A parameter nobody typed is text in the schema, though it may well be a flag.
        let typed = annotation.is_some_and(|annotation| {
            !annotation.is_null() && annotation.get("type").and_then(Value::as_str) != Some("Any")
        });
        if takes_text(&Value::Object(schema.clone())) != Some(false) && takes_a_secret(name, typed)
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
            _ => {
                if let Some(text) = parameter.get("default_repr").and_then(Value::as_str) {
                    schema.insert("default".to_string(), Value::String(text.to_string()));
                }
            }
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
        (Some("int" | "integer"), _) => typed("integer"),
        (Some("float" | "number"), _) => typed("number"),
        (Some("bool" | "boolean"), _) => typed("boolean"),
        (Some("null"), _) => typed("null"),
        (Some("list" | "List" | "array"), _) => {
            let mut schema = typed("array");
            schema.insert("items".to_string(), Value::Object(typed("string")));
            schema
        }
        (Some("dict" | "Dict" | "object"), _) => typed("object"),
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
            let is_none = |arg: &Value| {
                matches!(
                    arg.get("type").and_then(Value::as_str),
                    Some("NoneType" | "null")
                )
            };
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
    use super::{minify_json_schema, parameters_from_short_form, schema_from_signature};
    use serde_json::{json, Value};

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
            "default": {"title": "A value", "description": ""}
        });
        assert_eq!(
            minify_json_schema(&schema),
            json!({
                "properties": {"nested": {"anyOf": [{"type":"string"}, {"type":"null"}]}},
                "default": {"title": "A value", "description": ""}
            })
        );
    }

    #[test]
    fn minify_keeps_parameter_names_and_data_that_spell_keywords() {
        let data =
            json!({"title": "T", "$schema": "s", "description": "", "additionalProperties": false});
        let named = json!({
            "title": {"type": "string", "title": "Title"},
            "$schema": {"type": "string"},
            "description": {},
            "additionalProperties": false,
            "default": {"type": "object", "title": "D"}
        });
        let schema = json!({
            "type": "object",
            "properties": named,
            "patternProperties": {"title": {"title": "x"}},
            "$defs": {"title": {"title": "x"}},
            "definitions": {"description": {"description": ""}},
            "dependentRequired": {"title": ["description"]},
            "required": ["title", "description"],
            "default": data,
            "const": data,
            "enum": [data],
            "examples": [data]
        });
        assert_eq!(
            minify_json_schema(&schema),
            json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "$schema": {"type": "string"},
                    "description": {},
                    "additionalProperties": false,
                    "default": {"type": "object"}
                },
                "patternProperties": {"title": {}},
                "$defs": {"title": {}},
                "definitions": {"description": {}},
                "dependentRequired": {"title": ["description"]},
                "required": ["title", "description"],
                "default": data,
                "const": data,
                "enum": [data],
                "examples": [data]
            })
        );
    }

    #[test]
    fn schema_from_signature_applies_the_function_tool_rules() {
        use serde_json::json;
        let facts = json!({"function": {
        "name": "get_weather", "doc": "Get weather for a city.",
        "parameters": [
            {"name": "self", "kind": "positional", "annotation": null, "has_default": false},
            {"name": "city", "kind": "positional", "annotation": {"type": "str"}, "has_default": false},
            {"name": "days", "kind": "positional", "annotation": {"type": "int"}, "has_default": true, "default": 3},
            {"name": "units", "kind": "named", "annotation": {"origin": "Literal", "values": ["c", "f"]}, "has_default": true, "default": "c"},
            {"name": "api_key", "kind": "positional", "annotation": {"origin": "Union", "args": [{"type": "str"}, {"type": "NoneType"}]}, "has_default": true, "default": null},
            {"name": "tags", "kind": "positional", "annotation": {"origin": "list", "args": [{"type": "float"}]}, "has_default": false},
            {"name": "either", "kind": "positional", "annotation": {"origin": "UnionType", "args": [{"type": "int"}, {"type": "bool"}]}, "has_default": false},
            {"name": "kwargs", "kind": "variadic", "annotation": null, "has_default": false}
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

    #[test]
    fn what_a_parameter_name_ends_in_marks_it_a_secret_input() {
        let names = [
            ("api_key", true),
            ("apiKey", true),
            ("access_token", true),
            ("api_keys", true),
            ("accessToken", true),
            ("client_secret", true),
            ("passwd", true),
            ("keywords", false),
            ("author", false),
            ("tokens", false),
            ("monkey", false),
            ("max_tokens", false),
            ("token_count", false),
            ("max_token", false),
            ("page_token", false),
            ("sort_key", false),
            ("idempotency_key", false),
            ("primary_key", false),
        ];
        let parameters: Vec<Value> = names
            .iter()
            .map(|(name, _)| json!({"name": name}))
            .collect();
        let schema =
            schema_from_signature(&json!({"function": {"name": "f", "parameters": parameters}}))
                .unwrap();
        for (name, secret) in names {
            let property = &schema["parameters_schema"]["properties"][name];
            assert_eq!(property["type"], "string", "{name}");
            assert_eq!(
                property.get("x-ish-secret-input"),
                secret.then_some(&json!(true)),
                "{name}"
            );
        }
    }

    #[test]
    fn parameter_kinds_are_language_neutral_and_refused_when_unknown() {
        let schema = |kind: Value| {
            schema_from_signature(&json!({"function": {"name": "f", "parameters": [
                {"name": "a", "kind": kind, "annotation": {"type": "integer"}, "has_default": false}
            ]}}))
        };
        for accepted in [json!("positional"), json!("named"), Value::Null] {
            let schema = schema(accepted).unwrap();
            assert_eq!(schema["parameters_schema"]["required"], json!(["a"]));
            assert_eq!(
                schema["parameters_schema"]["properties"]["a"],
                json!({"type": "integer"})
            );
        }
        let variadic = schema(json!("variadic")).unwrap();
        assert_eq!(
            variadic["parameters_schema"],
            json!({"type": "object", "properties": {}})
        );
        // The old language-specific names and any other text are refused.
        for refused in [
            json!("VAR_KEYWORD"),
            json!("KEYWORD_ONLY"),
            json!(""),
            json!(3),
        ] {
            let error = schema(refused).unwrap_err();
            assert!(
                error.contains("parameter 'a' kind must be positional, named or variadic"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_default_the_host_cannot_write_as_json_is_its_text() {
        let schema = schema_from_signature(&json!({"function": {"name": "f", "parameters": [
            {"name": "opts", "kind": "named", "has_default": true, "default_repr": "<Options>"},
            {"name": "count", "has_default": true, "default": 2, "default_repr": "ignored"},
            {"name": "empty", "has_default": true}
        ]}}))
        .unwrap();
        let properties = &schema["parameters_schema"]["properties"];
        assert_eq!(properties["opts"]["default"], "<Options>");
        assert_eq!(properties["count"]["default"], 2);
        assert!(properties["empty"].get("default").is_none());
        assert!(schema["parameters_schema"].get("required").is_none());
    }

    #[test]
    fn neutral_annotation_names_map_like_the_python_ones() {
        let schema = schema_from_signature(&json!({"function": {"name": "f", "parameters": [
            {"name": "a", "annotation": {"type": "integer"}, "has_default": false},
            {"name": "b", "annotation": {"type": "number"}, "has_default": false},
            {"name": "c", "annotation": {"type": "boolean"}, "has_default": false},
            {"name": "d", "annotation": {"type": "array"}, "has_default": false},
            {"name": "e", "annotation": {"type": "object"}, "has_default": false},
            {"name": "g", "annotation": {"origin": "Union", "args": [{"type": "string"}, {"type": "null"}]}, "has_default": false}
        ]}}))
        .unwrap();
        let properties = &schema["parameters_schema"]["properties"];
        assert_eq!(properties["a"]["type"], "integer");
        assert_eq!(properties["b"]["type"], "number");
        assert_eq!(properties["c"]["type"], "boolean");
        assert_eq!(properties["d"]["type"], "array");
        assert_eq!(properties["e"]["type"], "object");
        assert_eq!(
            properties["g"],
            json!({"anyOf": [{"type": "string"}, {"type": "null"}]})
        );
    }
    #[test]
    fn the_short_form_expands_to_a_json_schema() {
        assert_eq!(
            parameters_from_short_form("city: string, days: integer?").unwrap(),
            serde_json::json!({
                "type": "object",
                "properties": {"city": {"type": "string"}, "days": {"type": "integer"}},
                "required": ["city"]
            })
        );
        assert_eq!(
            parameters_from_short_form(" a : boolean ? ,b:array,c:object , d:number? ").unwrap()
                ["required"],
            serde_json::json!(["b", "c"])
        );
        // No parameters: an empty object schema without `required`.
        assert_eq!(
            parameters_from_short_form("  ").unwrap(),
            serde_json::json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn the_short_form_refuses_what_it_cannot_expand() {
        let unknown = parameters_from_short_form("city: text").unwrap_err();
        assert!(
            unknown.contains("unknown type 'text'") && unknown.contains("'city'"),
            "{unknown}"
        );
        assert!(parameters_from_short_form("city")
            .unwrap_err()
            .contains("name: type"));
        assert!(parameters_from_short_form("1x: string")
            .unwrap_err()
            .contains("must start"));
        assert!(parameters_from_short_form("a: string, a: integer")
            .unwrap_err()
            .contains("twice"));
        assert!(parameters_from_short_form("a: string,")
            .unwrap_err()
            .contains("name: type"));
    }
}
