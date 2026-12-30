//! The workflow graph builder and the condition builder, held in Rust.
//!
//! A host used to keep the graph definition itself (nodes, edges, parallel and conditional edges,
//! reducers, options) and each SDK built it with its own rules (what replaces, what appends, which
//! default a node's handler gets, what a null condition value means). Rust owns the draft now: the host
//! creates one (`workflow.graph.create`), adds to it with `workflow.graph.add_node`, `add_edge`,
//! `add_parallel`, `add_conditional`, `set_reducer` and `configure`, and reads the normalized definition
//! with `workflow.graph.build`; `workflow.graph.validate` accepts the draft's handle. The host keeps only
//! the table from a node's handler name to its callable. `workflow.condition.build` builds a predicate.

use super::handles::UniversalHandleRegistry;
use super::host_wire_shape::{refusal, unknown_option};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// The members a node may carry (the `GraphNode` schema).
const NODE_MEMBERS: [&str; 10] = [
    "id",
    "kind",
    "handler",
    "output_key",
    "items_path",
    "max_concurrency",
    "max_visits",
    "requires_approval",
    "compensate",
    "join",
];
const NODE_KINDS: [&str; 2] = ["step", "map_fan_out"];
const REDUCERS: [&str; 6] = ["replace", "append", "merge_object", "sum", "min", "max"];
const COMPARE_OPS: [&str; 10] = [
    "eq",
    "ne",
    "gt",
    "gte",
    "lt",
    "lte",
    "in",
    "not_in",
    "contains",
    "starts_with",
];
const UNARY_OPS: [&str; 2] = ["exists", "is_empty"];
const INVALID_HANDLE: &str = "Invalid workflow graph handle";

/// The graph a host is building.
#[derive(Default, Clone)]
pub(crate) struct GraphDraft {
    entry: Option<String>,
    max_steps: Option<u64>,
    compensate_on_failure: Option<bool>,
    nodes: Vec<Map<String, Value>>,
    edges: BTreeMap<String, Vec<String>>,
    parallel_edges: BTreeMap<String, Vec<String>>,
    conditional_edges: BTreeMap<String, Value>,
    reducers: BTreeMap<String, String>,
}

impl GraphDraft {
    /// The definition: members that were never set are left out, so Rust's defaults apply.
    fn definition(&self) -> Value {
        let mut graph = Map::new();
        if let Some(entry) = &self.entry {
            graph.insert("entry".into(), json!(entry));
        }
        if let Some(max_steps) = self.max_steps {
            graph.insert("max_steps".into(), json!(max_steps));
        }
        if !self.nodes.is_empty() {
            graph.insert("nodes".into(), json!(self.nodes));
        }
        if !self.edges.is_empty() {
            graph.insert("edges".into(), json!(self.edges));
        }
        if !self.conditional_edges.is_empty() {
            graph.insert("conditional_edges".into(), json!(self.conditional_edges));
        }
        if !self.parallel_edges.is_empty() {
            graph.insert("parallel_edges".into(), json!(self.parallel_edges));
        }
        if !self.reducers.is_empty() {
            graph.insert("reducers".into(), json!(self.reducers));
        }
        if let Some(compensate) = self.compensate_on_failure {
            graph.insert("compensate_on_failure".into(), json!(compensate));
        }
        Value::Object(graph)
    }

    /// Applies `entry`, `max_steps` and `compensate_on_failure` when present in `args`.
    fn configure(&mut self, op: &str, args: &Value) -> Result<(), String> {
        let entry = match args.get("entry") {
            None | Some(Value::Null) => None,
            Some(Value::String(entry)) if !entry.trim().is_empty() => Some(entry.clone()),
            Some(_) => return Err(refuse(op, "entry must be a non-empty string")),
        };
        let max_steps = match args.get("max_steps") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(steps) if steps >= 1 => Some(steps),
                _ => return Err(refuse(op, "max_steps must be a positive integer")),
            },
        };
        let compensate = match args.get("compensate_on_failure") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(flag)) => Some(*flag),
            Some(_) => return Err(refuse(op, "compensate_on_failure must be a boolean")),
        };
        self.entry = entry.or(self.entry.take());
        self.max_steps = max_steps.or(self.max_steps);
        self.compensate_on_failure = compensate.or(self.compensate_on_failure);
        Ok(())
    }
}

fn refuse(op: &str, message: &str) -> String {
    super::invalid_argument(format!("{op} {message}"))
}

fn text<'a>(op: &str, args: &'a Value, field: &str) -> Result<&'a str, String> {
    match args.get(field) {
        Some(Value::String(value)) if !value.is_empty() => Ok(value),
        _ => Err(refuse(op, &format!("needs a non-empty string {field}"))),
    }
}

fn string_list(op: &str, args: &Value, field: &str) -> Result<Vec<String>, String> {
    let items = args
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| refuse(op, &format!("{field} must be an array of strings")))?;
    items
        .iter()
        .map(|item| match item {
            Value::String(text) if !text.is_empty() => Ok(text.clone()),
            _ => Err(refuse(op, &format!("{field} must be an array of strings"))),
        })
        .collect()
}

/// A node as the definition carries it: only the members the host set (null is unset), `kind`
/// `step` and `handler` the node id by default.
fn normalize_node(op: &str, node: &Value) -> Result<Map<String, Value>, String> {
    let Some(given) = node.as_object() else {
        return Err(refuse(op, "node must be an object"));
    };
    if let Some(unknown) = given
        .keys()
        .find(|key| !NODE_MEMBERS.contains(&key.as_str()))
    {
        return Err(refusal(unknown_option(unknown, "node", None)));
    }
    let mut normalized: Map<String, Value> = given
        .iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let id = match normalized.get("id") {
        Some(Value::String(id)) if !id.trim().is_empty() => id.clone(),
        _ => return Err(refuse(op, "node needs a non-empty string id")),
    };
    match normalized.get("kind") {
        None => {
            normalized.insert("kind".into(), json!("step"));
        }
        Some(Value::String(kind)) if NODE_KINDS.contains(&kind.as_str()) => {}
        Some(_) => return Err(refuse(op, "node kind must be step or map_fan_out")),
    }
    match normalized.get("handler") {
        None => {
            normalized.insert("handler".into(), json!(id));
        }
        Some(Value::String(handler)) if !handler.trim().is_empty() => {}
        Some(_) => return Err(refuse(op, "node handler must be a non-empty string")),
    }
    for field in ["output_key", "items_path", "compensate"] {
        if normalized
            .get(field)
            .is_some_and(|value| !value.is_string())
        {
            return Err(refuse(op, &format!("node {field} must be a string")));
        }
    }
    for field in ["max_concurrency", "max_visits"] {
        if normalized
            .get(field)
            .is_some_and(|value| value.as_u64().is_none_or(|n| n < 1))
        {
            return Err(refuse(
                op,
                &format!("node {field} must be a positive integer"),
            ));
        }
    }
    for field in ["requires_approval", "join"] {
        if normalized
            .get(field)
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(refuse(op, &format!("node {field} must be a boolean")));
        }
    }
    Ok(normalized)
}

/// Checks a predicate: exactly one of `all`/`any` (an array of predicates), `not` (a predicate) or a
/// comparison `{op, path, value?}` / unary test `{op, path}`.
pub(super) fn check_condition(op: &str, condition: &Value) -> Result<(), String> {
    let Some(object) = condition.as_object() else {
        return Err(refuse(op, "condition must be an object"));
    };
    let combinators = ["all", "any", "not"]
        .into_iter()
        .filter(|key| object.contains_key(*key))
        .count();
    if combinators > 1 || (combinators == 1 && object.len() != 1) {
        return Err(refuse(
            op,
            "condition has exactly one of all, any, not or op",
        ));
    }
    if let Some(items) = object.get("all").or_else(|| object.get("any")) {
        let items = items
            .as_array()
            .ok_or_else(|| refuse(op, "condition all and any need an array"))?;
        return items.iter().try_for_each(|item| check_condition(op, item));
    }
    if let Some(inner) = object.get("not") {
        return check_condition(op, inner);
    }
    let name = object.get("op").and_then(Value::as_str).unwrap_or("");
    let unary = UNARY_OPS.contains(&name);
    if !unary && !COMPARE_OPS.contains(&name) {
        return Err(refuse(
            op,
            &format!("condition op '{name}' is not supported"),
        ));
    }
    if !object
        .get("path")
        .is_some_and(|path| path.as_str().is_some_and(|p| !p.is_empty()))
    {
        return Err(refuse(op, "condition needs a non-empty string path"));
    }
    if let Some(extra) = object
        .keys()
        .find(|key| !(["op", "path"].contains(&key.as_str()) || (!unary && *key == "value")))
    {
        return Err(refusal(unknown_option(extra, "condition", None)));
    }
    Ok(())
}

/// The graph a request names by the handle of a graph being built (`member`), built by Rust (rule 18). A
/// `graph` member beside it, or instead of it, is refused: a graph is validated and run one way.
pub(super) fn graph_from_handle(
    reg: &UniversalHandleRegistry,
    args: &Value,
    op: &str,
    member: &str,
) -> Result<Value, String> {
    if args.get("graph").is_some() {
        return Err(refuse(
            op,
            &format!("takes the graph handle ({member}), not a graph"),
        ));
    }
    match args.get(member) {
        Some(Value::String(handle)) if !handle.is_empty() => build_graph(reg, handle),
        Some(_) => Err(refuse(op, &format!("{member} must be a non-empty string"))),
        None => Err(refuse(op, &format!("requires {member}"))),
    }
}

/// The definition of the draft behind `handle`.
/// Test support: registers a graph builder holding `definition` (the shape `workflow.graph.build` returns) in the
/// global registry and returns its handle, so a run test can name a graph by handle as hosts do.
#[cfg(test)]
pub(crate) fn test_graph_handle(definition: &Value) -> String {
    let strings = |value: Option<&Value>| -> BTreeMap<String, Vec<String>> {
        value
            .and_then(Value::as_object)
            .map(|object| {
                object
                    .iter()
                    .map(|(key, list)| {
                        let items = list
                            .as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|item| item.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default();
                        (key.clone(), items)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let draft = GraphDraft {
        entry: definition["entry"].as_str().map(str::to_owned),
        max_steps: definition["max_steps"].as_u64(),
        compensate_on_failure: definition["compensate_on_failure"].as_bool(),
        nodes: definition["nodes"]
            .as_array()
            .map(|nodes| {
                nodes
                    .iter()
                    .filter_map(|n| n.as_object().cloned())
                    .collect()
            })
            .unwrap_or_default(),
        edges: strings(definition.get("edges")),
        parallel_edges: strings(definition.get("parallel_edges")),
        conditional_edges: definition["conditional_edges"]
            .as_object()
            .map(|object| object.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        reducers: definition["reducers"]
            .as_object()
            .map(|object| {
                object
                    .iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect()
            })
            .unwrap_or_default(),
    };
    let handle = super::next_handle("workflow_graph");
    super::global_registry()
        .workflow_graphs
        .insert(handle.clone(), draft);
    handle
}

pub(super) fn build_graph(reg: &UniversalHandleRegistry, handle: &str) -> Result<Value, String> {
    reg.workflow_graphs
        .get(handle)
        .map(|draft| draft.definition())
        .ok_or_else(|| super::invalid_argument(INVALID_HANDLE))
}

fn with_draft<T>(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
    change: impl FnOnce(&mut GraphDraft) -> Result<T, String>,
) -> Result<T, String> {
    let handle = text(op, args, "handle")?;
    let mut draft = reg
        .workflow_graphs
        .get_mut(handle)
        .ok_or_else(|| super::invalid_argument(INVALID_HANDLE))?;
    change(&mut draft)
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "workflow.graph.create"
            | "workflow.graph.configure"
            | "workflow.graph.add_node"
            | "workflow.graph.add_edge"
            | "workflow.graph.add_parallel"
            | "workflow.graph.add_conditional"
            | "workflow.graph.set_reducer"
            | "workflow.graph.build"
            | "workflow.condition.build"
    ) {
        return None;
    }
    Some((|| match op {
        "workflow.graph.create" => {
            let mut draft = GraphDraft::default();
            draft.configure(op, args)?;
            let handle = super::next_handle("workflow_graph");
            reg.workflow_graphs.insert(handle.clone(), draft);
            Ok(json!({"handle": handle}))
        }
        "workflow.graph.configure" => with_draft(op, args, reg, |draft| {
            // Validated on a copy: a refused call changes nothing.
            let mut updated = draft.clone();
            updated.configure(op, args)?;
            *draft = updated;
            Ok(json!({}))
        }),
        "workflow.graph.add_node" => {
            // The node is the call's own members: `name` (its id, and its handler unless `handler` is given) and the
            // node options beside it.
            let mut given = Map::new();
            for (key, value) in args.as_object().into_iter().flatten() {
                match key.as_str() {
                    "handle" => {}
                    "name" => {
                        given.insert("id".into(), value.clone());
                    }
                    _ => {
                        given.insert(key.clone(), value.clone());
                    }
                }
            }
            if !given.contains_key("id") {
                return Err(refuse(op, "needs a non-empty string name"));
            }
            let node = normalize_node(op, &Value::Object(given))?;
            with_draft(op, args, reg, |draft| {
                let id = node["id"].as_str().unwrap_or_default();
                if draft
                    .nodes
                    .iter()
                    .any(|existing| existing["id"] == node["id"])
                {
                    return Err(refuse(op, &format!("node '{id}' is already in the graph")));
                }
                // The node's position in the graph (the order nodes were added).
                let index = draft.nodes.len();
                // The name Rust calls for this node: `handler` when the call gave one, else the node's `name`.
                let handler = node["handler"].clone();
                draft.nodes.push(node);
                Ok(json!({"index": index, "handler": handler}))
            })
        }
        "workflow.graph.add_edge" => {
            let (from, to) = (text(op, args, "source")?, text(op, args, "target")?);
            with_draft(op, args, reg, |draft| {
                let targets = draft.edges.entry(from.to_owned()).or_default();
                targets.push(to.to_owned());
                Ok(json!({"targets": targets.len()}))
            })
        }
        "workflow.graph.add_parallel" => {
            let from = text(op, args, "source")?;
            let targets = string_list(op, args, "targets")?;
            if targets.is_empty() {
                return Err(refuse(op, "needs at least one target"));
            }
            with_draft(op, args, reg, |draft| {
                draft.parallel_edges.insert(from.to_owned(), targets);
                Ok(json!({}))
            })
        }
        "workflow.graph.add_conditional" => {
            let from = text(op, args, "source")?;
            let default = text(op, args, "default")?;
            let branches = args
                .get("branches")
                .and_then(Value::as_array)
                .ok_or_else(|| refuse(op, "branches must be an array"))?;
            let mut kept = Vec::new();
            for branch in branches {
                let object = branch
                    .as_object()
                    .filter(|object| object.keys().all(|key| key == "when" || key == "to"))
                    .ok_or_else(|| refuse(op, "every branch is {when, to}"))?;
                check_condition(op, object.get("when").unwrap_or(&Value::Null))?;
                if !object
                    .get("to")
                    .is_some_and(|to| to.as_str().is_some_and(|t| !t.is_empty()))
                {
                    return Err(refuse(op, "every branch needs a non-empty string to"));
                }
                kept.push(branch.clone());
            }
            with_draft(op, args, reg, |draft| {
                draft.conditional_edges.insert(
                    from.to_owned(),
                    json!({"branches": kept, "default": default}),
                );
                Ok(json!({"branches": kept.len()}))
            })
        }
        "workflow.graph.set_reducer" => {
            let field = text(op, args, "field")?;
            let reducer = args.get("reducer").and_then(Value::as_str).unwrap_or("");
            if !REDUCERS.contains(&reducer) {
                return Err(refuse(
                    op,
                    "reducer must be replace, append, merge_object, sum, min or max",
                ));
            }
            with_draft(op, args, reg, |draft| {
                draft.reducers.insert(field.to_owned(), reducer.to_owned());
                Ok(json!({}))
            })
        }
        "workflow.graph.build" => {
            let handle = text(op, args, "handle")?;
            let graph = build_graph(reg, handle)?;
            let mut handlers: Vec<&str> = Vec::new();
            for node in graph["nodes"].as_array().into_iter().flatten() {
                let handler = node["handler"].as_str().unwrap_or_default();
                if !handlers.contains(&handler) {
                    handlers.push(handler);
                }
            }
            Ok(json!({"handlers": handlers, "graph": graph}))
        }
        "workflow.condition.build" => {
            let name = args.get("op").and_then(Value::as_str).unwrap_or("");
            let condition = match name {
                "all" | "any" => {
                    let items = args
                        .get("conditions")
                        .and_then(Value::as_array)
                        .ok_or_else(|| refuse(op, "all and any need conditions"))?;
                    json!({ name: items })
                }
                "not" => json!({"not": args.get("condition").cloned().unwrap_or(Value::Null)}),
                _ if UNARY_OPS.contains(&name) => {
                    if args.get("value").is_some() {
                        return Err(refuse(op, &format!("{name} takes no value")));
                    }
                    json!({"op": name, "path": args.get("path").cloned().unwrap_or(Value::Null)})
                }
                _ if COMPARE_OPS.contains(&name) => {
                    let mut condition =
                        json!({"op": name, "path": args.get("path").cloned().unwrap_or(Value::Null)});
                    // A value that is present stays, null included; an absent one is left out.
                    if let Some(value) = args.get("value") {
                        condition["value"] = value.clone();
                    }
                    condition
                }
                _ => {
                    return Err(refuse(
                        op,
                        &format!("op '{name}' is not a condition (a comparison, exists, is_empty, all, any or not)"),
                    ))
                }
            };
            check_condition(op, &condition)?;
            Ok(json!({"condition": condition}))
        }
        _ => unreachable!("matched above"),
    })())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(reg: &UniversalHandleRegistry, op: &str, args: Value) -> Result<Value, String> {
        dispatch(op, &args, reg).expect("a workflow graph operation")
    }

    fn draft(reg: &UniversalHandleRegistry, args: Value) -> String {
        run(reg, "workflow.graph.create", args).unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// `op` refuses `args` with `invalid_argument` and `message`, read from the envelope a caller gets.
    fn refused_as(reg: &UniversalHandleRegistry, op: &str, args: Value, message: &str) {
        let envelope = crate::ffi::agent_run_error_envelope(run(reg, op, args).unwrap_err());
        assert_eq!(envelope["code"], "invalid_argument", "{op}: {envelope}");
        assert_eq!(envelope["error"], message, "{op}: {envelope}");
    }

    /// [`refused_as`] for a refusal whose message is the operation's name and `why`.
    fn refused(reg: &UniversalHandleRegistry, op: &str, args: Value, why: &str) {
        refused_as(reg, op, args, &format!("{op} {why}"));
    }

    #[test]
    fn a_built_graph_is_valid_and_leaves_unset_members_out() {
        let reg = UniversalHandleRegistry::default();
        let h = draft(&reg, json!({"max_steps": 9}));
        assert_eq!(
            run(&reg, "workflow.graph.build", json!({"handle": h})).unwrap()["graph"],
            json!({"max_steps": 9})
        );
        let ok = |op: &str, mut args: Value| {
            args["handle"] = json!(h);
            run(&reg, op, args).unwrap()
        };
        ok(
            "workflow.graph.configure",
            json!({"entry": "a", "compensate_on_failure": true}),
        );
        // A node's handler is its id by default; null members are unset.
        let added = ok(
            "workflow.graph.add_node",
            json!({"name": "a", "output_key": null}),
        );
        assert_eq!(added, json!({"index": 0, "handler": "a"}));
        // A given handler wins over the name; the node keeps its name as id.
        let named = ok(
            "workflow.graph.add_node",
            json!({"name": "b", "handler": "shared", "kind": "map_fan_out", "items_path": "xs", "output_key": "ys", "max_concurrency": 2}),
        );
        assert_eq!(named, json!({"index": 1, "handler": "shared"}));
        ok(
            "workflow.graph.add_node",
            json!({"name": "c", "handler": "shared", "join": true}),
        );
        assert_eq!(
            ok(
                "workflow.graph.add_edge",
                json!({"source": "a", "target": "b"})
            ),
            json!({"targets": 1})
        );
        assert_eq!(
            ok(
                "workflow.graph.add_edge",
                json!({"source": "a", "target": "c"})
            ),
            json!({"targets": 2})
        );
        ok(
            "workflow.graph.add_parallel",
            json!({"source": "p", "targets": ["x"]}),
        );
        ok(
            "workflow.graph.add_parallel",
            json!({"source": "p", "targets": ["y", "z"]}),
        );
        let cond = run(
            &reg,
            "workflow.condition.build",
            json!({"op": "eq", "path": "s.k", "value": null}),
        )
        .unwrap()["condition"]
            .clone();
        assert_eq!(
            ok(
                "workflow.graph.add_conditional",
                json!({"source": "b", "branches": [{"when": cond, "to": "c"}], "default": "END"})
            ),
            json!({"branches": 1})
        );
        ok(
            "workflow.graph.set_reducer",
            json!({"field": "items", "reducer": "append"}),
        );
        ok(
            "workflow.graph.set_reducer",
            json!({"field": "items", "reducer": "sum"}),
        );
        let built = ok("workflow.graph.build", json!({}));
        assert_eq!(built["handlers"], json!(["a", "shared"]));
        let graph = &built["graph"];
        assert_eq!(graph["entry"], "a");
        assert_eq!(graph["max_steps"], 9);
        assert_eq!(graph["compensate_on_failure"], true);
        assert_eq!(
            graph["nodes"][0],
            json!({"id": "a", "kind": "step", "handler": "a"})
        );
        assert_eq!(graph["edges"]["a"], json!(["b", "c"]));
        assert_eq!(graph["parallel_edges"]["p"], json!(["y", "z"]));
        assert_eq!(graph["reducers"], json!({"items": "sum"}));
        assert_eq!(
            graph["conditional_edges"]["b"]["branches"][0]["when"],
            json!({"op": "eq", "path": "s.k", "value": null})
        );
        // Build is a snapshot: later changes do not alter it.
        ok(
            "workflow.graph.add_edge",
            json!({"source": "a", "target": "d"}),
        );
        assert_eq!(graph["edges"]["a"], json!(["b", "c"]));
    }

    #[test]
    fn a_draft_validates_through_rust_by_handle() {
        let reg = UniversalHandleRegistry::default();
        let h = draft(&reg, json!({"entry": "a"}));
        run(
            &reg,
            "workflow.graph.add_node",
            json!({"handle": h, "name": "a"}),
        )
        .unwrap();
        run(
            &reg,
            "workflow.graph.add_edge",
            json!({"handle": h, "source": "a", "target": "END"}),
        )
        .unwrap();
        let out = super::super::workflow::dispatch(
            "workflow.graph.validate",
            &json!({"handle": h}),
            &reg,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            out,
            json!({"valid": true, "node_count": 1, "max_steps": 50})
        );
    }

    #[test]
    fn validate_refuses_a_bad_handle_and_a_graph_together_with_one() {
        let reg = UniversalHandleRegistry::default();
        let h = draft(&reg, json!({}));
        let validate = |args: Value| {
            super::super::workflow::dispatch("workflow.graph.validate", &args, &reg)
                .unwrap()
                .unwrap_err()
        };
        assert!(validate(json!({"handle": h, "graph": {"entry": "a"}}))
            .contains("takes the graph handle (handle), not a graph"));
        assert!(validate(json!({"graph": {"entry": "a"}}))
            .contains("takes the graph handle (handle), not a graph"));
        assert!(validate(json!({"handle": 4})).contains("handle must be a non-empty string"));
        assert!(validate(json!({"handle": "workflow_graph_missing"}))
            .contains("Invalid workflow graph handle"));
        // A draft that is not a graph yet (no entry) is refused by Rust's own validation.
        assert!(validate(json!({"handle": h})).contains("Invalid workflow graph"));
    }

    #[test]
    fn configure_changes_only_what_it_names_and_a_refusal_changes_nothing() {
        let reg = UniversalHandleRegistry::default();
        let h = draft(&reg, json!({"entry": "a", "max_steps": 3}));
        run(
            &reg,
            "workflow.graph.configure",
            json!({"handle": h, "max_steps": 4}),
        )
        .unwrap();
        let graph =
            run(&reg, "workflow.graph.build", json!({"handle": h})).unwrap()["graph"].clone();
        assert_eq!(graph, json!({"entry": "a", "max_steps": 4}));
        refused(
            &reg,
            "workflow.graph.configure",
            json!({"handle": h, "max_steps": 8, "entry": ""}),
            "entry must be a non-empty string",
        );
        assert_eq!(
            run(&reg, "workflow.graph.build", json!({"handle": h})).unwrap()["graph"],
            graph
        );
        for bad in [
            json!({"max_steps": 0}),
            json!({"max_steps": 1.5}),
            json!({"max_steps": "2"}),
        ] {
            refused(
                &reg,
                "workflow.graph.create",
                bad,
                "max_steps must be a positive integer",
            );
        }
        refused(
            &reg,
            "workflow.graph.create",
            json!({"entry": 4}),
            "entry must be a non-empty string",
        );
        refused(
            &reg,
            "workflow.graph.create",
            json!({"compensate_on_failure": "yes"}),
            "compensate_on_failure must be a boolean",
        );
    }

    #[test]
    fn nodes_edges_and_reducers_refuse_every_malformed_input() {
        let reg = UniversalHandleRegistry::default();
        let h = draft(&reg, json!({}));
        let node = |node: Value| {
            // The node's members are the call's members; its id is the call's `name`.
            let mut call = node.as_object().cloned().unwrap_or_default();
            if let Some(id) = call.remove("id") {
                call.insert("name".into(), id);
            }
            call.insert("handle".into(), json!(h));
            Value::Object(call)
        };
        refused_as(
            &reg,
            "workflow.graph.add_node",
            node(json!({"id": "a", "other": 1})),
            "unknown option 'other'",
        );
        for (bad, needle) in [
            (json!(null), "needs a non-empty string name"),
            (json!({"handler": "x"}), "needs a non-empty string name"),
            (json!({"id": " "}), "node needs a non-empty string id"),
            (
                json!({"id": "a", "kind": "loop"}),
                "node kind must be step or map_fan_out",
            ),
            (
                json!({"id": "a", "handler": ""}),
                "node handler must be a non-empty string",
            ),
            (
                json!({"id": "a", "items_path": 1}),
                "node items_path must be a string",
            ),
            (
                json!({"id": "a", "max_concurrency": 0}),
                "node max_concurrency must be a positive integer",
            ),
            (
                json!({"id": "a", "max_visits": -1}),
                "node max_visits must be a positive integer",
            ),
            (
                json!({"id": "a", "requires_approval": 1}),
                "node requires_approval must be a boolean",
            ),
        ] {
            refused(&reg, "workflow.graph.add_node", node(bad), needle);
        }
        run(&reg, "workflow.graph.add_node", node(json!({"id": "a"}))).unwrap();
        refused(
            &reg,
            "workflow.graph.add_node",
            node(json!({"id": "a", "handler": "z"})),
            "node 'a' is already in the graph",
        );
        refused(
            &reg,
            "workflow.graph.add_edge",
            json!({"handle": h, "target": "b"}),
            "needs a non-empty string source",
        );
        refused(
            &reg,
            "workflow.graph.add_edge",
            json!({"handle": h, "source": "a"}),
            "needs a non-empty string target",
        );
        refused(
            &reg,
            "workflow.graph.add_parallel",
            json!({"handle": h, "source": "a", "targets": []}),
            "needs at least one target",
        );
        refused(
            &reg,
            "workflow.graph.add_parallel",
            json!({"handle": h, "source": "a", "targets": [1]}),
            "targets must be an array of strings",
        );
        refused(
            &reg,
            "workflow.graph.add_parallel",
            json!({"handle": h, "source": "a"}),
            "targets must be an array of strings",
        );
        refused(
            &reg,
            "workflow.graph.set_reducer",
            json!({"handle": h, "field": "f", "reducer": "avg"}),
            "reducer must be replace, append, merge_object, sum, min or max",
        );
        refused(
            &reg,
            "workflow.graph.set_reducer",
            json!({"handle": h, "reducer": "sum"}),
            "needs a non-empty string field",
        );
        let when = json!({"op": "exists", "path": "k"});
        for (args, needle) in [
            (
                json!({"source": "a", "branches": "x", "default": "END"}),
                "branches must be an array",
            ),
            (
                json!({"source": "a", "branches": [], "default": ""}),
                "needs a non-empty string default",
            ),
            (
                json!({"source": "a", "branches": [1], "default": "END"}),
                "every branch is {when, to}",
            ),
            (
                json!({"source": "a", "branches": [{"when": when, "to": "b", "x": 1}], "default": "END"}),
                "every branch is {when, to}",
            ),
            (
                json!({"source": "a", "branches": [{"when": when}], "default": "END"}),
                "every branch needs a non-empty string to",
            ),
            (
                json!({"source": "a", "branches": [{"when": {"op": "nope", "path": "k"}, "to": "b"}], "default": "END"}),
                "condition op 'nope' is not supported",
            ),
        ] {
            let mut args = args;
            args["handle"] = json!(h);
            refused(&reg, "workflow.graph.add_conditional", args, needle);
        }
        // Nothing refused was stored.
        let graph =
            run(&reg, "workflow.graph.build", json!({"handle": h})).unwrap()["graph"].clone();
        assert_eq!(
            graph,
            json!({"nodes": [{"id": "a", "kind": "step", "handler": "a"}]})
        );
    }

    #[test]
    fn handles_are_checked_and_close_through_handle_close() {
        let reg = UniversalHandleRegistry::default();
        for op in [
            "workflow.graph.configure",
            "workflow.graph.add_edge",
            "workflow.graph.build",
        ] {
            refused(
                &reg,
                op,
                json!({"source": "a", "target": "b"}),
                "needs a non-empty string handle",
            );
            refused_as(
                &reg,
                op,
                json!({"handle": "workflow_graph_missing", "source": "a", "target": "b"}),
                "Invalid workflow graph handle",
            );
        }
        let h = draft(&reg, json!({}));
        assert!(crate::ffi::handles::close_registered_handle(&reg, &h).unwrap());
        refused_as(
            &reg,
            "workflow.graph.build",
            json!({"handle": h}),
            "Invalid workflow graph handle",
        );
        assert!(!crate::ffi::handles::close_registered_handle(&reg, &h).unwrap());
        assert!(dispatch("workflow.graph.other", &json!({}), &reg).is_none());
    }

    #[test]
    fn conditions_keep_a_present_value_even_null_and_omit_an_absent_one() {
        let reg = UniversalHandleRegistry::default();
        let build = |args: Value| {
            run(&reg, "workflow.condition.build", args).map(|out| out["condition"].clone())
        };
        assert_eq!(
            build(json!({"op": "gt", "path": "n", "value": 3})).unwrap(),
            json!({"op": "gt", "path": "n", "value": 3})
        );
        assert_eq!(
            build(json!({"op": "eq", "path": "n", "value": null})).unwrap(),
            json!({"op": "eq", "path": "n", "value": null})
        );
        assert_eq!(
            build(json!({"op": "eq", "path": "n"})).unwrap(),
            json!({"op": "eq", "path": "n"})
        );
        assert_eq!(
            build(json!({"op": "is_empty", "path": "n"})).unwrap(),
            json!({"op": "is_empty", "path": "n"})
        );
        let leaf = build(json!({"op": "in", "path": "n", "value": [1, 2]})).unwrap();
        let all = build(
            json!({"op": "all", "conditions": [leaf.clone(), {"op": "exists", "path": "x"}]}),
        )
        .unwrap();
        let any = build(json!({"op": "any", "conditions": []})).unwrap();
        assert_eq!(any, json!({"any": []}));
        let not = build(json!({"op": "not", "condition": all.clone()})).unwrap();
        assert_eq!(not, json!({"not": all}));
        for name in COMPARE_OPS {
            assert!(
                build(json!({"op": name, "path": "p", "value": 1})).is_ok(),
                "{name}"
            );
        }
        // Each condition the builder accepts is one Rust parses.
        for built in [&leaf, &not, &any] {
            serde_json::from_value::<crate::workflows::Condition>(built.clone()).unwrap();
        }
    }

    #[test]
    fn conditions_refuse_every_malformed_input() {
        let reg = UniversalHandleRegistry::default();
        for (args, needle) in [
            (
                json!({}),
                "op '' is not a condition (a comparison, exists, is_empty, all, any or not)",
            ),
            (
                json!({"op": "between", "path": "p"}),
                "op 'between' is not a condition (a comparison, exists, is_empty, all, any or not)",
            ),
            (
                json!({"op": "eq"}),
                "condition needs a non-empty string path",
            ),
            (
                json!({"op": "eq", "path": ""}),
                "condition needs a non-empty string path",
            ),
            (
                json!({"op": "eq", "path": 3}),
                "condition needs a non-empty string path",
            ),
            (
                json!({"op": "exists", "path": "p", "value": 1}),
                "exists takes no value",
            ),
            (
                json!({"op": "is_empty", "path": "p", "value": null}),
                "is_empty takes no value",
            ),
            (json!({"op": "all"}), "all and any need conditions"),
            (
                json!({"op": "any", "conditions": {}}),
                "all and any need conditions",
            ),
            (
                json!({"op": "all", "conditions": [1]}),
                "condition must be an object",
            ),
            (
                json!({"op": "any", "conditions": [{"op": "zz", "path": "p"}]}),
                "condition op 'zz' is not supported",
            ),
            (json!({"op": "not"}), "condition must be an object"),
            (
                json!({"op": "not", "condition": {"all": [], "any": []}}),
                "condition has exactly one of all, any, not or op",
            ),
            (
                json!({"op": "not", "condition": {"all": [], "op": "eq"}}),
                "condition has exactly one of all, any, not or op",
            ),
            (
                json!({"op": "not", "condition": {"all": 1}}),
                "condition all and any need an array",
            ),
        ] {
            refused(&reg, "workflow.condition.build", args, needle);
        }
        refused_as(
            &reg,
            "workflow.condition.build",
            json!({"op": "not", "condition": {"op": "eq", "path": "p", "extra": 1}}),
            "unknown option 'extra'",
        );
    }
}
