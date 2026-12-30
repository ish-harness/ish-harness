//! The host facts of `agent.request.compose`.
//!
//! A host reports what it was given, layer by layer (the agent's own host members, then the run's own: each layer
//! lists the members it carries with their facts: primitives and what each can run, model arguments, the hooks of a
//! persistence object), the ambient delegation, the context object and handle aliases, and Rust decides, first of
//! all, which layer serves each host member: the highest layer that carries the member, whatever it holds (the rule
//! of `agent.request.layer`). Rust then decides the partition
//! into `tools`, `workflows`, `subagents` and `host_subagents`, the name and defaults of a host subagent, the
//! `registered_tools` list, the model and draft-model replacement, the hook list and its order, the delegation default
//! and the precedence of redundant fields. The host keeps only the table from name to callable.

use super::host_persistence::HOST_PERSISTENCE_HOOKS;
use super::host_wire_shape::{refusal, unknown_option};
use super::{agent_runner_rules, host_argument_checks, invalid_argument};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

/// The handle fields a host may supply as an alias for a request field it did not set.
const HANDLE_FIELDS: &[&str] = &[
    "secret_masker_handle",
    "data_policy_handle",
    "blob_table_handle",
    "object_table_handle",
    "persistence_handle",
    "context_handle",
    "skill_catalog_handle",
];

const HOST_KEYS: &[&str] = &["layers", "ambient_delegation", "context", "handles"];

/// The facts a member of a layer may carry besides its name.
const MEMBER_KEYS: &[&str] = &[
    "member",
    "given",
    "primitives",
    "host_model",
    "persistence_hooks",
    "async_void",
];

/// What applying the host facts leaves for the host to act on.
#[derive(Debug, Default)]
pub(super) struct Applied {
    /// Names of the tools and workflows the host runs itself (it has a callable for them), in the host's order.
    pub executors: Vec<String>,
    /// How each host subagent runs: `{name, run: "execute"|"agent", accepts_context}`.
    pub subagent_runs: Vec<Value>,
    /// Entries (`entity_type: subagent`) the planner orders among the host callbacks without making them tools.
    pub planner_entries: Vec<Value>,
    /// Whether the host sent primitives (the request's `registered_tools` is then the host's executors).
    pub primitives_given: bool,
    /// Names of every tool, workflow and host subagent primitive the host sent, in the order it sent them.
    pub sent: Vec<String>,
    /// The layer that serves each host member, in Rust's order: `{member, layer}`.
    pub host_members: Vec<Value>,
    /// Where the host keeps the callable of each primitive it has a function for: `{name, member, layer, index}`.
    pub host_primitives: Vec<Value>,
    /// Where the host keeps the callable of each host subagent.
    pub host_subagents: Vec<Value>,
}

/// The completion callbacks announced by the members selected by Rust.
pub(super) fn handler_mask(members: &[Value]) -> u32 {
    use super::completion::*;
    members
        .iter()
        .filter_map(|member| member["member"].as_str())
        .fold(0, |mask, name| {
            mask | match name {
                "policy_handler" => HANDLER_POLICY_DECISION,
                "on_lifecycle" => HANDLER_LIFECYCLE,
                "model_handler" => HANDLER_MODEL,
                "async_model_handler" => HANDLER_ASYNC_MODEL,
                "draft_model_handler" => HANDLER_DRAFT_MODEL,
                "on_event" => HANDLER_EVENT,
                "on_tool_stage" => HANDLER_TOOL_STAGES,
                _ => 0,
            }
        })
}

fn object<'a>(value: &'a Value, what: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| invalid_argument(format!("agent.request.compose {what} must be an object")))
}

fn flag(primitive: &Map<String, Value>, name: &str) -> Result<bool, String> {
    match primitive.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid_argument(format!(
            "agent.request.compose primitive {name} must be a boolean"
        ))),
    }
}

fn non_empty<'a>(primitive: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    primitive
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn absent(request: &Map<String, Value>, field: &str) -> bool {
    request.get(field).is_none_or(Value::is_null)
}

fn push(request: &mut Map<String, Value>, field: &str, item: Value) -> Result<(), String> {
    let slot = request
        .entry(field.to_string())
        .or_insert_with(|| json!([]));
    if slot.is_null() {
        *slot = json!([]);
    }
    match slot {
        Value::Array(items) => {
            items.push(item);
            Ok(())
        }
        _ => Err(invalid_argument(format!("{field} must be an array"))),
    }
}

/// Applies `host` to the canonical `request` in place.
pub(super) fn apply(request: &mut Map<String, Value>, host: &Value) -> Result<Applied, String> {
    let host = object(host, "host")?;
    if let Some(unknown) = host.keys().find(|key| !HOST_KEYS.contains(&key.as_str())) {
        return Err(refusal(unknown_option(unknown, "host", Some(HOST_KEYS))));
    }
    let mut applied = Applied::default();
    let facts = resolve_layers(host, &mut applied)?;
    apply_models(request, &facts)?;
    apply_primitives(request, &facts, &mut applied)?;
    apply_persistence(request, &facts)?;
    apply_ambient(request, host)?;
    apply_handles(request, host)?;
    Ok(applied)
}

/// Decides which layer serves each host member and gathers the facts of the members that win.
///
/// `host.layers` is the layers of host members, lowest first (the agent's own, then the run's own). A layer lists
/// the members it carries, each with its facts (`primitives`, `host_model`, `persistence_hooks`): a member that
/// a layer does not list leaves the lower layers' member, a member it lists replaces theirs as a whole, whatever it
/// holds (an empty list included), exactly as `agent.request.layer` lays ordinary members. The host keeps the
/// callables of every layer and serves the ones Rust names. The members are kept in the order of their first
/// appearance, the lowest layer first. A host that reports layers reports everything it serves (an agent without a
/// tool still reports an empty list of primitives).
fn resolve_layers(
    host: &Map<String, Value>,
    applied: &mut Applied,
) -> Result<Map<String, Value>, String> {
    let mut facts = Map::new();
    let layers = match host.get("layers") {
        None | Some(Value::Null) => return Ok(facts),
        Some(layers) => layers
            .as_array()
            .ok_or_else(|| invalid_argument("agent.request.compose layers must be an array"))?,
    };
    let (no_layer, no_members) = (Map::new(), Vec::new());
    let mut entries: Vec<Vec<(&str, &Map<String, Value>)>> = Vec::new();
    let mut winners: Vec<(&str, usize)> = Vec::new();
    for layer in layers {
        let layer = match layer {
            Value::Null => &no_layer,
            other => object(other, "layers entry")?,
        };
        if let Some(unknown) = layer.keys().find(|key| key.as_str() != "members") {
            return Err(refusal(unknown_option(
                unknown,
                "layers[]",
                Some(&["members"]),
            )));
        }
        let members = match layer.get("members") {
            None | Some(Value::Null) => &no_members,
            Some(members) => members.as_array().ok_or_else(|| {
                invalid_argument("agent.request.compose layer members must be an array")
            })?,
        };
        let index = entries.len();
        let mut listed: Vec<(&str, &Map<String, Value>)> = Vec::new();
        for member in members {
            let member = object(member, "layer members entry")?;
            if let Some(unknown) = member
                .keys()
                .find(|key| !MEMBER_KEYS.contains(&key.as_str()))
            {
                return Err(refusal(unknown_option(
                    unknown,
                    "layers[].members[]",
                    Some(MEMBER_KEYS),
                )));
            }
            let name = non_empty(member, "member").ok_or_else(|| {
                invalid_argument(
                    "agent.request.compose layer members entries need a non-empty member",
                )
            })?;
            if listed.iter().any(|(listed, _)| *listed == name) {
                return Err(invalid_argument(format!(
                    "agent.request.compose layer {index} lists the host member '{name}' twice"
                )));
            }
            // a member the host has nothing for is not one of the layer
            if member.get("given") == Some(&Value::Bool(false)) {
                continue;
            }
            if flag(member, "async_void")? {
                return Err(super::host_argument_checks::async_void(name));
            }
            listed.push((name, member));
            match winners.iter_mut().find(|(known, _)| *known == name) {
                Some(known) => known.1 = index,
                None => winners.push((name, index)),
            }
        }
        entries.push(listed);
    }
    // One model handler per agent, whichever layers carry them (both would serve `__ish_model`).
    if ["model_handler", "async_model_handler"]
        .iter()
        .all(|member| winners.iter().any(|(name, _)| name == member))
    {
        return Err(invalid_argument(
            "model_handler and async_model_handler were both given: an agent takes one model handler",
        ));
    }

    applied.primitives_given = true;
    let mut primitives: Vec<Value> = Vec::new();
    let mut malformed: Map<String, Value> = Map::new();
    let mut gathered: Map<String, Value> = Map::new();
    for (name, layer) in winners {
        let (_, member) = entries[layer]
            .iter()
            .find(|(listed, _)| *listed == name)
            .expect("the winning layer lists the member");
        applied
            .host_members
            .push(json!({"member": name, "layer": layer}));
        if flag(member, "host_model")? {
            let field = match name {
                "model_handler" | "async_model_handler" => "model_provider",
                "draft_model_handler" => "draft_model_provider",
                _ => {
                    return Err(invalid_argument(format!(
                        "agent.request.compose unknown model member '{name}'"
                    )))
                }
            };
            let slot = gathered
                .entry("model_arguments")
                .or_insert_with(|| json!([]));
            if let Value::Array(arguments) = slot {
                arguments.push(json!({"field": field, "host_provider": true}));
            }
        }
        for fact in ["primitives", "persistence_hooks"] {
            match member.get(fact) {
                None | Some(Value::Null) => {}
                Some(Value::Array(items)) if fact == "primitives" => {
                    for (index, item) in items.iter().enumerate() {
                        let mut item = item.clone();
                        if let Some(item) = item.as_object_mut() {
                            item.insert(
                                "route".into(),
                                json!({"member": name, "layer": layer, "index": index}),
                            );
                        }
                        primitives.push(item);
                    }
                }
                Some(Value::Array(items)) => {
                    let slot = gathered.entry(fact).or_insert_with(|| json!([]));
                    if let Value::Array(all) = slot {
                        all.extend(items.iter().cloned());
                    }
                }
                // Not a list: it is carried to the check that words the refusal.
                Some(other) => {
                    malformed.insert(fact.to_string(), other.clone());
                }
            }
        }
    }
    facts.extend(gathered);
    facts.insert("primitives".into(), Value::Array(primitives));
    facts.extend(malformed);
    Ok(facts)
}

pub(super) fn apply_models(
    request: &mut Map<String, Value>,
    host: &Map<String, Value>,
) -> Result<(), String> {
    let op = "agent.request.compose";
    let mut given = HashSet::new();
    for fact in host
        .get("model_arguments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let fact = object(fact, "model_arguments entry")?;
        let field = fact.get("field").and_then(Value::as_str).ok_or_else(|| {
            invalid_argument(format!("{op} model_arguments entries need a string field"))
        })?;
        let boolean = |name: &str| {
            fact.get(name).and_then(Value::as_bool).ok_or_else(|| {
                invalid_argument(format!(
                    "{op} model_arguments entries need a boolean {name}"
                ))
            })
        };
        let has_config = ["model", "model_config"]
            .iter()
            .any(|member| request.get(*member).is_some_and(|value| !value.is_null()));
        let config = match fact.get("config") {
            None | Some(Value::Null) => has_config,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(invalid_argument(format!(
                    "{op} model_arguments entries need a boolean config"
                )))
            }
        };
        host_argument_checks::check_model_argument(
            "model.argument.check",
            field,
            boolean("host_provider")?,
            config,
        )?;
        given.insert(field.to_string());
    }
    if given.contains("model_provider") {
        // A host model provider serves the model: the request's model configuration is its options.
        let options = match request.get("model_config") {
            None | Some(Value::Null) => json!({}),
            Some(options @ Value::Object(_)) => options.clone(),
            Some(_) => {
                return Err(invalid_argument(format!(
                "{op} model_config must be an object when a host model provider serves the model"
            )))
            }
        };
        request.remove("model");
        request.insert("model_config".into(), options);
    }
    if given.contains("draft_model_provider") {
        request.insert("speculative_draft_model".into(), json!({"host": true}));
    } else if request
        .get("speculative_draft_model")
        .is_some_and(Value::is_null)
    {
        request.remove("speculative_draft_model");
    }
    Ok(())
}

fn apply_primitives(
    request: &mut Map<String, Value>,
    host: &Map<String, Value>,
    applied: &mut Applied,
) -> Result<(), String> {
    let Some(primitives) = host.get("primitives").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let primitives = primitives
        .as_array()
        .ok_or_else(|| invalid_argument("agent.request.compose primitives must be an array"))?;
    applied.primitives_given = true;
    let mut names = HashSet::new();
    for primitive in primitives {
        let primitive = object(primitive, "primitives entry")?;
        let kind = primitive.get("kind").and_then(Value::as_str).unwrap_or("");
        let name = non_empty(primitive, "name").unwrap_or("");
        let mut descriptor = match primitive.get("descriptor") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(descriptor)) => descriptor.clone(),
            Some(_) => {
                return Err(invalid_argument(
                    "agent.request.compose primitive descriptor must be an object",
                ))
            }
        };
        match kind {
            "tool" | "workflow" => {
                if name.is_empty() {
                    return Err(invalid_argument(
                        "Each agent tool requires a non-empty 'name' field",
                    ));
                }
                descriptor.insert("name".into(), json!(name));
                let descriptor = Value::Object(descriptor);
                // The execution metadata is normalised (and refused when invalid) when the tool registers.
                ish_data_plane::tool_backend::normalize_tool_execution_metadata(&descriptor)?;
                push(
                    request,
                    if kind == "tool" { "tools" } else { "workflows" },
                    descriptor,
                )?;
                applied.sent.push(name.to_string());
                // Only a primitive with a function is served by the host.
                if flag(primitive, "has_executor")? {
                    route_of(primitive, name, &mut applied.host_primitives);
                    applied.executors.push(name.to_string());
                }
                if !names.insert(name.to_string()) {
                    return Err(crate::ffi::invalid_argument(format!(
                        "Duplicate tool name: {name}"
                    )));
                }
            }
            "subagent_definition" => {
                let name = non_empty(&descriptor, "name").unwrap_or(name).to_string();
                if !name.is_empty() && !names.insert(name.clone()) {
                    return Err(crate::ffi::invalid_argument(format!(
                        "Duplicate tool name: {name}"
                    )));
                }
                push(request, "subagents", Value::Object(descriptor))?;
            }
            "host_subagent" => {
                let has_execute = flag(primitive, "has_executor")?;
                agent_runner_rules::require_executor_facts(
                    has_execute,
                    flag(primitive, "has_agent")?,
                )?;
                let name = non_empty(&descriptor, "name")
                    .or(Some(name).filter(|name| !name.is_empty()))
                    .or_else(|| non_empty(primitive, "function_name"))
                    .or_else(|| non_empty(primitive, "agent_name"))
                    .unwrap_or("subagent")
                    .to_string();
                if !names.insert(name.clone()) {
                    return Err(crate::ffi::invalid_argument(format!(
                        "Duplicate tool name: {name}"
                    )));
                }
                descriptor.insert("name".into(), json!(name));
                applied.sent.push(name.clone());
                route_of(primitive, &name, &mut applied.host_subagents);
                for (field, default) in [
                    ("description", json!("")),
                    ("return_direct", json!(false)),
                    ("requires_approval", json!(false)),
                ] {
                    if descriptor.get(field).is_none_or(Value::is_null) {
                        descriptor.insert(field.into(), default);
                    }
                }
                push(request, "host_subagents", Value::Object(descriptor))?;
                applied.subagent_runs.push(json!({
                    "name": name,
                    "run": if has_execute { "execute" } else { "agent" },
                    "accepts_context": flag(primitive, "accepts_context")?,
                }));
                applied
                    .planner_entries
                    .push(json!({"name": name, "entity_type": "subagent"}));
            }
            "other" => {
                // A value that is none of the primitive kinds: Rust words the refusal.
                host_argument_checks::require_value(&json!({
                    "rule": "runner_primitive", "kind": "other", "matches": false,
                    "name": if name.is_empty() { "?" } else { name },
                }))?;
            }
            other => {
                return Err(invalid_argument(format!(
                    "agent.request.compose does not know the primitive kind '{other}'; kinds are \
                     [tool, workflow, subagent_definition, host_subagent, other]"
                )))
            }
        }
    }
    Ok(())
}

/// Remembers where the host keeps the callable of the primitive `name`, as the host reported it.
fn route_of(primitive: &Map<String, Value>, name: &str, routes: &mut Vec<Value>) {
    if let Some(Value::Object(route)) = primitive.get("route") {
        let mut route = route.clone();
        route.insert("name".into(), json!(name));
        routes.push(Value::Object(route));
    }
}

fn apply_persistence(
    request: &mut Map<String, Value>,
    host: &Map<String, Value>,
) -> Result<(), String> {
    let Some(hooks) = host
        .get("persistence_hooks")
        .filter(|value| !value.is_null())
    else {
        return Ok(());
    };
    let hooks = hooks.as_array().ok_or_else(|| {
        invalid_argument("agent.request.compose persistence_hooks must be an array")
    })?;
    let mut given = HashSet::new();
    for hook in hooks {
        let hook = hook
            .as_str()
            .filter(|hook| HOST_PERSISTENCE_HOOKS.contains(hook))
            .ok_or_else(|| {
                invalid_argument(format!(
                    "host_persistence.hooks entries must be among {}",
                    HOST_PERSISTENCE_HOOKS.join(", ")
                ))
            })?;
        given.insert(hook);
    }
    // No hooks (`[]`) is the same as no persistence object: nothing is composed, and it is not an error.
    if given.is_empty() {
        return Ok(());
    }
    // The order is Rust's, whatever order the host found its methods in.
    let ordered: Vec<&str> = HOST_PERSISTENCE_HOOKS
        .iter()
        .copied()
        .filter(|hook| given.contains(hook))
        .collect();
    request.insert("host_persistence".into(), json!({"hooks": ordered}));
    Ok(())
}

fn apply_ambient(
    request: &mut Map<String, Value>,
    host: &Map<String, Value>,
) -> Result<(), String> {
    if absent(request, "delegation") {
        if let Some(ambient) = host.get("ambient_delegation").filter(|v| !v.is_null()) {
            request.insert("delegation".into(), ambient.clone());
        }
    }
    let Some(context) = host.get("context").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let context = object(context, "context")?;
    if let Some(handle) = context.get("handle").and_then(Value::as_str) {
        if absent(request, "context_handle") {
            request.insert("context_handle".into(), json!(handle));
        }
    } else {
        return Err(invalid_argument(
            "agent.request.compose context needs a string handle",
        ));
    }
    if let Some(directory) = context.get("storage_dir").and_then(Value::as_str) {
        if absent(request, "context_storage_dir") {
            request.insert("context_storage_dir".into(), json!(directory));
        }
    }
    Ok(())
}

fn apply_handles(
    request: &mut Map<String, Value>,
    host: &Map<String, Value>,
) -> Result<(), String> {
    let Some(handles) = host.get("handles").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    for (field, handle) in object(handles, "handles")? {
        if !HANDLE_FIELDS.contains(&field.as_str()) {
            return Err(invalid_argument(format!(
                "agent.request.compose handles has no field '{field}'; fields are [{}]",
                HANDLE_FIELDS.join(", ")
            )));
        }
        if handle.is_null() {
            continue;
        }
        // Dropped, a data policy or secret masker the host named would be missing from the run.
        let Some(handle) = handle.as_str() else {
            return Err(super::invalid_type(format!(
                "agent.request.compose handles.{field} must be a string"
            )));
        };
        // A handle the request already names wins over the host's alias for it.
        if absent(request, field) {
            request.insert(field.clone(), json!(handle));
        }
    }
    Ok(())
}

#[cfg(test)]
mod apply_handles_tests {
    use super::{apply_handles, HANDLE_FIELDS};
    use serde_json::{json, Map, Value};

    /// A handle that is not text must not be left out of the composed request.
    #[test]
    fn a_handle_that_is_not_text_is_refused() {
        let compose = |handles: Value| {
            let host = json!({"handles": handles});
            let mut request = Map::new();
            apply_handles(&mut request, host.as_object().unwrap()).map(|()| request)
        };
        for field in HANDLE_FIELDS {
            for wrong in [json!(12), json!(true), json!(["p"]), json!({"handle": "p"})] {
                let refused = compose(json!({ *field: wrong })).expect_err(field);
                assert!(refused.contains(&format!("handles.{field}")), "{refused}");
                assert!(refused.contains("invalid_type"), "{refused}");
            }
            assert!(compose(json!({ *field: null })).unwrap().is_empty());
            assert_eq!(compose(json!({ *field: "h" })).unwrap()[*field], "h");
        }
        assert!(compose(Value::Null).unwrap().is_empty());
    }
}

#[cfg(test)]
mod handler_mask_tests {
    use super::handler_mask;
    use serde_json::json;

    #[test]
    fn selected_members_announce_their_callback_kinds() {
        let members = json!([
            {"member": "policy_handler"}, {"member": "async_model_handler"},
            {"member": "on_event"}, {"member": "tools"}, {"member": "on_tool_stage"}
        ]);
        assert_eq!(handler_mask(members.as_array().unwrap()), 1 | 64 | 32 | 8);
        assert_eq!(handler_mask(&[]), 0);
    }
}
