//! `extra`: members the schema does not know, sent beside the known ones (design 0.2.0, one rule for every SDK).
//!
//! A request object whose schema is open (no `additionalProperties: false`) may carry an `extra` object. Before the
//! request is checked, Rust writes each key of `extra` into the object beside its known members and removes `extra`
//! itself; a key that is already a member (known by the schema or present in the call) is an `invalid_argument` naming
//! it. The rule is read from the operation's request schema, so no type is listed here, and it applies at any depth
//! (a nested open object, the items of a list). The SDKs send `extra` as given and never merge it themselves.

use serde_json::{Map, Value};

/// The `properties` of a schema node, with every `$ref`, `anyOf`, `oneOf` and `allOf` branch folded in.
struct Shape<'a> {
    properties: Vec<(&'a String, &'a Value)>,
    items: Vec<&'a Value>,
    /// An object with named members whose schema does not close it.
    open: bool,
    /// A model configuration.
    model_config: bool,
}

pub(super) fn resolve<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    let mut node = schema;
    for _ in 0..16 {
        let Some(reference) = node.get("$ref").and_then(Value::as_str) else {
            break;
        };
        let Some(target) = reference
            .strip_prefix('#')
            .and_then(|pointer| root.pointer(pointer))
        else {
            break;
        };
        node = target;
    }
    node
}

fn shape<'a>(root: &'a Value, schema: &'a Value, into: &mut Shape<'a>, depth: usize) {
    if depth > 16 {
        return;
    }
    if schema.get("$ref").and_then(Value::as_str) == Some("#/$defs/ModelConfig") {
        into.model_config = true;
    }
    let node = resolve(root, schema);
    if let Some(properties) = node.get("properties").and_then(Value::as_object) {
        into.properties.extend(properties.iter());
        if node.get("additionalProperties") != Some(&Value::Bool(false)) {
            into.open = true;
        }
    }
    if let Some(items) = node.get("items") {
        into.items.push(items);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        for branch in node
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            shape(root, branch, into, depth + 1);
        }
    }
}

fn fold_node(
    op: &str,
    root: &Value,
    schema: &Value,
    value: &mut Value,
    path: &str,
    depth: usize,
) -> Result<(), String> {
    // Only an object or a list can hold an `extra`: no schema is read for a scalar.
    if depth > 32 || !matches!(value, Value::Object(_) | Value::Array(_)) {
        return Ok(());
    }
    let mut known = Shape {
        properties: Vec::new(),
        items: Vec::new(),
        open: false,
        model_config: false,
    };
    shape(root, schema, &mut known, 0);
    // A model configuration keeps its `extra` until the run reads it: the keys a caller put there are not members
    // Rust knows, and an unknown member is refused (`host_argument_checks::model_config_members`).
    if known.model_config {
        return Ok(());
    }
    match value {
        Value::Object(object) => {
            if known.open {
                take_extra(op, object, &known, path)?;
            }
            for (name, property) in &known.properties {
                if let Some(member) = object.get_mut(*name) {
                    let inner = format!("{path}.{name}");
                    fold_node(op, root, property, member, &inner, depth + 1)?;
                }
            }
        }
        Value::Array(list) => {
            for (index, item) in list.iter_mut().enumerate() {
                for schema in &known.items {
                    let inner = format!("{path}[{index}]");
                    fold_node(op, root, schema, item, &inner, depth + 1)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn take_extra(
    op: &str,
    object: &mut Map<String, Value>,
    known: &Shape,
    path: &str,
) -> Result<(), String> {
    let declares = |member: &str| known.properties.iter().any(|(name, _)| *name == member);
    flatten(op, object, &declares, path)
}

/// Write the keys of `object.extra` beside its members and remove `extra`. `declares` says which names are members
/// of the object's type; a key that is one, or that the object already holds, is refused.
pub(super) fn flatten(
    op: &str,
    object: &mut Map<String, Value>,
    declares: &dyn Fn(&str) -> bool,
    path: &str,
) -> Result<(), String> {
    let extra = match object.remove("extra") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Object(extra)) => extra,
        Some(_) => {
            let at = match path.strip_prefix("request") {
                Some(rest) => rest.trim_start_matches('.'),
                None => path,
            };
            let dot = if at.is_empty() { "" } else { "." };
            return Err(super::invalid_type(format!(
                "{at}{dot}extra must be an object"
            )));
        }
    };
    // `extra` is itself a member name only on a type that declares it; then it is not ours to fold.
    if declares("extra") {
        object.insert("extra".into(), Value::Object(extra));
        return Ok(());
    }
    for (key, value) in extra {
        if declares(&key) || object.contains_key(&key) {
            return Err(super::invalid_argument(format!(
                "{op} extra member '{key}' collides with the member '{key}' of {path}"
            )));
        }
        object.insert(key, value);
    }
    Ok(())
}

pub(super) fn entry_points() -> &'static Value {
    static SPEC: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    SPEC.get_or_init(|| {
        serde_json::from_str(include_str!("../../schemas/host-callbacks.json"))
            .expect("embedded host callback spec must be valid JSON")
    })
}

#[cfg(test)]
thread_local! {
    /// The names `fold_entry` was called with on this thread (tests prove each entry reaches it).
    pub(super) static FOLDED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Write the `extra` members of `args` (at any depth) beside the known ones, per the request schema of `op`. An
/// operation without a catalogued schema, or a payload that is not an object, is left alone.
pub(super) fn fold(op: &str, args: &mut Value) -> Result<(), String> {
    fold_entry(op, args)
}

/// [`fold`] for a request named by an operation of the catalog or by an entry point of host-callbacks.json
/// (`ish_ffi_workflow_graph_run`, `ish_ffi_http_server_open`, ...). Every entry that takes a request calls this one
/// function (directly or through [`parse_entry_request`]).
pub(super) fn fold_entry(name: &str, args: &mut Value) -> Result<(), String> {
    #[cfg(test)]
    FOLDED.with(|log| log.borrow_mut().push(name.to_string()));
    let op = name;
    let schema = super::abi_operation_schemas()
        .get("operations")
        .and_then(|operations| operations.get(op))
        .and_then(|entry| entry.get("request_schema"))
        .or_else(|| {
            entry_points()
                .get("entry_points")
                .and_then(|entries| entries.get(op))
                .and_then(|entry| entry.get("request_schema"))
        });
    let Some(schema) = schema else {
        return Ok(());
    };
    // What `model.provider.normalize` takes is one model configuration, flat: it keeps its `extra`, as every
    // configuration does, so that its answer (and the trace of it) holds those keys under `extra`.
    if !args.is_object() || op == "model.provider.normalize" {
        return Ok(());
    }
    fold_node(op, schema, schema, args, "request", 0)
}

/// Parse the request text of an entry and fold its `extra` members.
pub(super) fn parse_entry_request(entry: &str, text: &str) -> Result<Value, String> {
    let mut request = super::request_walk::request(entry, text)?;
    fold_entry(entry, &mut request)?;
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn code(error: &str) -> String {
        super::super::error_envelope(error.to_string())["code"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    /// `plan.update` holds open nested objects (its steps); its request itself is closed, as every request is.
    fn steps(step: serde_json::Value) -> serde_json::Value {
        json!({"handle": "h", "steps": [step]})
    }

    #[test]
    fn extra_members_are_written_beside_the_known_ones() {
        let mut args = steps(json!({"id": "s1", "extra": {"vendor_flag": true}}));
        fold("plan.update", &mut args).unwrap();
        assert_eq!(args, steps(json!({"id": "s1", "vendor_flag": true})));
        // No `extra`, or a null one: nothing changes.
        let mut plain = steps(json!({"id": "s1", "extra": null}));
        fold("plan.update", &mut plain).unwrap();
        assert_eq!(plain, steps(json!({"id": "s1"})));
    }

    #[test]
    fn a_key_that_is_already_a_member_is_refused_by_name() {
        for step in [
            json!({"id": "s1", "extra": {"id": "other"}}),
            json!({"title": "t", "extra": {"title": "u"}}),
        ] {
            let mut args = steps(step);
            let error = fold("plan.update", &mut args).unwrap_err();
            assert_eq!(code(&error), "invalid_argument", "{error}");
            assert!(error.contains("collides"), "{error}");
        }
        let mut args = steps(json!({"id": "s1", "extra": {"id": 1}}));
        assert!(fold("plan.update", &mut args).unwrap_err().contains("'id'"));
    }

    #[test]
    fn extra_must_be_an_object() {
        let mut args = steps(json!({"id": "s1", "extra": 3}));
        let error = fold("plan.update", &mut args).unwrap_err();
        assert_eq!(code(&error), "invalid_type");
        assert!(error.contains("extra must be an object"), "{error}");
    }

    #[test]
    fn extra_folds_at_any_depth() {
        // The agent request holds open nested objects (tool descriptors); its model configuration keeps its `extra`
        // for the run, which tells the keys a caller put there from unknown members.
        let mut args = json!({
            "model_config": {"provider": "openai", "extra": {"x_vendor": 1}},
            "tools": [{"name": "t", "extra": {"x_tool": 2}}],
        });
        fold("agent.run", &mut args).unwrap();
        assert_eq!(args["model_config"]["extra"]["x_vendor"], 1, "{args}");
        assert_eq!(args["tools"][0]["x_tool"], 2, "{args}");
        assert!(args["tools"][0].get("extra").is_none(), "{args}");
    }

    #[test]
    fn a_closed_type_is_left_alone() {
        let mut args = json!({"handle": "h", "extra": {"a": 1}});
        // workflow.graph.build is closed: `extra` stays as the unknown member it is.
        fold("workflow.graph.build", &mut args).unwrap();
        assert!(args.get("extra").is_some());
    }
}
