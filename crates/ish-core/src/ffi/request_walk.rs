//! The walk of a host's request by the type of the operation or entry point it is for. Every SDK sends a request as it
//! holds it; here, and only here, unset members are left out, numbers take their spelling, and a member that is not
//! declared and a value of another type than the declared one are refused.
//!
//! An SDK also names the members a call was given that its own surface does not declare (an option of a method, a
//! member of a value): under [`UNDECLARED`], at any depth. The request is then refused, so Rust decides what an
//! unknown member means for every SDK and which refusal of a call comes first.

use super::host_wire_shape::{
    catalogue, forgotten, refusal as refused, unknown_option, walk_ref, Direction,
};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

/// The member under which a host names what a call was given that it does not declare.
pub(super) const UNDECLARED: &str = "\u{0}undeclared";

/// The members of a request that are JSON to its type and hold an agent's request.
const AGENT_MEMBERS: [(&str, &str); 5] = [
    ("agent.configuration", "agent"),
    ("agent.host_runner.prepare", "config"),
    ("agent.options.validate", "options"),
    ("agent.request.compose", "request"),
    ("agent.request.layer", "layers"),
];

/// The one member whose published type does not name every fact a host sends: the operation checks it itself and
/// refuses what it does not know.
const CHECKS_ITS_OWN: (&str, &str) = ("agent.request.compose", "host");

/// The operation whose `definition` is JSON to its type and holds a sub-agent's definition.
const SUBAGENT_MEMBER: (&str, &str) = ("subagent.definition.normalize", "definition");

/// The request type of an operation or entry point, when it has one.
fn request_type(name: &str) -> Option<&'static str> {
    static TYPES: OnceLock<HashMap<String, String>> = OnceLock::new();
    TYPES
        .get_or_init(|| {
            serde_json::from_str(include_str!("../../schemas/request-types.json"))
                .expect("request-types.json is valid JSON")
        })
        .get(name)
        .map(String::as_str)
}

/// The members the request of the operation `name` declares.
#[cfg(test)]
pub(super) fn declared_members(name: &str) -> Vec<&'static str> {
    let kind = request_type(name).expect("the operation has a request type");
    let fields = catalogue()[kind]["fields"]
        .as_object()
        .expect("a request is a struct");
    fields.keys().map(String::as_str).collect()
}

/// Takes out of `value` the members an SDK writes about the call and no type declares (`x-ish-sent-by-sdk` in the
/// entry's request schema), so that the walk of the published type does not refuse them.
fn set_aside(name: &str, value: &mut Value) -> Vec<(String, Value)> {
    let properties =
        &super::extra_members::entry_points()["entry_points"][name]["request_schema"]["properties"];
    let (Some(properties), Some(members)) = (properties.as_object(), value.as_object_mut()) else {
        return Vec::new();
    };
    properties
        .iter()
        .filter(|(_, schema)| schema["x-ish-sent-by-sdk"] == true)
        .filter_map(|(key, _)| members.remove_entry(key))
        .collect()
}

/// The first name a host gave under [`UNDECLARED`], in the order of the request, and the path of what holds it.
fn undeclared(value: &Value) -> Option<(String, &str)> {
    match value {
        Value::Object(members) => members.iter().find_map(|(key, item)| {
            if key == UNDECLARED {
                Some((String::new(), item.as_array()?.first()?.as_str()?))
            } else {
                undeclared(item).map(|(path, name)| (format!(".{key}{path}"), name))
            }
        }),
        Value::Array(items) => items.iter().enumerate().find_map(|(at, item)| {
            undeclared(item).map(|(path, name)| (format!("[{at}]{path}"), name))
        }),
        _ => None,
    }
}

/// The refusal of a question (`ish_ffi_union_variant`) that names something undeclared, else nothing.
pub(super) fn undeclared_in(text: &str) -> Option<Value> {
    if !text.contains(r"\u0000undeclared") {
        return None;
    }
    let value: Value = super::parse_host_json(text).ok()?;
    undeclared(&value).map(|(path, name)| unknown_option(name, &path, None))
}

/// The failure report of a handler result that names something undeclared, else nothing.
pub(super) fn undeclared_report(text: &str) -> Option<String> {
    let refusal = undeclared_in(text)?;
    Some(
        json!({"message": refusal["error"], "code": refusal["code"], "details": refusal["details"]})
            .to_string(),
    )
}

/// `value` as the request of the operation or entry point `name`.
pub(super) fn shape(name: &str, value: Value) -> Result<Value, String> {
    if let Some((path, member)) = undeclared(&value) {
        return Err(refused(unknown_option(member, &path, None)));
    }
    let root = request_type(name).filter(|kind| catalogue().get(kind).is_some());
    let mut value = value;
    if let Some(kind) = root {
        let mut facts = set_aside(name, &mut value);
        if let Some(members) = value.as_object_mut().filter(|_| name == CHECKS_ITS_OWN.0) {
            facts.extend(members.remove_entry(CHECKS_ITS_OWN.1));
        }
        value = walk(kind, value)?;
        let reference = json!({"k": "type", "name": kind});
        if let Some(path) = forgotten(&reference, &value, false) {
            // In the words of a member the request itself cannot do without.
            return Err(super::invalid_argument(format!(
                "{name} requires {}",
                path.trim_start_matches('.')
            )));
        }
        if kind == "AgentRunRequest" {
            agent_values(&value, false)?;
        }
        if let Some(members) = value.as_object_mut() {
            members.extend(facts);
        }
    }
    if name == SUBAGENT_MEMBER.0 {
        if let Some(held) = value
            .get_mut(SUBAGENT_MEMBER.1)
            .filter(|held| held.is_object())
        {
            *held = walk("SubagentDefinition", held.take())?;
        }
    }
    for (operation, member) in AGENT_MEMBERS {
        if operation != name {
            continue;
        }
        let held = match value.get_mut(member) {
            Some(Value::Array(layers)) => layers.iter_mut().collect(),
            Some(held) => vec![held],
            None => Vec::new(),
        };
        for held in held.into_iter().filter(|held| held.is_object()) {
            *held = match operation {
                LAYER => layer(held.take())?,
                _ => agent(held.take())?,
            };
        }
    }
    Ok(value)
}

/// The definition of an agent as a run reads it: a member that is not declared or has another type is refused
/// where it is, at any depth.
pub(super) fn agent(definition: Value) -> Result<Value, String> {
    shape("agent.run", definition)
}

const LAYER: &str = "agent.request.layer";

/// One layer of `agent.request.layer`. The SDKs merge the request of any operation with it, so the names a layer
/// holds are judged by the operation that takes the result (an agent's by the run). What an agent declares is
/// read as an agent's here.
fn layer(mut layer: Value) -> Result<Value, String> {
    let fields = &catalogue()["AgentRunRequest"]["fields"];
    let declared: serde_json::Map<String, Value> = layer
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| !fields[name.as_str()].is_null())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut walked = agent(Value::Object(declared))?;
    if let Some(members) = layer.as_object_mut() {
        members.retain(|name, value| {
            if fields[name.as_str()].is_null() {
                return true;
            }
            match walked
                .as_object_mut()
                .and_then(|walked| walked.remove(name))
            {
                Some(read) => {
                    *value = read;
                    true
                }
                None => false,
            }
        });
    }
    Ok(layer)
}

const DRAFT: &str = "speculative_draft_model";

fn walk(kind: &str, mut value: Value) -> Result<Value, String> {
    // A draft's model is a configuration or, as a child's, a model string: the walk leaves what is no object for that reading.
    let draft = (kind == "AgentRunRequest")
        .then(|| value.as_object_mut())
        .flatten()
        .filter(|agent| {
            agent
                .get(DRAFT)
                .is_some_and(|draft| !draft.is_object() && !draft.is_null())
        })
        .and_then(|agent| agent.remove(DRAFT));
    let reference = json!({"k": "type", "name": kind});
    let walked = walk_ref(&reference, value, Direction::Encode).map_err(|fault| {
        if fault.is_unknown() {
            refused(fault.envelope("invalid_type", kind))
        } else {
            super::invalid_type(fault.message("request"))
        }
    });
    walked.map(|mut walked| {
        if let (Some(draft), Some(agent)) = (draft, walked.as_object_mut()) {
            agent.insert(DRAFT.into(), draft);
        }
        walked
    })
}

/// The refusal of a member of `args` that is not of the type the operation `name` declares for it, for a
/// request no walk has read: the arguments a model gives an operation it has as a tool. A value that cannot
/// be read is never taken as unset.
/// A value that can is left as the walk reads it: `5.0` where an integer is declared is `5`.
pub(super) fn wrong_type(name: &str, args: &mut Value) -> Option<String> {
    let fields = &catalogue().get(request_type(name)?)?["fields"];
    args.as_object_mut()?
        .iter_mut()
        .find_map(|(member, value)| {
            let kind = &fields[member.as_str()]["type"];
            if value.is_null() || kind.is_null() {
                return None;
            }
            let fault = match walk_ref(kind, value.clone(), Direction::Encode) {
                Ok(read) => {
                    *value = read;
                    return None;
                }
                Err(fault) => fault.inside(&format!(".{member}")),
            };
            if fault.is_unknown() {
                return Some(refused(fault.envelope("invalid_type", member)));
            }
            Some(super::invalid_type(fault.message(member)))
        })
}

/// The non-negative integer `value` is, also written as a whole float (`5.0`).
pub(super) fn whole(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|number| {
                number.fract() == 0.0 && (0.0..=9_007_199_254_740_992.0).contains(number)
            })
            .map(|number| number as u64)
    })
}

/// What a member inside a free JSON value of a request must be when it is there.
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Text,
    Flag,
    Count,
    /// A count that [`super::overrides::nonnegative_u64`] reads, so a whole float such as `5.0` is one.
    Limit,
    Number,
    Texts,
    Rows,
    Object,
}

/// Refuses a member of the free JSON `value` (called `at` in the message) that is there and cannot be read:
/// absent and null take the default, a value of another type is `invalid_type`, never the default.
pub(super) fn readable(value: &Value, at: &str, members: &[(&str, Kind)]) -> Result<(), String> {
    if value.is_null() {
        return Ok(());
    }
    let Some(object) = value.as_object() else {
        return Err(super::invalid_type(format!("{at} must be an object")));
    };
    for (member, kind) in members {
        let Some(value) = object.get(*member).filter(|value| !value.is_null()) else {
            continue;
        };
        if let (Kind::Texts, Some(items)) = (kind, value.as_array()) {
            if let Some(index) = items.iter().position(|item| !item.is_string()) {
                return Err(super::invalid_type(format!(
                    "{at}.{member}[{index}] must be a string"
                )));
            }
        }
        let (fits, wanted) = match kind {
            Kind::Text => (value.is_string(), "a string"),
            Kind::Flag => (value.is_boolean(), "a boolean"),
            Kind::Count => (value.as_u64().is_some(), "a non-negative integer"),
            Kind::Limit => (whole(value).is_some(), "a non-negative integer"),
            Kind::Number => (value.is_number(), "a number"),
            Kind::Texts => (value.is_array(), "a list of strings"),
            Kind::Rows => (
                value
                    .as_array()
                    .is_some_and(|items| items.iter().all(Value::is_object)),
                "a list of objects",
            ),
            Kind::Object => (value.is_object(), "an object"),
        };
        if !fits {
            let message = format!("{at}.{member} must be {wanted}");
            // A negative integer is of the right type and has a value that is not allowed.
            return Err(match kind {
                Kind::Count | Kind::Limit
                    if value.as_i64().is_some()
                        || value
                            .as_f64()
                            .is_some_and(|number| number.fract() == 0.0 && number < 0.0) =>
                {
                    super::invalid_argument(message)
                }
                _ => super::invalid_type(message),
            });
        }
    }
    Ok(())
}

/// Checks the members of the free JSON `object` (called `at`) that the type `name` declares, at any depth, as a
/// request's members are checked. Members the type does not have are the caller's to judge.
pub(super) fn declared(
    name: &str,
    object: &mut serde_json::Map<String, Value>,
    at: &str,
) -> Result<(), String> {
    let Some(fields) = catalogue().get(name).map(|shape| &shape["fields"]) else {
        return Ok(());
    };
    let at = at.strip_prefix("request.").unwrap_or(at);
    for (member, value) in object {
        let kind = &fields[member.as_str()]["type"];
        if value.is_null() || kind.is_null() {
            continue;
        }
        // The items of a list of a type's own values are checked by whoever reads them as such; that it is a list,
        // here.
        if kind["of"]["k"] == "type" {
            if kind["k"] == "list" && !value.is_array() {
                return Err(super::invalid_type(format!(
                    "{at}.{member} must be an array"
                )));
            }
            continue;
        }
        *value = walk_ref(kind, value.take(), Direction::Encode).map_err(|fault| {
            let fault = fault.inside(&format!(".{member}"));
            super::invalid_type(format!("{at}.{}", fault.message(at)))
        })?;
    }
    Ok(())
}

/// The members of a tool's descriptor that decide what may run, who is asked and what is masked. A descriptor
/// is free JSON to its request, so the walk of the request does not see them.
const TOOL_MEMBERS: [(&str, Kind); 22] = [
    ("name", Kind::Text),
    ("requires_approval", Kind::Flag),
    ("secret_inputs", Kind::Texts),
    ("raw_handles", Kind::Flag),
    ("exposed_to_model", Kind::Flag),
    ("read_only", Kind::Flag),
    ("mutates", Kind::Flag),
    ("parallel_safe", Kind::Flag),
    ("return_direct", Kind::Flag),
    ("staged", Kind::Flag),
    ("unfoldable", Kind::Flag),
    ("unfold_strategy", Kind::Text),
    ("requires_skill", Kind::Text),
    ("operation", Kind::Text),
    ("base_payload", Kind::Object),
    ("arguments_field", Kind::Text),
    ("result_text_field", Kind::Text),
    ("result_parts_field", Kind::Text),
    ("max_result_chars", Kind::Limit),
    ("entity_type", Kind::Text),
    ("inputSchema", Kind::Object),
    ("output_schema", Kind::Object),
];

/// Refuses a member of the tool descriptor `tool` (called `at`) that is there and cannot be read.
pub(super) fn tool(tool: &Value, at: &str) -> Result<(), String> {
    readable(tool, at, &TOOL_MEMBERS)
}

/// [`tool`] for the descriptors of the `member` list of a request, which must be a list.
pub(super) fn tools(request: &Value, member: &str) -> Result<(), String> {
    match request.get(member) {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .try_for_each(|(at, item)| tool(item, &format!("{member}[{at}]"))),
        Some(_) => Err(super::invalid_type(format!("{member} must be an array"))),
    }
}

/// Refuses what cannot be read inside the members of an agent's request that are free JSON to its type. Members of the
/// wrong type would otherwise be left out of the run, or a default would take their place. `delegation` and
/// `structured_output_schema` have error codes of their own and are checked where they are read.
///
/// With `empty_asks_for_nothing` an empty list or object of a member is read as not given, whatever its shape.
pub(super) fn agent_values(agent: &Value, empty_asks_for_nothing: bool) -> Result<(), String> {
    let present = |name: &str| {
        agent.get(name).filter(|value| {
            !(value.is_null()
                || empty_asks_for_nothing && (**value == json!({}) || **value == json!([])))
        })
    };
    let wrong = |message: String| Err(super::invalid_type(message));
    // The values of `delegation` are checked where the run reads them, with that refusal's own code.
    if let Some(members) = agent.get("delegation").and_then(Value::as_object) {
        let declared = &crate::engine::subagents::DELEGATION_MEMBERS;
        if let Some(name) = members.keys().find(|key| !declared.contains(&key.as_str())) {
            return Err(refused(unknown_option(name, "delegation", Some(declared))));
        }
    }
    if present("model_config").is_some_and(|value| !value.is_object()) {
        return wrong("model_config must be an object".into());
    }
    for list in [
        "tools",
        "workflows",
        "context_tools",
        "host_subagents",
        "context_host_entries",
    ] {
        let Some(value) = present(list) else {
            continue;
        };
        // An empty object of host children asks for nothing.
        if list == "host_subagents" && *value == json!({}) {
            continue;
        }
        let Some(items) = value.as_array() else {
            return wrong(format!("{list} must be an array"));
        };
        for (index, item) in items.iter().enumerate() {
            let at = format!("{list}[{index}]");
            if !item.is_object() {
                return wrong(format!("{at} must be an object"));
            }
            if list == "context_host_entries" {
                readable(item, &at, &[("key", Kind::Text), ("text", Kind::Text)])?;
            } else {
                readable(item, &at, &[("name", Kind::Text)])?;
                tool(item, &at)?;
            }
        }
    }
    if let Some(value) = present("host_persistence") {
        match value {
            Value::Bool(_) => {}
            Value::Object(_) => {
                readable(value, "host_persistence", &[("hooks", Kind::Texts)])?;
            }
            _ => return wrong("host_persistence must be a boolean or an object".into()),
        }
    }
    subagent_values(agent, "")
}

/// [`agent_values`] for the models and children of the sub-agent definitions of `agent`, at any depth.
fn subagent_values(agent: &Value, at: &str) -> Result<(), String> {
    let Some(value) = agent.get("subagents").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let Some(children) = value.as_array() else {
        return Err(super::invalid_type(format!(
            "{at}subagents must be an array"
        )));
    };
    for (index, child) in children.iter().enumerate() {
        let at = format!("{at}subagents[{index}]");
        if !child.is_object() {
            return Err(super::invalid_type(format!("{at} must be an object")));
        }
        if child
            .get("model")
            .is_some_and(|model| !model.is_null() && !model.is_string() && !model.is_object())
        {
            return Err(super::invalid_type(format!(
                "{at}.model must be a string or an object"
            )));
        }
        subagent_values(child, &format!("{at}."))?;
    }
    Ok(())
}

/// [`shape`] for the request text of an operation or entry point.
pub(super) fn request(name: &str, text: &str) -> Result<Value, String> {
    #[cfg(test)]
    WALKS.with(|walks| walks.set(walks.get() + 1));
    shape(name, super::parse_request_json(text)?)
}

// How often this thread has read a request text here: a test tells with it that a refused request was not read.
#[cfg(test)]
thread_local!(static WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

/// The request text a trace shows: the request as Rust takes it, or the text as given when it takes none.
pub(super) fn traced<'a>(name: &str, text: &'a str) -> Cow<'a, str> {
    match request(name, text) {
        Ok(value) => Cow::Owned(value.to_string()),
        Err(_) => Cow::Borrowed(text),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    fn call(op: &str, payload: &str) -> Value {
        serde_json::from_str(&super::super::ish_invoke_json_from_host(op, payload)).unwrap()
    }

    /// A step from a schema to one below it.
    #[derive(Clone)]
    enum Step {
        Member(String),
        Item,
        Value,
        Variant(&'static str, usize),
    }

    fn resolved<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
        match schema["$ref"].as_str() {
            Some(name) => &root["$defs"][name.trim_start_matches("#/$defs/")],
            None => schema,
        }
    }

    /// The smallest value of the schema: its required members only.
    fn sample(schema: &Value, root: &Value) -> Value {
        let schema = resolved(schema, root);
        for union in ["oneOf", "anyOf"] {
            if let Some(variants) = schema[union].as_array() {
                return sample(&variants[0], root);
            }
        }
        if let Some(value) = schema.get("const").or_else(|| schema["enum"].get(0)) {
            return value.clone();
        }
        let kind = schema["type"].as_str().or_else(|| {
            let kinds = schema["type"].as_array()?;
            kinds
                .iter()
                .filter_map(Value::as_str)
                .find(|kind| *kind != "null")
        });
        match kind {
            Some("object") => Value::Object(
                schema["required"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|key| (key.to_owned(), sample(&schema["properties"][key], root)))
                    .collect(),
            ),
            Some("array") => json!([]),
            Some("integer" | "number") => json!(1),
            Some("boolean") => json!(true),
            _ => json!("x".repeat(schema["minLength"].as_u64().unwrap_or(1).max(1) as usize)),
        }
    }

    /// The paths of the members with a `default`, at any depth.
    fn defaulted<'a>(
        schema: &'a Value,
        root: &'a Value,
        path: &mut Vec<Step>,
        seen: &mut Vec<&'a str>,
        found: &mut Vec<Vec<Step>>,
    ) {
        if let Some(name) = schema["$ref"].as_str() {
            if !seen.contains(&name) {
                seen.push(name);
                defaulted(resolved(schema, root), root, path, seen, found);
                seen.pop();
            }
            return;
        }
        let mut below = |step: Step, schema: &'a Value, path: &mut Vec<Step>| {
            path.push(step);
            defaulted(schema, root, path, seen, found);
            path.pop();
        };
        for union in ["oneOf", "anyOf"] {
            for (at, variant) in schema[union].as_array().into_iter().flatten().enumerate() {
                below(Step::Variant(union, at), variant, path);
            }
        }
        if schema["items"].is_object() {
            below(Step::Item, &schema["items"], path);
        }
        if schema["additionalProperties"].is_object() {
            below(Step::Value, &schema["additionalProperties"], path);
        }
        for (key, property) in schema["properties"].as_object().into_iter().flatten() {
            below(Step::Member(key.clone()), property, path);
        }
        for (key, property) in schema["properties"].as_object().into_iter().flatten() {
            if property.get("default").is_some() {
                let mut path = path.clone();
                path.push(Step::Member(key.clone()));
                found.push(path);
            }
        }
    }

    /// The value that has `leaf` (or nothing) at the end of `path`.
    fn around(schema: &Value, root: &Value, path: &[Step], leaf: Option<&Value>) -> Value {
        let schema = resolved(schema, root);
        match &path[0] {
            Step::Variant(union, at) => around(&schema[*union][*at], root, &path[1..], leaf),
            Step::Item => json!([around(&schema["items"], root, &path[1..], leaf)]),
            Step::Value => {
                json!({"k": around(&schema["additionalProperties"], root, &path[1..], leaf)})
            }
            Step::Member(key) => {
                let mut value = sample(schema, root);
                if !value.is_object() {
                    value = json!({});
                }
                let members = value.as_object_mut().unwrap();
                if path.len() > 1 {
                    let below = around(&schema["properties"][key], root, &path[1..], leaf);
                    members.insert(key.clone(), below);
                } else if let Some(leaf) = leaf {
                    members.insert(key.clone(), leaf.clone());
                } else {
                    members.remove(key);
                }
                value
            }
        }
    }

    /// A reader supplies the value of a member with a `default`, so no walk refuses a request for leaving it out
    /// or for giving null.
    #[test]
    fn a_member_with_a_default_is_taken_when_it_is_absent_and_when_it_is_null() {
        let catalogue = super::super::abi_operation_schemas();
        let mut failures = Vec::new();
        let mut checked = 0;
        for (operation, entry) in catalogue["operations"].as_object().unwrap() {
            let root = &entry["request_schema"];
            let mut found = Vec::new();
            defaulted(root, root, &mut Vec::new(), &mut Vec::new(), &mut found);
            for path in found {
                checked += 1;
                for leaf in [None, Some(Value::Null)] {
                    let request = around(root, root, &path, leaf.as_ref()).to_string();
                    if let Err(error) = super::request(operation, &request) {
                        failures.push(format!("{operation} {request}: {error}"));
                    }
                }
            }
        }
        assert!(checked > 100, "{checked}");
        assert_eq!(failures, Vec::<String>::new());
    }

    #[test]
    fn an_entry_walks_the_request_by_the_type_of_its_operation() {
        let refused = call("a2a.create", r#"{"max_mesages":5}"#);
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        assert_eq!(refused["error"], "unknown option 'max_mesages'");
        // an unset member is left out before the operation reads it
        assert_eq!(call("a2a.create", r#"{"max_messages":null}"#)["ok"], true);
        // the calls of the core are not a host's
        let own = super::super::ish_invoke_json("a2a.create", r#"{"max_mesages":5}"#);
        assert!(own.contains(r#""ok":true"#), "{own}");
    }

    #[test]
    fn a_member_of_the_wrong_type_is_refused_and_never_read_as_unset() {
        // from a host, by the walk
        let host = call("crypto.sha256", r#"{"text":5}"#);
        assert_eq!(host["ok"], false, "{host}");
        assert_eq!(host["code"], "invalid_type", "{host}");
        assert_eq!(
            host["details"]["message"], "text must be a string",
            "{host}"
        );
        // from a model that has the operation as a tool, where nothing walks the arguments
        for (op, payload) in [
            ("crypto.sha256", r#"{"text":5}"#),
            (
                "runner.checkpoint.validate_controls",
                r#"{"resume_checkpoint":"true"}"#,
            ),
            ("sandbox.create", r#"{"isolated":"yes"}"#),
        ] {
            let tool: Value =
                serde_json::from_str(&super::super::ish_invoke_json_as_tool(op, payload)).unwrap();
            assert_eq!(tool["code"], "invalid_type", "{op}: {tool}");
        }
        // and by the handler itself
        let own: Value = serde_json::from_str(&super::super::ish_invoke_json(
            "crypto.sha256",
            r#"{"text":5}"#,
        ))
        .unwrap();
        assert_eq!(own["code"], "invalid_type", "{own}");
    }

    #[test]
    fn a_host_cannot_open_a_sandbox_with_a_member_it_does_not_have() {
        // `root` is no member of the request (`root_dir` is): refused, not dropped for the default folder.
        let refused = call("sandbox.create", r#"{"root":"/nowhere"}"#);
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        assert_eq!(refused["error"], "unknown option 'root'", "{refused}");
    }

    #[test]
    fn a_request_over_the_byte_limit_is_refused_before_it_is_read() {
        let artifact = crate::eval_diff::MAX_EVAL_ARTIFACT_JSON_BYTES;
        for (op, limit) in [
            ("sandbox.wasm.execute", 34 * 1024 * 1024),
            ("eval.diff", artifact * 4 + 4 * 1024),
            ("eval.quality_gate", artifact + 128 * 1024),
            ("eval.aggregate_by_tag", artifact + 128 * 1024),
        ] {
            // Not JSON, and it mentions a handle: whatever read it would say so or walk it.
            let mut text = String::from(r#"{"handle":"#);
            text.push_str(&"x".repeat(limit + 1 - text.len()));
            let walks = super::WALKS.with(std::cell::Cell::get);
            let refused = call(op, &text);
            assert_eq!(
                refused["error"],
                format!("{op} request exceeds {limit} bytes"),
                "{refused}"
            );
            assert_eq!(super::WALKS.with(std::cell::Cell::get), walks, "{op}");
        }
        // one that is read is counted
        let walks = super::WALKS.with(std::cell::Cell::get);
        call("eval.diff", "{}");
        assert_eq!(super::WALKS.with(std::cell::Cell::get), walks + 1);
    }

    #[test]
    fn what_cannot_be_read_inside_a_free_value_is_refused_not_defaulted() {
        let bus = super::super::ish_invoke_json("events.create", "{}");
        let bus: Value = serde_json::from_str(&bus).unwrap();
        let bus = bus["data"]["handle"].as_str().unwrap().to_owned();
        let case = json!({"input": "x", "id": "a"});
        for (op, payload) in [
            (
                "eval.case",
                json!({"case": case, "agent_result": {"content": 5}}),
            ),
            (
                "eval.case",
                json!({"case": case, "agent_result": {"total_tokens": "9"}}),
            ),
            (
                "eval.case",
                json!({"case": {"expected_tools": "search"}, "agent_result": {}}),
            ),
            ("eval.aggregate", json!({"results": [{"passed": "yes"}]})),
            (
                "eval.format_scoreboard",
                json!({"suite": {"results": [{"passed": 1}]}}),
            ),
            (
                "events.tool_action",
                json!({"handle": bus, "name": "send_message",
                                          "arguments": {"recipient": "a", "message": 5}}),
            ),
            (
                "agent.configuration",
                json!({"agent": {"name": "a", "timeout": "5"}}),
            ),
        ] {
            let out = super::super::ish_invoke_json(op, &payload.to_string());
            let out: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(out["code"], "invalid_type", "{op} {payload}: {out}");
        }
        // nested in a declared member, from a model that has the operation as a tool
        let tool = super::super::ish_invoke_json_as_tool(
            "security.check_domain",
            r#"{"url":"https://a.example","allowed_domains":["a.example",5]}"#,
        );
        let tool: Value = serde_json::from_str(&tool).unwrap();
        assert_eq!(tool["code"], "invalid_type", "{tool}");
        assert_eq!(
            tool["details"]["message"], "allowed_domains[1] must be a string",
            "{tool}"
        );
        // and from a host: an allow list with an entry that cannot be read is no shorter list, and no empty one
        for payload in [
            r#"{"url":"https://a.example","allowed_domains":["a.example",5]}"#,
            r#"{"url":"https://a.example","allowed_domains":[5],"default_allow":true}"#,
            r#"{"url":"https://a.example","allowed_domains":"a.example","default_allow":true}"#,
            r#"{"url":"https://a.example","allowed_domains":[],"default_allow":"yes"}"#,
            r#"{"url":5,"allowed_domains":[],"default_allow":true}"#,
        ] {
            let host = call("security.check_domain", payload);
            assert_eq!(host["code"], "invalid_type", "{payload}: {host}");
        }
    }

    #[test]
    fn only_declared_unset_members_are_left_out() {
        let shaped = super::request(
            "agent.run",
            r#"{"model":"","instructions":null,"user_prompt":"x"}"#,
        );
        assert_eq!(shaped.unwrap(), json!({"user_prompt": "x"}));
        let composed = super::request(
            "agent.request.compose",
            r#"{"request":{"model":"","max_turns":null}}"#,
        );
        assert_eq!(composed.unwrap(), json!({"request": {}}));
        let layers = super::request(
            "agent.request.layer",
            r#"{"layers":[{"context_prompt":"x"},{"context_prompt":"","model":null},null]}"#,
        );
        assert_eq!(
            layers.unwrap(),
            json!({"layers": [{"context_prompt": "x"}, {}, null]})
        );
        // a whole number of a float member is spelled as a float
        let timed = super::request("agent.run", r#"{"timeout":30}"#).unwrap();
        assert_eq!(timed.to_string(), r#"{"timeout":30.0}"#);
    }

    #[test]
    fn a_member_an_agent_does_not_declare_is_refused_at_the_top_on_every_way_in() {
        for (operation, payload) in [
            ("agent.run", r#"{"user_prompt":"x","max_turn":3}"#),
            ("agent.request.compose", r#"{"request":{"max_turn":3}}"#),
            ("agent.options.validate", r#"{"options":{"max_turn":3}}"#),
            (
                "agent.configuration",
                r#"{"agent":{"name":"a","max_turn":3}}"#,
            ),
            (
                "agent.configuration",
                r#"{"agent":{"subagents":[{"max_turn":3}]}}"#,
            ),
            ("agent.host_runner.prepare", r#"{"config":{"max_turn":3}}"#),
            (
                "subagent.definition.normalize",
                r#"{"definition":{"max_turn":3}}"#,
            ),
        ] {
            let refused = super::request(operation, payload).unwrap_err();
            assert!(
                refused.contains("unknown option 'max_turn'"),
                "{operation}: {refused}"
            );
        }
        // a layer is of any operation's request: the run refuses the name, and a nested one is refused at once
        let merged = super::request(
            "agent.request.layer",
            r#"{"layers":[{"handle":"h","key":"k"}]}"#,
        );
        assert_eq!(
            merged.unwrap(),
            json!({"layers": [{"handle": "h", "key": "k"}]})
        );
        let nested = r#"{"layers":[{"subagents":[{"name":"a","description":"d","max_turn":1}]}]}"#;
        assert!(super::request("agent.request.layer", nested).is_err());
        // what only the wire has: the host's callbacks and the stream of a run
        let wire = r#"{"user_prompt":"x","stream_handle":"s","persistence_hooks":["end_trace"]}"#;
        assert!(super::request("agent.run", wire).is_ok());
    }

    /// A request is closed: every operation of the catalogue, and every entry point that takes a request, refuses a
    /// member its request does not declare. An operation added with an open request fails here.
    #[test]
    fn every_operation_refuses_a_member_its_request_does_not_declare() {
        let operations = super::super::abi_operation_schemas()["operations"]
            .as_object()
            .unwrap();
        assert!(operations.len() > 500, "{}", operations.len());
        let entries = super::super::extra_members::entry_points()["entry_points"]
            .as_object()
            .unwrap();
        let mut taken = Vec::new();
        for name in operations.keys() {
            let answer = call(name, r#"{"zz_undeclared":1}"#);
            if answer["code"] != "invalid_argument"
                || answer["error"] != "unknown option 'zz_undeclared'"
            {
                taken.push(format!("{name}: {answer}"));
            }
        }
        for name in entries.keys() {
            match super::request(name, r#"{"zz_undeclared":1}"#) {
                Err(refused) if refused.contains("unknown option 'zz_undeclared'") => {}
                answer => taken.push(format!("{name}: {answer:?}")),
            }
        }
        assert!(
            taken.is_empty(),
            "{} take it:\n{}",
            taken.len(),
            taken.join("\n")
        );
    }

    #[test]
    fn a_name_a_host_does_not_declare_refuses_the_call_wherever_it_is() {
        let layers = json!({"layers": [{"a": 1}, {"\u{0}undeclared": ["bogus", "other"]}]});
        let refused = call("agent.request.layer", &layers.to_string());
        assert_eq!(refused["error"], "unknown option 'bogus'", "{refused}");
        let question = json!([{"name": "f", "given": true, "\u{0}undeclared": ["modle"]}]);
        let refused = super::undeclared_in(&question.to_string()).unwrap();
        assert_eq!(refused["error"], "unknown option 'modle'", "{refused}");
        let result = json!({"content": "x", "\u{0}undeclared": ["modle"]});
        let report = super::undeclared_report(&result.to_string()).unwrap();
        let report: Value = serde_json::from_str(&report).unwrap();
        assert_eq!(report["message"], "unknown option 'modle'", "{report}");
        assert_eq!(report["code"], "invalid_argument", "{report}");
        assert!(super::undeclared_report(r#"{"content":"x"}"#).is_none());
    }
}

#[cfg(test)]
#[test]
fn a_whole_number_written_as_a_float_is_the_integer() {
    let request = shape("bm25.search", json!({"handle": "h", "top_k": 5.0})).unwrap();
    assert_eq!(request["top_k"].as_u64(), Some(5));
    let refusal = shape("bm25.search", json!({"handle": "h", "top_k": 5.5})).unwrap_err();
    assert!(refusal.ends_with("top_k must be an integer"), "{refusal}");
}

/// What the walk of a request cannot see, inside free JSON or below zero: refused all the same, never dropped
/// from a list or replaced by a default.
#[cfg(test)]
#[test]
fn a_value_inside_free_json_that_cannot_be_read_is_refused() {
    for (operation, request, says) in [
        (
            "agent.run",
            json!({"tools": [{"name": "t", "secret_inputs": ["a", 7]}]}),
            "tools[0].secret_inputs[1] must be a string",
        ),
        (
            "agent.run",
            json!({"tools": [{"name": "t", "requires_approval": "yes"}]}),
            "tools[0].requires_approval must be a boolean",
        ),
        (
            "agent.run",
            json!({"host_subagents": [{"name": "a", "requires_approval": 1}]}),
            "host_subagents[0].requires_approval must be a boolean",
        ),
        ("agent.run", json!({"tools": {}}), "tools must be an array"),
        (
            "env.verify",
            json!({"file_hashes": {"a.txt": 7}}),
            "file_hashes.a.txt must be a string",
        ),
        (
            "env.verify",
            json!({"file_hashes": ["a.txt"]}),
            "file_hashes must be an object",
        ),
        (
            "id.generate",
            json!({"hex_chars": -1}),
            "hex_chars must be a non-negative integer",
        ),
    ] {
        let answer: Value =
            serde_json::from_str(&super::ish_invoke_json(operation, &request.to_string())).unwrap();
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(error.ends_with(says), "{operation} {request}: {answer}");
    }
}

/// The members a run or an evaluation reads out of free JSON, and the handles it names: a wrong type is
/// `invalid_type` and says where, a wrong value is `invalid_argument`, and no refusal repeats the value.
#[cfg(test)]
#[test]
fn a_wrong_type_is_invalid_type_and_a_wrong_value_invalid_argument() {
    let run = |member: &str, value: Value| {
        let mut request = json!({"user_prompt": "x"});
        request[member] = value;
        request
    };
    let model = |member: &str, value: Value| {
        let mut config = json!({"model": "gpt-4o-mini"});
        config[member] = value;
        run("model_config", config)
    };
    let policy = json!({"rules": [], "default_mode": "allow", "mask_pii": "secret-text"});
    for (operation, request, code, says) in [
        (
            "agent.run",
            model("store", json!("true")),
            "invalid_type",
            "model_config.store must be a boolean",
        ),
        (
            "agent.run",
            model("temperature", json!("secret-text")),
            "invalid_type",
            "model_config.temperature must be a number",
        ),
        (
            "agent.run",
            model("prompt_cost_per_million_tokens", json!("3")),
            "invalid_type",
            "model_config.prompt_cost_per_million_tokens must be a number",
        ),
        (
            "agent.run",
            model("timeout", json!(-1)),
            "invalid_argument",
            "timeout must be a positive finite number",
        ),
        (
            "agent.run",
            run("memory_handle", json!(true)),
            "invalid_type",
            "memory_handle must be a string",
        ),
        (
            "agent.run",
            run("sandbox_handle", json!(5)),
            "invalid_type",
            "sandbox_handle must be a string",
        ),
        (
            "agent.run",
            run("data_plane_policy", json!(5)),
            "invalid_type",
            "data_plane_policy must be an object",
        ),
        (
            "agent.run",
            run("data_plane_policy", policy),
            "invalid_type",
            "data_plane_policy.mask_pii must be a boolean",
        ),
        (
            "eval.suite",
            json!({"cases": [{"id": "a", "expected": "secret-text"}]}),
            "invalid_type",
            "cases[0].expected must be an object",
        ),
    ] {
        let answer = super::ish_invoke_json_from_host(operation, &request.to_string());
        assert!(!answer.contains("secret-text"), "{answer}");
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["code"], code, "{operation} {request}: {answer}");
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(error.ends_with(says), "{operation} {request}: {answer}");
    }
    let permissions: Value =
        serde_json::from_str(&super::ish_invoke_json("permissions.create", "{}")).unwrap();
    let request = json!({"handle": permissions["data"]["handle"], "tool_name": "bash", "input_payload": "secret-text"});
    let answer: Value = serde_json::from_str(&super::ish_invoke_json_from_host(
        "permissions.check_tool_call",
        &request.to_string(),
    ))
    .unwrap();
    assert_eq!(answer["code"], "invalid_type", "{answer}");
    assert_eq!(
        super::without_values(r#"invalid type: string "a, expected b", expected a boolean"#),
        "invalid type: string, expected a boolean"
    );
    assert_eq!(
        super::without_values("unknown variant `sk-live`, expected `a` or `b` at line 1"),
        "unknown variant, expected `a` or `b` at line 1"
    );
}

/// Free members of an agent's request, where a value of the wrong type would be dropped or end without a code.
#[cfg(test)]
#[test]
fn a_free_member_of_an_agent_that_cannot_be_read_is_refused() {
    let tool = |member: &str, value: Value| {
        let mut tool = json!({"name": "t", "operation": "crypto.sha256"});
        tool[member] = value;
        json!({"tools": [tool]})
    };
    for (agent, says) in [
        (
            json!({"model_config": "secret-text"}),
            "model_config must be an object",
        ),
        (
            tool("max_result_chars", json!("secret-text")),
            "tools[0].max_result_chars must be a non-negative integer",
        ),
        (
            tool("base_payload", json!("secret-text")),
            "tools[0].base_payload must be an object",
        ),
        (
            tool("arguments_field", json!(7)),
            "tools[0].arguments_field must be a string",
        ),
        (
            tool("result_text_field", json!(7)),
            "tools[0].result_text_field must be a string",
        ),
        (
            tool("result_parts_field", json!(7)),
            "tools[0].result_parts_field must be a string",
        ),
        (
            tool("entity_type", json!(7)),
            "tools[0].entity_type must be a string",
        ),
        (
            tool("inputSchema", json!(7)),
            "tools[0].inputSchema must be an object",
        ),
        (
            tool("output_schema", json!(7)),
            "tools[0].output_schema must be an object",
        ),
        (
            tool("operation", json!(7)),
            "tools[0].operation must be a string",
        ),
        (tool("name", json!(7)), "tools[0].name must be a string"),
        (
            json!({"tools": ["secret-text"]}),
            "tools[0] must be an object",
        ),
        (
            json!({"workflows": "secret-text"}),
            "workflows must be an array",
        ),
        (json!({"workflows": [7]}), "workflows[0] must be an object"),
        (
            json!({"context_tools": [{"name": "t", "mutates": "secret-text"}]}),
            "context_tools[0].mutates must be a boolean",
        ),
        (
            json!({"context_host_entries": [{"key": 7, "text": "t"}]}),
            "context_host_entries[0].key must be a string",
        ),
        (
            json!({"host_persistence": "secret-text"}),
            "host_persistence must be a boolean or an object",
        ),
        (
            json!({"host_persistence": {"hooks": "secret-text"}}),
            "host_persistence.hooks must be a list of strings",
        ),
        (
            json!({"subagents": [{"name": "s", "subagents": [{"name": "q", "model": 7}]}]}),
            "subagents[0].subagents[0].model must be a string or an object",
        ),
        (
            json!({"subagents": [{"name": "s", "subagents": [7]}]}),
            "subagents[0].subagents[0] must be an object",
        ),
    ] {
        let mut run = agent.clone();
        run["user_prompt"] = json!("hi");
        for (operation, request) in [
            ("agent.run", run),
            ("agent.options.validate", json!({"options": agent})),
        ] {
            let answer = super::ish_invoke_json_from_host(operation, &request.to_string());
            assert!(!answer.contains("secret-text"), "{answer}");
            let answer: Value = serde_json::from_str(&answer).unwrap();
            assert_eq!(
                answer["code"], "invalid_type",
                "{operation} {request}: {answer}"
            );
            let error = answer["error"].as_str().unwrap_or_default();
            assert!(error.ends_with(says), "{operation} {request}: {answer}");
        }
    }
    for options in [json!(5), json!("secret-text")] {
        let request = json!({"options": options});
        let answer =
            super::ish_invoke_json_from_host("agent.options.validate", &request.to_string());
        assert!(answer.contains("options must be an object"), "{answer}");
        assert!(answer.contains("invalid_type"), "{answer}");
    }
}
