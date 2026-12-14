//! Argument rules for host values that cannot cross the ABI: the host reports a fact about a value it was given
//! (its role, whether it is the expected kind, which option names it was given) and Rust decides, with one code
//! (`invalid_argument`) and one message for every SDK.

use serde_json::{json, Value};

pub(super) const OPERATIONS: &[&str] = &[
    "host.value.require",
    "model.argument.check",
    "host.options.validate",
];

/// The option names each host primitive accepts, by kind (the wire names of the Rust schema).
const OPTION_KINDS: &[(&str, &[&str])] = &[
    (
        "primitive",
        &[
            "name",
            "description",
            "entity_type",
            "requires_approval",
            "parameters",
        ],
    ),
    (
        "subagent_definition",
        &[
            "description",
            "instructions",
            "tools",
            "max_turns",
            "max_depth",
            "pass_by_reference",
            "subagents",
            "model",
            "return_direct",
            "parameters",
        ],
    ),
    ("host_subagent", &["return_direct", "requires_approval"]),
    (
        "workflow",
        &[
            "name",
            "description",
            "requires_approval",
            "return_direct",
            "parameters",
        ],
    ),
    (
        "subagent",
        &[
            "name",
            "description",
            "requires_approval",
            "return_direct",
            "parameters",
        ],
    ),
];

/// The model arguments given as wire values (a model name or configuration) and the host provider each is paired with.
const WIRE_MODEL_FIELDS: &[(&str, &str)] = &[
    ("model", "model_provider"),
    ("speculative_draft_model", "draft_model_provider"),
];
const HOST_MODEL_FIELDS: &[&str] = &["model_provider", "draft_model_provider"];

fn text<'a>(args: &'a Value, op: &str, name: &str) -> Result<&'a str, String> {
    match args.get(name) {
        Some(Value::String(value)) => Ok(value),
        _ => Err(super::invalid_argument(format!(
            "{op} needs a string {name}"
        ))),
    }
}

fn flag(args: &Value, op: &str, name: &str) -> Result<bool, String> {
    match args.get(name) {
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(super::invalid_argument(format!(
            "{op} needs a boolean {name}"
        ))),
    }
}

/// The neutral kinds a host reports for a value it holds; no SDK reports a language type name.
const KINDS: &[&str] = &[
    "null", "bool", "number", "string", "array", "object", "callable", "handle", "other",
];

/// How a rule judges the reported value.
enum Judge {
    /// Any value but null.
    Present,
    /// Rust judges from the neutral kind alone.
    Kinds(&'static [&'static str]),
    /// The host recognises its own classes and reports whether the value is one (`matches`).
    HostType,
}

/// Rules of `host.value.require`: the rule, how it judges, and the subject and expectation of its message.
/// `{name}` is the `name` the host gives (the argument or the registered primitive).
const VALUE_RULES: &[(&str, Judge, &str, &str)] = &[
    ("present", Judge::Present, "{name}", "supplied"),
    (
        "callable",
        Judge::Kinds(&["callable"]),
        "{name}",
        "callable",
    ),
    ("string", Judge::Kinds(&["string"]), "{name}", "a string"),
    (
        "sandbox_or_path",
        Judge::HostType,
        "sandboxOrPath",
        "a sandbox or a path string",
    ),
    (
        "subagent",
        Judge::HostType,
        "a subagent",
        "a SubagentDefinition, HostSubagent or Subagent",
    ),
    (
        "runner_primitive",
        Judge::HostType,
        "primitive '{name}'",
        "a Tool, SubagentDefinition, HostSubagent or Subagent",
    ),
    (
        "runner_persistence",
        Judge::HostType,
        "runner persistence",
        "a PersistenceStore or HostPersistence",
    ),
    (
        "object_table",
        Judge::HostType,
        "object_table",
        "an ObjectTable",
    ),
    ("blob_table", Judge::HostType, "blob_table", "a BlobTable"),
    // The client a facade or primitive was given (an `IshClient`); the host reports whether it is one.
    ("client", Judge::HostType, "client", "an IshClient"),
    // What a host tool returned: any JSON value (null included); a function, handle or other host object
    // cannot be completed as a tool result.
    (
        "tool_result",
        Judge::Kinds(&["null", "bool", "number", "string", "array", "object"]),
        "tool '{name}' result",
        "a JSON value",
    ),
];

/// `host.value.require`: the host reports the neutral kind of a value it holds (and, for a value of its own
/// classes, whether it is one the rule accepts); Rust decides and words the error, the same in every SDK:
/// `<subject> is required` for null, else `<subject> must be <expected>, not <kind>`.
pub(super) fn require_value(args: &Value) -> Result<Value, String> {
    let op = "host.value.require";
    let rule = text(args, op, "rule")?;
    let kind = text(args, op, "kind")?;
    if !KINDS.contains(&kind) {
        return Err(super::invalid_argument(format!(
            "{op} kind must be one of {}, not '{kind}'",
            KINDS.join(", ")
        )));
    }
    let (_, judge, subject, expected) = VALUE_RULES
        .iter()
        .find(|(known, ..)| *known == rule)
        .ok_or_else(|| super::invalid_argument(format!("{op} does not know the rule {rule}")))?;
    let name = args.get("name").and_then(Value::as_str);
    if subject.contains("{name}") && name.is_none() {
        return Err(super::invalid_argument(format!(
            "{op} rule {rule} needs a name"
        )));
    }
    let subject = subject.replace("{name}", name.unwrap_or(""));
    let accepted = match judge {
        Judge::Present => kind != "null",
        Judge::Kinds(kinds) => kinds.contains(&kind),
        Judge::HostType => flag(args, op, "matches")?,
    };
    if accepted {
        Ok(json!({"rule": rule, "kind": kind}))
    } else if kind == "null" {
        Err(super::invalid_argument(format!("{subject} is required")))
    } else {
        Err(super::invalid_argument(format!(
            "{subject} must be {expected}, not {kind}"
        )))
    }
}

/// The rule of a model argument: the wire arguments (`model`, `speculative_draft_model`) take a model name or
/// configuration and refuse a host provider; the provider arguments (`model_provider`, `draft_model_provider`)
/// take a host provider or, as a configuration, anything a wire argument takes.
pub(super) fn check_model_argument(
    op: &str,
    field: &str,
    host_provider: bool,
    config: bool,
) -> Result<(), String> {
    if let Some((_, host_field)) = WIRE_MODEL_FIELDS.iter().find(|(wire, _)| *wire == field) {
        if host_provider || !config {
            return Err(super::invalid_argument(format!(
                "{field} accepts a model config or name; pass host model providers via {host_field}"
            )));
        }
    } else if HOST_MODEL_FIELDS.contains(&field) {
        if !host_provider && !config {
            return Err(super::invalid_argument(format!(
                "{field} takes a HostModelProvider (HostModelProvider.of wraps a ModelProvider)"
            )));
        }
    } else {
        return Err(super::invalid_argument(format!(
            "{op} does not know the model argument {field}"
        )));
    }
    Ok(())
}

pub(super) fn dispatch(op: &str, args: &Value) -> Option<Result<Value, String>> {
    if !OPERATIONS.contains(&op) {
        return None;
    }
    Some(run(op, args))
}

fn run(op: &str, args: &Value) -> Result<Value, String> {
    match op {
        "host.value.require" => require_value(args),
        "model.argument.check" => {
            let field = text(args, op, "field")?;
            check_model_argument(
                op,
                field,
                flag(args, op, "host_provider")?,
                flag(args, op, "config")?,
            )?;
            Ok(json!({"field": field}))
        }
        "host.options.validate" => {
            let kind = text(args, op, "kind")?;
            let allowed = OPTION_KINDS
                .iter()
                .find(|(name, _)| *name == kind)
                .map(|(_, allowed)| *allowed)
                .ok_or_else(|| {
                    super::invalid_argument(format!("{op} does not know the options kind {kind}"))
                })?;
            let given = args
                .get("options")
                .and_then(Value::as_array)
                .ok_or_else(|| super::invalid_argument(format!("{op} needs an options array")))?;
            for key in given {
                let key = key.as_str().ok_or_else(|| {
                    super::invalid_argument(format!("{op} options must be strings"))
                })?;
                if !allowed.contains(&key) {
                    let mut names = allowed.to_vec();
                    names.sort_unstable();
                    return Err(super::invalid_argument(format!(
                        "unknown option '{key}'; options are [{}]",
                        names.join(", ")
                    )));
                }
            }
            Ok(json!({"kind": kind}))
        }
        _ => unreachable!("host_argument_checks::OPERATIONS lists every operation run() handles"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::ish_invoke_json;
    use serde_json::{json, Value};

    fn call(op: &str, args: Value) -> Result<Value, String> {
        let response: Value =
            serde_json::from_str(&ish_invoke_json(op, &args.to_string())).unwrap();
        if response["ok"] == json!(true) {
            Ok(response["data"].clone())
        } else {
            Err(response["error"].as_str().unwrap_or("").to_string())
        }
    }

    #[test]
    fn host_values_are_decided_by_rust() {
        let value = |rule: &str, kind: &str, matches: Option<bool>, name: Option<&str>| {
            let mut args = json!({"rule": rule, "kind": kind});
            if let Some(matches) = matches {
                args["matches"] = json!(matches);
            }
            if let Some(name) = name {
                args["name"] = json!(name);
            }
            call("host.value.require", args)
        };
        assert!(value("string", "string", None, Some("tool result")).is_ok());
        let error = value("string", "number", None, Some("tool result")).unwrap_err();
        assert!(
            error.contains("tool result must be a string, not number"),
            "{error}"
        );
        let error = value("sandbox_or_path", "number", Some(false), None).unwrap_err();
        assert!(
            error.contains("sandboxOrPath must be a sandbox or a path string, not number"),
            "{error}"
        );
        assert!(value("sandbox_or_path", "handle", Some(true), None).is_ok());
        let error = value("callable", "object", None, Some("generate")).unwrap_err();
        assert!(
            error.contains("generate must be callable, not object"),
            "{error}"
        );
        let error = value("present", "null", None, Some("tool")).unwrap_err();
        assert!(error.contains("tool is required"), "{error}");
        assert!(value("present", "bool", None, Some("tool")).is_ok());
        let error = value("runner_primitive", "string", Some(false), Some("p")).unwrap_err();
        assert!(
            error.contains("primitive 'p' must be a Tool, SubagentDefinition, HostSubagent or Subagent, not string"),
            "{error}"
        );
        assert!(value("subagent", "object", Some(true), None).is_ok());
        assert!(value("subagent", "null", Some(false), None)
            .unwrap_err()
            .contains("a subagent is required"));
        assert!(value("subagent", "object", None, None)
            .unwrap_err()
            .contains("boolean matches"));
        assert!(value("subagent", "String", Some(false), None)
            .unwrap_err()
            .contains("kind must be one of"));
        assert!(value("nope", "string", None, None)
            .unwrap_err()
            .contains("nope"));
        let error = call(
            "model.argument.check",
            json!({"field": "model", "host_provider": true, "config": false}),
        )
        .unwrap_err();
        assert!(
            error.contains("model accepts a model config or name; pass host model providers via model_provider"),
            "{error}"
        );
        let error = call(
            "model.argument.check",
            json!({"field": "draft_model_provider", "host_provider": false, "config": false}),
        )
        .unwrap_err();
        assert!(
            error.contains("draft_model_provider takes a HostModelProvider"),
            "{error}"
        );
        assert!(call(
            "model.argument.check",
            json!({"field": "model_provider", "host_provider": false, "config": true})
        )
        .is_ok());
        let error = call(
            "host.options.validate",
            json!({"kind": "host_subagent", "options": ["return_direct", "bogus"]}),
        )
        .unwrap_err();
        assert!(
            error
                .contains("unknown option 'bogus'; options are [requires_approval, return_direct]"),
            "{error}"
        );
        assert!(call(
            "host.options.validate",
            json!({"kind": "workflow", "options": ["name", "parameters"]})
        )
        .is_ok());
    }

    #[test]
    fn a_client_and_a_tool_result_are_judged_by_rust() {
        let require = |rule: &str, kind: &str, matches: Option<bool>, name: Option<&str>| {
            let mut args = json!({"rule": rule, "kind": kind});
            if let Some(matches) = matches {
                args["matches"] = json!(matches);
            }
            if let Some(name) = name {
                args["name"] = json!(name);
            }
            call("host.value.require", args)
        };
        // client: the host reports whether the value is its client class.
        assert!(require("client", "object", Some(true), None).is_ok());
        assert!(require("client", "null", Some(false), None)
            .unwrap_err()
            .contains("client is required"));
        let error = require("client", "string", Some(false), None).unwrap_err();
        assert!(
            error.contains("client must be an IshClient, not string"),
            "{error}"
        );
        assert!(require("client", "object", None, None)
            .unwrap_err()
            .contains("boolean matches"));
        // tool_result: every JSON value completes a tool call; a function or host object does not.
        for kind in ["null", "bool", "number", "string", "array", "object"] {
            assert!(
                require("tool_result", kind, None, Some("lookup")).is_ok(),
                "{kind}"
            );
        }
        for kind in ["callable", "handle", "other"] {
            let error = require("tool_result", kind, None, Some("lookup")).unwrap_err();
            assert!(
                error.contains(&format!(
                    "tool 'lookup' result must be a JSON value, not {kind}"
                )),
                "{error}"
            );
        }
        assert!(require("tool_result", "string", None, None)
            .unwrap_err()
            .contains("needs a name"));
    }
}
