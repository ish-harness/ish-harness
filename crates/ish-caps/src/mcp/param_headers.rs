//! Tool parameters mirrored into HTTP headers (protocol 2026-07-28, Streamable HTTP).
//!
//! A property of a tool's `inputSchema` may carry `"x-mcp-header": "<Name>"`. A client that calls
//! the tool over Streamable HTTP then sends the argument's value in the header
//! `Mcp-Param-<Name>` as well as in the body, so that what sits in front of the server can route
//! on it; the server refuses a call whose headers and body disagree.
//!
//! The rules of the specification, as implemented here:
//!
//! - The annotation is valid only on a property reached from the root of `inputSchema` through
//!   `properties` keys alone (nested object properties included). Anywhere else (under `items`,
//!   `oneOf`, `anyOf`, `allOf`, `not`, `if`/`then`/`else`, `$defs`, ...) it makes the tool
//!   definition invalid.
//! - Its value is a non-empty HTTP field-name token, unique among the annotations of the schema
//!   without regard to case.
//! - The property's type is `string`, `integer` or `boolean` (`number` is not allowed). A type
//!   given as a list of one of these and `null` counts as that type: a `null` argument sends no
//!   header, as the specification says of `null`.
//! - A tool definition that breaks a rule is left out of the tool listing.
//! - A string is sent as it is, an integer in decimal, a boolean as `true` or `false`; a value a
//!   header cannot carry as plain ASCII is sent as `=?base64?<Base64 of its UTF-8>?=`. An
//!   argument that is absent or `null` sends no header.
//!
//! Not said by the specification and decided here: an argument that is present but not of the
//! annotated type (or an integer outside ±(2^53 − 1)) fails the call before it is sent, with a
//! message that names the argument and the header. The server would refuse the call anyway (its
//! header would be missing), with less to go on.

use serde_json::Value;

const ANNOTATION: &str = "x-mcp-header";
/// The largest integer a header may carry: 2^53 − 1.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    String,
    Integer,
    Boolean,
}

/// One annotated parameter of a tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParamHeader {
    /// The property names from the root of the arguments to the parameter.
    path: Vec<String>,
    /// The header: `Mcp-Param-<Name>`.
    header: String,
    kind: Kind,
}

/// The value of an `Mcp-Name` or `Mcp-Param-*` header for `text`. Plain ASCII a header carries
/// unchanged (printable characters, no whitespace at either end) is sent as it is. Any other
/// value (non-ASCII or control characters, whitespace at an end) is sent as
/// `=?base64?<Base64 of its UTF-8>?=`, the form the specification requires; so is a plain value
/// that itself begins and ends like an encoded one, so the server cannot mistake it.
pub(crate) fn header_value(text: &str) -> String {
    use base64::Engine as _;
    const MARK: &str = "=?base64?";
    let plain = text.bytes().all(|byte| (0x20..0x7f).contains(&byte))
        && !text.starts_with(' ')
        && !text.ends_with(' ')
        && !(text.starts_with(MARK) && text.ends_with("?="));
    if plain {
        text.to_string()
    } else {
        format!(
            "{MARK}{}?=",
            base64::engine::general_purpose::STANDARD.encode(text)
        )
    }
}

/// RFC 9110 `tchar`.
fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

/// The annotated parameters of the listed tool `tool`, or why its definition is invalid.
pub(crate) fn param_headers(tool: &Value) -> Result<Vec<ParamHeader>, String> {
    let mut found = Vec::new();
    if let Some(schema) = tool.get("inputSchema") {
        walk(schema, Some(&[]), &mut found)?;
    }
    for (index, header) in found.iter().enumerate() {
        if let Some(earlier) = found[..index]
            .iter()
            .find(|earlier| earlier.header.eq_ignore_ascii_case(&header.header))
        {
            return Err(format!(
                "the parameters '{}' and '{}' both ask for the header {}",
                earlier.path.join("."),
                header.path.join("."),
                header.header
            ));
        }
    }
    Ok(found)
}

/// Collects the annotations of `schema`. `path`: the property names that lead here when every
/// step from the root was a `properties` key; none once any other keyword was passed.
fn walk(
    schema: &Value,
    path: Option<&[String]>,
    found: &mut Vec<ParamHeader>,
) -> Result<(), String> {
    let Some(object) = schema.as_object() else {
        return Ok(());
    };
    for (key, value) in object {
        match key.as_str() {
            ANNOTATION => {
                let Some(path) = path.filter(|path| !path.is_empty()) else {
                    return Err(format!(
                        "`{ANNOTATION}` is allowed only on a parameter reached through \
                         `properties` alone"
                    ));
                };
                found.push(param_header(path, value, object.get("type"))?);
            }
            // maps of a name to a schema: the names are not keywords
            "properties" => {
                for (name, child) in value.as_object().into_iter().flatten() {
                    let child_path = path.map(|path| [path, std::slice::from_ref(name)].concat());
                    walk(child, child_path.as_deref(), found)?;
                }
            }
            "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => {
                for child in value.as_object().into_iter().flatten().map(|(_, c)| c) {
                    walk(child, None, found)?;
                }
            }
            // data, not schemas
            "enum" | "const" | "default" | "examples" => {}
            _ => match value {
                Value::Object(_) => walk(value, None, found)?,
                Value::Array(items) => {
                    for item in items {
                        walk(item, None, found)?;
                    }
                }
                _ => {}
            },
        }
    }
    Ok(())
}

fn param_header(
    path: &[String],
    name: &Value,
    kind: Option<&Value>,
) -> Result<ParamHeader, String> {
    let parameter = path.join(".");
    let name = name
        .as_str()
        .filter(|name| !name.is_empty() && name.chars().all(is_token_char))
        .ok_or_else(|| {
            format!(
                "`{ANNOTATION}` of the parameter '{parameter}' is not a header name (letters, \
                 digits and !#$%&'*+-.^_`|~, at least one)"
            )
        })?;
    // the declared types; none when `type` is missing or not a name or a list of names
    let declared: Option<Vec<&str>> = match kind {
        Some(Value::String(kind)) => Some(vec![kind.as_str()]),
        Some(Value::Array(kinds)) => kinds.iter().map(Value::as_str).collect(),
        _ => None,
    };
    let own: Vec<&str> = declared
        .iter()
        .flatten()
        .copied()
        .filter(|kind| *kind != "null")
        .collect();
    let kind = match own.as_slice() {
        ["string"] => Kind::String,
        ["integer"] => Kind::Integer,
        ["boolean"] => Kind::Boolean,
        _ => {
            return Err(format!(
                "`{ANNOTATION}` is allowed only on a string, integer or boolean parameter, and \
                 '{parameter}' is not declared as one"
            ))
        }
    };
    Ok(ParamHeader {
        path: path.to_vec(),
        header: format!("Mcp-Param-{name}"),
        kind,
    })
}

/// The `Mcp-Param-*` headers of a call of a tool with `arguments`: name and encoded value, in
/// the order of `headers`. A parameter that is absent or `null` sends none.
pub(crate) fn header_values(
    headers: &[ParamHeader],
    arguments: &Value,
) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for header in headers {
        let value = header
            .path
            .iter()
            .try_fold(arguments, |at, name| at.as_object()?.get(name));
        let Some(value) = value.filter(|value| !value.is_null()) else {
            continue;
        };
        let text = match header.kind {
            Kind::String => value.as_str().map(str::to_string),
            Kind::Boolean => value.as_bool().map(|value| value.to_string()),
            Kind::Integer => integer(value).map(|value| value.to_string()),
        };
        let text = text.ok_or_else(|| {
            let wanted = match header.kind {
                Kind::String => "a string",
                Kind::Boolean => "true or false",
                Kind::Integer => "an integer between -9007199254740991 and 9007199254740991",
            };
            format!(
                "the argument '{}' is sent to the MCP server in the header {} and must be \
                 {wanted}; the call was not sent",
                header.path.join("."),
                header.header
            )
        })?;
        out.push((header.header.clone(), header_value(&text)));
    }
    Ok(out)
}

/// `value` as an integer a header may carry (a number without a fraction counts, as `42.0`).
fn integer(value: &Value) -> Option<i64> {
    let integer = match value.as_i64() {
        Some(integer) => integer,
        None => {
            let float = value.as_f64()?;
            if float.fract() != 0.0 || float.abs() > MAX_SAFE_INTEGER as f64 {
                return None;
            }
            float as i64
        }
    };
    (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER)
        .contains(&integer)
        .then_some(integer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(schema: Value) -> Value {
        json!({"name": "t", "inputSchema": schema})
    }

    /// The table of the specification's "Value Encoding" section, row by row.
    #[test]
    fn values_are_sent_plain_or_in_the_base64_form_as_the_specification_tabulates() {
        for (value, sent) in [
            ("us-west1", "us-west1"),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
            // only a value that both begins and ends like an encoded one could be taken for one
            ("=?base64?literal", "=?base64?literal"),
            ("literal?=", "literal?="),
        ] {
            assert_eq!(header_value(value), sent, "{value:?}");
        }
    }

    /// The specification's example tool, and nested object properties, which it allows.
    #[test]
    fn annotated_parameters_become_headers_of_a_call() {
        let listed = tool(json!({"type": "object", "properties": {
            "region": {"type": "string", "x-mcp-header": "Region"},
            "query": {"type": "string"},
            "limit": {"type": "integer", "x-mcp-header": "Limit"},
            "dry": {"type": ["boolean", "null"], "x-mcp-header": "Dry-Run"},
            "target": {"type": "object", "properties": {
                "tenant": {"type": "string", "x-mcp-header": "Tenant"}
            }}
        }}));
        let headers = param_headers(&listed).unwrap();
        // in the order of the header names
        let sent = |arguments: Value| {
            header_values(&headers, &arguments).map(|mut sent| {
                sent.sort();
                sent
            })
        };
        let pairs = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        assert_eq!(
            sent(
                json!({"region": "us-west1", "query": "SELECT 1", "limit": -7, "dry": false,
                        "target": {"tenant": "Zoë"}})
            ),
            Ok(pairs(&[
                ("Mcp-Param-Dry-Run", "false"),
                ("Mcp-Param-Limit", "-7"),
                ("Mcp-Param-Region", "us-west1"),
                ("Mcp-Param-Tenant", "=?base64?Wm/Dqw==?="),
            ]))
        );
        // absent and null send no header; 42.0 is the integer 42
        assert_eq!(
            sent(json!({"query": "q", "dry": null, "limit": 42.0, "target": {}})),
            Ok(pairs(&[("Mcp-Param-Limit", "42")]))
        );
        assert_eq!(sent(json!({})), Ok(vec![]));
        // a value of another type is not sent at all
        for (arguments, argument, header) in [
            (json!({"region": 5}), "region", "Mcp-Param-Region"),
            (json!({"limit": 1.5}), "limit", "Mcp-Param-Limit"),
            (
                json!({"limit": 9_007_199_254_740_992u64}),
                "limit",
                "Mcp-Param-Limit",
            ),
            (json!({"limit": "7"}), "limit", "Mcp-Param-Limit"),
            (json!({"dry": "yes"}), "dry", "Mcp-Param-Dry-Run"),
            (
                json!({"target": {"tenant": ["a"]}}),
                "target.tenant",
                "Mcp-Param-Tenant",
            ),
        ] {
            let refused = sent(arguments.clone()).unwrap_err();
            assert!(
                refused.starts_with(&format!(
                    "the argument '{argument}' is sent to the MCP server in the header {header} \
                     and must be "
                )) && refused.ends_with("; the call was not sent"),
                "{arguments}: {refused}"
            );
        }
        // a tool without annotations has no such headers
        assert_eq!(
            param_headers(&tool(
                json!({"type": "object", "properties": {"a": {"type": "string"}}})
            )),
            Ok(vec![])
        );
        assert_eq!(param_headers(&json!({"name": "bare"})), Ok(vec![]));
    }

    /// Every constraint of the specification on the annotation: one that is broken makes the
    /// tool definition invalid.
    #[test]
    fn a_tool_definition_with_an_invalid_annotation_is_invalid() {
        let string = |name: Value| json!({"type": "string", "x-mcp-header": name});
        let place =
            "`x-mcp-header` is allowed only on a parameter reached through `properties` alone";
        for (schema, reason) in [
            // the value
            (
                json!({"properties": {"a": string(json!(""))}}),
                "is not a header name",
            ),
            (
                json!({"properties": {"a": string(json!("Has Space"))}}),
                "is not a header name",
            ),
            (
                json!({"properties": {"a": string(json!("Line\r\nBreak"))}}),
                "is not a header name",
            ),
            (
                json!({"properties": {"a": string(json!("Colon:"))}}),
                "is not a header name",
            ),
            (
                json!({"properties": {"a": string(json!("Zoë"))}}),
                "is not a header name",
            ),
            (
                json!({"properties": {"a": string(json!(7))}}),
                "is not a header name",
            ),
            (
                json!({"properties": {"a": string(json!("Region")), "b": string(json!("REGION"))}}),
                "the parameters 'a' and 'b' both ask for the header Mcp-Param-REGION",
            ),
            // the type
            (
                json!({"properties": {"a": {"type": "number", "x-mcp-header": "A"}}}),
                "'a' is not declared as one",
            ),
            (
                json!({"properties": {"a": {"type": "array", "x-mcp-header": "A"}}}),
                "'a' is not declared as one",
            ),
            (
                json!({"properties": {"a": {"type": "object", "x-mcp-header": "A"}}}),
                "'a' is not declared as one",
            ),
            (
                json!({"properties": {"a": {"type": ["string", "integer"], "x-mcp-header": "A"}}}),
                "'a' is not declared as one",
            ),
            (
                json!({"properties": {"a": {"x-mcp-header": "A"}}}),
                "'a' is not declared as one",
            ),
            // the place
            (json!({"type": "object", "x-mcp-header": "Root"}), place),
            (
                json!({"properties": {"list": {"type": "array", "items": string(json!("A"))}}}),
                place,
            ),
            (
                json!({"properties": {"list": {"type": "array", "items":
                    {"type": "object", "properties": {"a": string(json!("A"))}}}}}),
                place,
            ),
            (
                json!({"properties": {"a": {"oneOf": [string(json!("A"))]}}}),
                place,
            ),
            (
                json!({"anyOf": [{"properties": {"a": string(json!("A"))}}]}),
                place,
            ),
            (
                json!({"allOf": [{"properties": {"a": string(json!("A"))}}]}),
                place,
            ),
            (
                json!({"not": {"properties": {"a": string(json!("A"))}}}),
                place,
            ),
            (
                json!({"if": {}, "then": {"properties": {"a": string(json!("A"))}}}),
                place,
            ),
            (
                json!({"if": {}, "else": {"properties": {"a": string(json!("A"))}}}),
                place,
            ),
            (
                json!({"$defs": {"shared": string(json!("A"))},
                       "properties": {"a": {"$ref": "#/$defs/shared"}}}),
                place,
            ),
            (json!({"additionalProperties": string(json!("A"))}), place),
        ] {
            let refused = param_headers(&tool(schema.clone())).unwrap_err();
            assert!(refused.contains(reason), "{schema}: {refused}");
        }
        // a parameter that is merely called `x-mcp-header`, and the word inside data, are fine
        assert_eq!(
            param_headers(&tool(json!({"properties": {
                "x-mcp-header": {"type": "string"},
                "a": {"type": "object", "default": {"x-mcp-header": "data"},
                      "examples": [{"x-mcp-header": 1}], "enum": [{"x-mcp-header": 2}]}
            }}))),
            Ok(vec![])
        );
    }
}
