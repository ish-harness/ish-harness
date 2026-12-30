//! The arguments of a model's tool call: the spellings accepted for a parameter, and the one rule
//! for a parameter the tool does not declare.
//!
//! ish's own tools are reached two ways, by calling the tool and by running the operation behind it.
//! Both go through [`own_tool_arguments`], so one call gets one answer.

use serde_json::{Map, Value};

pub const PATH_NAMES: &[&str] = &[
    "path",
    "file_path",
    "filePath",
    "filepath",
    "file",
    "filename",
    "file_name",
];
pub const COMMAND_NAMES: &[&str] = &["command", "cmd"];
pub const CWD_NAMES: &[&str] = &[
    "cwd",
    "workdir",
    "working_directory",
    "workingDirectory",
    "work_dir",
];
pub const TIMEOUT_NAMES: &[&str] = &[
    "timeout",
    "timeout_seconds",
    "timeout_secs",
    "timeoutSeconds",
];
pub const OLD_NAMES: &[&str] = &[
    "old_string",
    "old_str",
    "oldString",
    "oldStr",
    "old_text",
    "oldText",
];
pub const NEW_NAMES: &[&str] = &[
    "new_string",
    "new_str",
    "newString",
    "newStr",
    "new_text",
    "newText",
];
pub const CONTENT_NAMES: &[&str] = &["content", "contents", "text", "file_text"];
pub const PATTERN_NAMES: &[&str] = &["pattern", "query", "regex"];
pub const BYTE_OFFSET_NAMES: &[&str] = &["byte_offset", "byteOffset"];
pub const EDITS_NAMES: &[&str] = &["edits", "changes", "replacements"];
pub const CODE_NAMES: &[&str] = &["code", "expression", "expr"];

/// Every spelling of a parameter ish's own tools accept, one group per parameter.
pub const OWN_SPELLINGS: &[&[&str]] = &[
    PATH_NAMES,
    COMMAND_NAMES,
    CWD_NAMES,
    TIMEOUT_NAMES,
    OLD_NAMES,
    NEW_NAMES,
    CONTENT_NAMES,
    PATTERN_NAMES,
    BYTE_OFFSET_NAMES,
    EDITS_NAMES,
    CODE_NAMES,
];

/// The spellings accepted for a host's or an MCP server's tool: only those that mean the same
/// everywhere, because `text` or `query` may be a mistake there and not another name.
pub const COMMON_SPELLINGS: &[&[&str]] = &[
    &["path", "file_path", "filePath"],
    &["command", "cmd"],
    &["old_string", "old_str"],
    &["new_string", "new_str"],
    &["content", "contents"],
    &["cwd", "workdir"],
];

/// `properties` of a JSON-schema object, in declaration order.
pub fn schema_properties(schema: &Value) -> Vec<(String, Value)> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

pub fn required(schema: &Value) -> Vec<String> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

pub fn type_label(prop: &Value) -> String {
    match prop.get("type") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(ts)) => ts
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|"),
        _ => "any".into(),
    }
}

/// Every parameter of a tool, one per line, for an error message.
pub fn describe_parameters(schema: &Value) -> String {
    let req = required(schema);
    let props = schema_properties(schema);
    if props.is_empty() {
        return "(no parameters)".into();
    }
    props
        .iter()
        .map(|(name, prop)| {
            let mut line = format!(
                "- {name} ({}{})",
                type_label(prop),
                if req.contains(name) { ", required" } else { "" }
            );
            if let Some(d) = prop.get("description").and_then(Value::as_str) {
                line.push_str(": ");
                line.push_str(d);
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Rewrite accepted argument-name variants to the schema's own names.
///
/// * the names of one group of `spellings` ([`OWN_SPELLINGS`] or [`COMMON_SPELLINGS`]); a second
///   spelling with the same value is dropped, one with another value stays;
/// * on a tool with an `edits` array parameter, a flat
///   `{path, old_string, new_string}` is one edit;
/// * on ish's own shell tool (with [`OWN_SPELLINGS`]), one with a `command` parameter and no name for
///   a folder ([`CWD_NAMES`]), a `cwd` or `workdir` runs the command in that folder. A host's or an
///   MCP server's command is never rewritten.
pub fn normalize_arguments(schema: &Value, arguments: Value, spellings: &[&[&str]]) -> Value {
    let Value::Object(mut args) = arguments else {
        return arguments;
    };
    let props: Vec<String> = schema_properties(schema)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    if props.is_empty() {
        return Value::Object(args);
    }
    for group in spellings {
        let canonical = group.iter().find(|name| props.iter().any(|p| p == *name));
        let Some(canonical) = canonical else { continue };
        for alias in group.iter().filter(|a| *a != canonical) {
            // an alias only stands in for a name the schema does not itself declare
            if props.iter().any(|p| p == alias) {
                continue;
            }
            match (args.get(*alias), args.get(*canonical)) {
                (Some(_), None) => {
                    if let Some(value) = args.remove(*alias) {
                        args.insert((*canonical).to_string(), value);
                    }
                }
                (Some(value), Some(kept)) if value == kept => {
                    args.remove(*alias);
                }
                _ => {}
            }
        }
    }
    // The subagent `task` tool: models send subagent_type/description for subagent_name/prompt.
    if props.iter().any(|p| p == "subagent_name") {
        for (canonical, aliases) in [
            ("subagent_name", &["subagent_type", "subagent"][..]),
            ("prompt", &["description", "task"][..]),
        ] {
            if args.contains_key(canonical) || !props.iter().any(|p| p == canonical) {
                continue;
            }
            for alias in aliases {
                if let Some(value) = args.remove(*alias) {
                    args.insert(canonical.to_string(), value);
                    break;
                }
            }
        }
    }
    // Flat edit: {path, old_string, new_string} is one edit.
    if props.iter().any(|p| p == "edits") && !args.contains_key("edits") {
        let take = |args: &mut Map<String, Value>, names: &[&str]| {
            names.iter().find_map(|n| args.remove(*n))
        };
        let old = take(&mut args, OLD_NAMES);
        let new = take(&mut args, NEW_NAMES);
        if old.is_some() || new.is_some() {
            let mut edit = Map::new();
            if let Some(v) = old {
                edit.insert("old_string".into(), v);
            }
            if let Some(v) = new {
                edit.insert("new_string".into(), v);
            }
            args.insert("edits".into(), Value::Array(vec![Value::Object(edit)]));
        }
    }
    // cwd/workdir on a shell tool of ish that does not declare it.
    if spellings.contains(&CWD_NAMES)
        && props.iter().any(|p| p == "command")
        && !props.iter().any(|p| CWD_NAMES.contains(&p.as_str()))
    {
        let dir = CWD_NAMES
            .iter()
            .find_map(|name| args.remove(*name))
            .and_then(|v| v.as_str().map(str::to_string));
        if let (Some(dir), Some(Value::String(cmd))) = (dir, args.get("command").cloned()) {
            args.insert(
                "command".into(),
                Value::String(format!("cd {} && {{ {cmd}\n}}", shell_quote(&dir))),
            );
        }
    }
    Value::Object(args)
}

/// The arguments of one tool call as an object, `None` when the call carries something else: a
/// tool is then not run, since it would run with arguments the model did not send. No value, and an
/// empty string (which providers send for a call without arguments), are no arguments.
pub fn argument_object(arguments: &Value) -> Option<Map<String, Value>> {
    match arguments {
        Value::Object(members) => Some(members.clone()),
        Value::Null => Some(Map::new()),
        Value::String(text) if text.trim().is_empty() => Some(Map::new()),
        _ => None,
    }
}

/// The arguments of a call to one of ish's own tools under the names its `schema` declares, or the
/// refusal the model reads. A name the schema does not declare is refused: the operation behind a
/// tool also reads host settings, which come only from the host.
pub fn own_tool_arguments(tool: &str, schema: &Value, arguments: Value) -> Result<Value, String> {
    let arguments = normalize_arguments(schema, arguments, OWN_SPELLINGS);
    let undeclared: Vec<String> = arguments
        .as_object()
        .into_iter()
        .flat_map(Map::keys)
        .filter(|name| !declares(schema, schema, name, 0))
        .map(|name| format!("'{name}'"))
        .collect();
    if undeclared.is_empty() {
        return Ok(arguments);
    }
    Err(format!(
        "Invalid arguments for '{tool}': unknown parameter{} {}; send only this tool's parameters.\nParameters:\n{}",
        if undeclared.len() == 1 { "" } else { "s" },
        undeclared.join(", "),
        describe_parameters(schema)
    ))
}

/// Whether `schema` (a part of `root`) declares the parameter `name`: in `properties` or
/// `patternProperties`, by an `additionalProperties` that is written out and not `false`, or in a
/// part it takes in by `$ref`, `allOf`, `anyOf` or `oneOf`.
fn declares(root: &Value, schema: &Value, name: &str, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    let has = |key: &str| schema.get(key).and_then(Value::as_object);
    has("properties").is_some_and(|properties| properties.contains_key(name))
        || has("patternProperties").is_some_and(|patterns| {
            patterns
                .keys()
                .any(|pattern| regex::Regex::new(pattern).is_ok_and(|re| re.is_match(name)))
        })
        || matches!(
            schema.get("additionalProperties"),
            Some(Value::Bool(true) | Value::Object(_))
        )
        || schema
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|at| root.pointer(at.strip_prefix('#')?))
            .is_some_and(|part| declares(root, part, name, depth + 1))
        || ["allOf", "anyOf", "oneOf"].iter().any(|key| {
            schema
                .get(*key)
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|part| declares(root, part, name, depth + 1))
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_name_the_schema_does_not_declare_is_refused() {
        let schema = json!({"type":"object","properties":{"path":{"type":"string"}}});
        let error =
            own_tool_arguments("read", &schema, json!({"path":"a","handle":"h"})).unwrap_err();
        assert!(error.contains("unknown parameter 'handle'"), "{error}");
        assert!(error.contains("- path (string)"), "{error}");
        let none = json!({"type":"object"});
        assert!(own_tool_arguments("list", &none, json!({"x":1})).is_err());
        assert_eq!(
            own_tool_arguments("list", &none, json!({})).unwrap(),
            json!({})
        );
    }

    #[test]
    fn both_spellings_of_one_argument_must_agree() {
        let schema = json!({"type":"object","properties":{"path":{"type":"string"}}});
        let same = own_tool_arguments(
            "read",
            &schema,
            json!({"path":"a","file_path":"a","file":"a"}),
        );
        assert_eq!(same.unwrap(), json!({"path":"a"}));
        let error =
            own_tool_arguments("read", &schema, json!({"path":"a","file_path":"b"})).unwrap_err();
        assert!(error.contains("unknown parameter 'file_path'"), "{error}");
    }

    #[test]
    fn a_schema_may_declare_its_names_in_other_places() {
        for schema in [
            json!({"type":"object","additionalProperties":true}),
            json!({"type":"object","additionalProperties":{"type":"string"}}),
            json!({"type":"object","patternProperties":{"^x-":{}}}),
            json!({"allOf":[{"properties":{"x-a":{}}}]}),
            json!({"$ref":"#/$defs/a","$defs":{"a":{"properties":{"x-a":{}}}}}),
        ] {
            assert!(
                own_tool_arguments("t", &schema, json!({"x-a":"1"})).is_ok(),
                "{schema}"
            );
        }
        for schema in [
            json!({"type":"object","additionalProperties":false}),
            json!({"type":"object","patternProperties":{"^y-":{}}}),
            json!({"$ref":"#"}),
        ] {
            assert!(
                own_tool_arguments("t", &schema, json!({"x-a":"1"})).is_err(),
                "{schema}"
            );
        }
    }

    #[test]
    fn only_ishs_own_shell_tool_has_its_command_put_in_a_folder() {
        let declares_workdir =
            json!({"type":"object","properties":{"command":{},"workdir":{"type":"string"}}});
        let bare = json!({"type":"object","properties":{"command":{}}});
        let call = json!({"command":"ls","workdir":"/x"});
        for spellings in [COMMON_SPELLINGS, OWN_SPELLINGS] {
            assert_eq!(
                normalize_arguments(&declares_workdir, call.clone(), spellings),
                call
            );
        }
        // A host's or an MCP server's tool keeps what was sent.
        assert_eq!(
            normalize_arguments(&bare, call.clone(), COMMON_SPELLINGS),
            call
        );
        assert_eq!(
            normalize_arguments(&bare, call, OWN_SPELLINGS),
            json!({"command":"cd '/x' && { ls\n}"})
        );
    }

    #[test]
    fn only_ishs_own_tools_take_the_wide_spellings() {
        let schema = json!({"type":"object","properties":{"content":{},"pattern":{},"path":{}}});
        let call = json!({"text":"t","query":"q","filename":"f"});
        assert_eq!(
            normalize_arguments(&schema, call.clone(), COMMON_SPELLINGS),
            call
        );
        assert_eq!(
            normalize_arguments(&schema, call, OWN_SPELLINGS),
            json!({"content":"t","pattern":"q","path":"f"})
        );
    }
}
