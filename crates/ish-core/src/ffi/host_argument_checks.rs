//! Argument rules for host values that cannot cross the ABI: the host reports a fact about a value it was given
//! (its role, whether it is the expected kind, which option names it was given) and Rust decides, with one code
//! (`invalid_argument`) and one message for every SDK.

use super::host_wire_shape::{self, refusal};
use serde_json::{json, Map, Value};

pub(super) const OPERATIONS: &[&str] = &[
    "host.value.require",
    "host.state.require",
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

/// The options `kind` takes: a host primitive's ([`OPTION_KINDS`]), or a model configuration's, which are the members of its schema
/// (`extra` holds a member the schema does not know).
fn option_names(kind: &str) -> Option<Vec<&'static str>> {
    if kind == "model_config" {
        let members = super::abi_operation_schemas()
            .pointer("/operations/model.config/response_schema/$defs/ModelConfig/properties")?
            .as_object()?;
        return Some(
            members
                .keys()
                .map(String::as_str)
                .chain(["extra"])
                .collect(),
        );
    }
    let (_, names) = OPTION_KINDS.iter().find(|(name, _)| *name == kind)?;
    Some(names.to_vec())
}

/// The refusal of a key that `names` does not list, at `path` of the request.
pub(super) fn unknown_option(key: &str, path: &str, names: Vec<&str>) -> String {
    refusal(host_wire_shape::unknown_option(key, path, Some(&names)))
}

/// The member of a model configuration that `key` is, `extra` aside; `model` is read as `name`.
fn declares(names: &[&str], key: &str) -> bool {
    (key != "extra" && names.contains(&key)) || key == "model"
}

/// What `extra` of a model configuration, `object`, may not say, wherever Rust reads a configuration: `host`, `extra`,
/// and a key that names a member. An empty `extra` says nothing and is taken out.
fn extra_member_checks(
    op: &str,
    path: &str,
    object: &mut Map<String, Value>,
    names: &[&str],
) -> Result<(), String> {
    let at = path.strip_prefix("request.").unwrap_or(path);
    // Refused under its own name. What is no object is refused for its type by the caller.
    let filled = object
        .get("extra")
        .and_then(Value::as_object)
        .is_some_and(|extra| !extra.is_empty());
    if filled && object.get("providers").is_some_and(Value::is_array) {
        return Err(super::invalid_argument(format!(
            "{at}.extra is not read beside providers: set it on each member"
        )));
    }
    // `extra` may not say what only ish's own members say.
    let extra = object.get("extra").and_then(Value::as_object);
    let smuggled = |key: &&str| extra.is_some_and(|extra| extra.contains_key(*key));
    if let Some(key) = ["host", "extra"].iter().find(|key| smuggled(key)) {
        return Err(super::invalid_argument(format!(
            "{at}.extra.{key}: '{key}' is read by ish itself and is not taken under extra"
        )));
    }
    // Writing `extra` out, on a copy, is what finds a key that names a member.
    super::extra_members::flatten(op, &mut object.clone(), &|key| declares(names, key), path)?;
    // An empty one says nothing, beside the providers of a cascade too.
    if object
        .get("extra")
        .and_then(Value::as_object)
        .is_some_and(|extra| extra.is_empty())
    {
        object.remove("extra");
    }
    Ok(())
}

/// What a run refuses under `extra` of a model configuration, for a request that is one, flat
/// (`model.provider.normalize`). Its `defer_runtime_validation` is no member of a configuration.
pub(super) fn flat_model_config_extra(
    op: &str,
    request: &mut Map<String, Value>,
) -> Result<(), String> {
    let names = model_config_names()?;
    extra_member_checks(op, "request", request, &names)
}

fn model_config_names() -> Result<Vec<&'static str>, String> {
    option_names("model_config")
        .ok_or_else(|| "the model configuration schema is missing".to_string())
}

/// A model configuration given as a plain object, where Rust reads it: a key that is not a member is refused as the
/// typed form refuses it (`host.options.validate` of kind `model_config`), and a key of `extra` that names a member
/// is refused. `extra` stays a member of its own: the provider model sends what it holds in every request body.
/// `model` is read as `name` (a cascade member carries it). `refuse_unknown` is false for the options of a host model
/// provider, which are the host's own: the keys of `extra` are written beside them. Only then may the configuration
/// be something else than an object. The members of a cascade are configurations too: there is at least one, none is
/// itself a cascade, and nothing stands beside them (it would not be read).
pub(super) fn model_config_members(
    op: &str,
    path: &str,
    config: &mut Value,
    refuse_unknown: bool,
) -> Result<(), String> {
    let at = path.strip_prefix("request.").unwrap_or(path);
    let Some(object) = config.as_object_mut() else {
        if refuse_unknown {
            return Err(super::invalid_type(format!("{at} must be an object")));
        }
        return Ok(());
    };
    let names = model_config_names()?;
    let read = |key: &str| key == "model";
    if refuse_unknown {
        if let Some(key) = object
            .keys()
            .find(|key| !names.contains(&key.as_str()) && !read(key))
        {
            return Err(unknown_option(key, path, names));
        }
    }
    if refuse_unknown {
        extra_member_checks(op, path, object, &names)?;
    } else {
        super::extra_members::flatten(op, object, &|key| declares(&names, key), path)?;
    }
    if refuse_unknown {
        super::request_walk::declared("ModelConfig", object, path)?;
    }
    if refuse_unknown && object.get("providers").is_some_and(Value::is_array) {
        let beside = object
            .iter()
            .find(|(key, value)| key.as_str() != "providers" && !value.is_null());
        if let Some((key, _)) = beside {
            return Err(super::invalid_argument(format!(
                "{at}.{key} is not read beside providers: set it on each member"
            )));
        }
    }
    if let Some(Value::Array(members)) = object.get_mut("providers") {
        if refuse_unknown && members.is_empty() {
            return Err(super::invalid_argument(format!(
                "{at}.providers must not be empty"
            )));
        }
        for (index, member) in members.iter_mut().enumerate() {
            if refuse_unknown
                && member
                    .get("providers")
                    .is_some_and(|inner| !inner.is_null())
            {
                return Err(super::invalid_argument(format!(
                    "{at}.providers[{index}].providers: a cascade member cannot itself be a cascade"
                )));
            }
            let path = format!("{path}.providers[{index}]");
            model_config_members(op, &path, member, refuse_unknown)?;
        }
    }
    Ok(())
}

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
    // an object a constructor is given: null counts as absent
    (
        "object",
        Judge::Kinds(&["object", "null"]),
        "{name}",
        "an object",
    ),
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

/// What a host that found an object, handle or registration in a state it cannot proceed from reports to
/// `host.state.require`: the subject, the state, the error code and the error text (`{name}` is the request's
/// `name`). The text is Rust's, the same in every SDK; the host only reports the fact.
struct StateRule {
    subject: &'static str,
    state: &'static str,
    code: &'static str,
    text: &'static str,
}

const STATE_RULES: &[StateRule] = &[
    StateRule {
        subject: "blocking task",
        state: "failed",
        code: "state_unexpected",
        text: "the blocking task failed",
    },
    StateRule {
        subject: "open_entry",
        state: "unknown",
        code: "state_unexpected",
        text: "open_entry is unknown",
    },
    StateRule {
        subject: "runner",
        state: "closed",
        code: "runner_closed",
        text: "the runner is closed",
    },
    StateRule {
        subject: "stream",
        state: "closed",
        code: "stream_closed",
        text: "the stream is closed",
    },
    StateRule {
        subject: "http_stream",
        state: "closed",
        code: "stream_closed",
        text: "the HTTP stream is closed",
    },
    StateRule {
        subject: "http_stream",
        state: "missing",
        code: "stream_not_open",
        text: "no open stream for request {name}",
    },
    StateRule {
        subject: "handle",
        state: "closed",
        code: "handle_closed",
        text: "{name} is closed",
    },
    StateRule {
        subject: "handler",
        state: "not_registered",
        code: "host_callback_not_registered",
        text: "no host handler for {name}",
    },
    StateRule {
        subject: "event_loop",
        state: "stopped",
        code: "host_callback_failed",
        text: "the event loop stopped before the async handler it ran had ended",
    },
    StateRule {
        subject: "tool",
        state: "not_registered",
        code: "host_callback_not_registered",
        text: "no callback registered for tool '{name}'",
    },
    StateRule {
        subject: "workflow_step",
        state: "not_registered",
        code: "host_callback_not_registered",
        text: "no callback registered for workflow step '{name}'",
    },
    StateRule {
        subject: "workflow_step_store",
        state: "not_registered",
        code: "host_callback_not_registered",
        text: "no WorkflowStepStore is registered for this handle",
    },
    StateRule {
        subject: "subagent",
        state: "not_registered",
        code: "host_callback_not_registered",
        text: "host subagent '{name}' is not registered",
    },
    StateRule {
        subject: "host_persistence",
        state: "missing",
        code: "host_callback_not_registered",
        text: "no host persistence object is attached",
    },
    StateRule {
        subject: "host_persistence",
        state: "not_registered",
        code: "host_callback_not_registered",
        text: "host persistence hook '{name}' is not registered",
    },
    StateRule {
        subject: "host_persistence",
        state: "not_implemented",
        code: "host_callback_not_registered",
        text: "host persistence does not implement {name}",
    },
    StateRule {
        subject: "host_persistence",
        state: "unknown",
        code: "invalid_argument",
        text: "unknown host persistence hook '{name}'",
    },
    StateRule {
        subject: "storage_connector",
        state: "not_implemented",
        code: "host_callback_not_registered",
        text: "the connector does not implement {name}",
    },
    StateRule {
        subject: "storage_connector",
        state: "unknown",
        code: "invalid_argument",
        text: "unknown storage connector operation '{name}'",
    },
];

/// Materialize the error of a state report as data for bindings that return errors as values.
pub(super) fn require_answer(args: &Value) -> Result<Value, String> {
    let error = require_state(args).expect_err("host.state.require always reports an error");
    Ok(json!({"failure": super::error_envelope(error)}))
}

/// The refusal of an `async` lambda given for a callback that returns nothing: C# would run it as `async void`, whose work nobody
/// awaits and whose failure ends the process. It names what to use in its place.
pub(super) fn async_void(callback: &str) -> String {
    let instead = match callback {
        "on_event" | "__ish_event" => "give a function that is not async and waits for its own work, or, for a stream, iterate it with `await foreach`",
        "cancel" => "give a function that is not async and only starts its own work: it runs on the thread that calls `Cancel()`, which a wait would block",
        _ => "give a function that is not async and waits for its own work",
    };
    super::invalid_argument(format!(
        "an async lambda was given for `{callback}`, which returns nothing, so it would run as async void and is refused: {instead}"
    ))
}

/// `host.state.require`: the host reports a state it found (a closed runner or stream, a handler or
/// subagent that is not registered, a hook the host object does not implement, a stream that is not open) and
/// Rust raises the error: the coded failure with Rust's text, the same in every SDK. The operation always
/// fails; a pair Rust has no error for is `invalid_argument`.
pub(super) fn require_state(args: &Value) -> Result<Value, String> {
    let op = "host.state.require";
    let subject = text(args, op, "subject")?;
    let state = text(args, op, "state")?;
    let name = match args.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.as_str()),
        Some(_) => return Err(super::invalid_argument(format!("{op} needs a string name"))),
    };
    let rule = STATE_RULES
        .iter()
        .find(|rule| rule.subject == subject && rule.state == state)
        .ok_or_else(|| {
            if STATE_RULES.iter().any(|rule| rule.subject == subject) {
                let mut states = STATE_RULES
                    .iter()
                    .filter(|rule| rule.subject == subject)
                    .map(|rule| rule.state)
                    .collect::<Vec<_>>();
                states.sort_unstable();
                super::invalid_argument(format!(
                    "{op} does not know the state '{state}' of {subject}; states are [{}]",
                    states.join(", ")
                ))
            } else {
                let mut subjects = STATE_RULES
                    .iter()
                    .map(|rule| rule.subject)
                    .collect::<Vec<_>>();
                subjects.sort_unstable();
                subjects.dedup();
                super::invalid_argument(format!(
                    "{op} does not know the subject '{subject}'; subjects are [{}]",
                    subjects.join(", ")
                ))
            }
        })?;
    if rule.text.contains("{name}") && name.is_none() {
        return Err(super::invalid_argument(format!(
            "{op} {subject} {state} needs a name"
        )));
    }
    let message = rule.text.replace("{name}", name.unwrap_or(""));
    if rule.code == "state_unexpected" {
        Err(super::coded_error_with_details(
            "state_unexpected",
            message,
            json!({"subject": subject, "state": state}),
        ))
    } else if rule.code == "invalid_argument" {
        Err(super::invalid_argument(message))
    } else {
        Err(super::coded_error(rule.code, message))
    }
}

pub(super) fn dispatch(op: &str, args: &Value) -> Option<Result<Value, String>> {
    if !OPERATIONS.contains(&op) {
        return None;
    }
    Some(run(op, args))
}

/// Whether the host holds the text of the option `name` and that text is blank (only whitespace): a blank option is no option.
fn is_blank(args: &Value, name: &str) -> bool {
    args.get("values")
        .and_then(|values| values.get(name))
        .and_then(Value::as_str)
        .is_some_and(|value| value.trim().is_empty())
}

fn run(op: &str, args: &Value) -> Result<Value, String> {
    match op {
        "host.value.require" => require_value(args),
        "host.state.require" => require_state(args),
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
            let names = option_names(kind).ok_or_else(|| {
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
                if !names.contains(&key) && !is_blank(args, key) {
                    return Err(unknown_option(key, "", names));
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

    #[test]
    fn an_unknown_open_entry_preserves_state_details() {
        let out = envelope(
            "host.state.require",
            json!({"subject": "open_entry", "state": "unknown"}),
        );
        assert_eq!(out["ok"], false);
        assert_eq!(out["code"], "state_unexpected");
        assert_eq!(out["error"], "open_entry is unknown");
        assert_eq!(
            out["details"],
            json!({"subject": "open_entry", "state": "unknown"})
        );
    }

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
        let config = |options: Value| {
            call(
                "host.options.validate",
                json!({"kind": "model_config", "options": options}),
            )
        };
        assert!(config(json!(["name", "timeout", "api_key", "extra"])).is_ok());
        let error = config(json!(["name", "tiemout"])).unwrap_err();
        assert!(
            error.contains("unknown option 'tiemout'; options are [") && error.contains("timeout"),
            "{error}"
        );
        let error = call(
            "host.value.require",
            json!({"rule": "object", "kind": "string", "name": "ModelConfig"}),
        )
        .unwrap_err();
        assert!(
            error.contains("ModelConfig must be an object, not string"),
            "{error}"
        );
        for blank in ["", "   ", "\t\n"] {
            assert!(
                call(
                    "host.options.validate",
                    json!({"kind": "host_subagent", "options": ["return_direct", "bogus"], "values": {"bogus": blank}})
                )
                .is_ok(),
                "{blank:?}"
            );
        }
        let error = call(
            "host.options.validate",
            json!({"kind": "linked_client", "options": []}),
        )
        .unwrap_err();
        assert!(
            error.contains("does not know the options kind linked_client"),
            "{error}"
        );
    }

    #[test]
    fn a_tool_result_is_judged_by_rust_and_the_client_rule_is_gone() {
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
        // The client rule is gone with the client: an unknown rule is refused.
        assert!(require("client", "object", Some(true), None)
            .unwrap_err()
            .contains("does not know the rule client"));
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

    fn envelope(op: &str, args: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &args.to_string())).unwrap()
    }

    #[test]
    fn host_states_are_worded_and_coded_by_rust() {
        let cases = [
            (
                "runner",
                "closed",
                None,
                "runner_closed",
                "the runner is closed",
            ),
            (
                "stream",
                "closed",
                None,
                "stream_closed",
                "the stream is closed",
            ),
            (
                "http_stream",
                "closed",
                None,
                "stream_closed",
                "the HTTP stream is closed",
            ),
            (
                "http_stream",
                "missing",
                Some("r1"),
                "stream_not_open",
                "no open stream for request r1",
            ),
            (
                "handle",
                "closed",
                Some("the store"),
                "handle_closed",
                "the store is closed",
            ),
            (
                "handler",
                "not_registered",
                Some("__ish_x"),
                "host_callback_not_registered",
                "no host handler for __ish_x",
            ),
            (
                "tool",
                "not_registered",
                Some("t"),
                "host_callback_not_registered",
                "no callback registered for tool 't'",
            ),
            (
                "workflow_step",
                "not_registered",
                Some("s"),
                "host_callback_not_registered",
                "no callback registered for workflow step 's'",
            ),
            (
                "workflow_step_store",
                "not_registered",
                None,
                "host_callback_not_registered",
                "no WorkflowStepStore is registered for this handle",
            ),
            (
                "subagent",
                "not_registered",
                Some("a"),
                "host_callback_not_registered",
                "host subagent 'a' is not registered",
            ),
            (
                "host_persistence",
                "missing",
                None,
                "host_callback_not_registered",
                "no host persistence object is attached",
            ),
            (
                "host_persistence",
                "not_implemented",
                Some("log_span"),
                "host_callback_not_registered",
                "host persistence does not implement log_span",
            ),
            (
                "host_persistence",
                "unknown",
                Some("h"),
                "invalid_argument",
                "unknown host persistence hook 'h'",
            ),
            (
                "storage_connector",
                "not_implemented",
                Some("StorageQuerier"),
                "host_callback_not_registered",
                "the connector does not implement StorageQuerier",
            ),
            (
                "storage_connector",
                "unknown",
                Some("zap"),
                "invalid_argument",
                "unknown storage connector operation 'zap'",
            ),
        ];
        for (subject, state, name, code, text) in cases {
            let mut args = json!({"subject": subject, "state": state});
            if let Some(name) = name {
                args["name"] = json!(name);
            }
            let out = envelope("host.state.require", args);
            assert_eq!(out["ok"], false, "{subject} {state}: {out}");
            assert_eq!(out["code"], code, "{subject} {state}: {out}");
            assert_eq!(out["error"], text, "{subject} {state}: {out}");
            assert_eq!(out["details"], json!({}), "{out}");
        }
        // A name the text needs, a string name, known subjects and states, known pairs.
        for (args, needle) in [
            (
                json!({"subject": "tool", "state": "not_registered"}),
                "needs a name",
            ),
            (
                json!({"subject": "tool", "state": "not_registered", "name": 3}),
                "string name",
            ),
            (
                json!({"subject": "tool", "state": "closed"}),
                "states are [not_registered]",
            ),
            (
                json!({"subject": "nothing", "state": "closed"}),
                "does not know the subject",
            ),
            (
                json!({"subject": "client", "state": "closed"}),
                "does not know the subject 'client'",
            ),
            (json!({"state": "closed"}), "requires subject"),
            (json!({"subject": "runner"}), "requires state"),
        ] {
            let out = envelope("host.state.require", args.clone());
            assert_eq!(out["code"], "invalid_argument", "{args}: {out}");
            assert!(
                out["error"].as_str().unwrap().contains(needle),
                "{args}: {out}"
            );
        }
    }
}

#[cfg(test)]
mod async_void_tests {
    #[test]
    fn a_refused_async_void_callback_names_what_to_use() {
        for (callback, instead) in [
            ("cancel", "not async"),
            ("__ish_event", "await foreach"),
            ("__ish_event", "not async"),
            ("close", "not async"),
        ] {
            let error = super::async_void(callback);
            assert!(error.contains(instead), "{error}");
        }
    }
}
