//! The host facts of `agent.request.compose`.
//!
//! A host reports what it was given (its primitives and what each can run, the model arguments, the hooks of a
//! persistence object, the ambient delegation, the context object, handle aliases) and Rust decides: the partition
//! into `tools`, `workflows`, `subagents` and `host_subagents`, the name and defaults of a host subagent, the
//! `registered_tools` list, the model and draft-model replacement, the hook list and its order, the delegation default
//! and the precedence of redundant fields. The host keeps only the table from name to callable.

use super::host_persistence::HOST_PERSISTENCE_HOOKS;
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

const HOST_KEYS: &[&str] = &[
    "primitives",
    "model_arguments",
    "model_provider_options",
    "persistence_hooks",
    "ambient_delegation",
    "context",
    "handles",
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
        return Err(invalid_argument(format!(
            "agent.request.compose host has no member '{unknown}'; members are [{}]",
            HOST_KEYS.join(", ")
        )));
    }
    let mut applied = Applied::default();
    apply_models(request, host)?;
    apply_primitives(request, host, &mut applied)?;
    apply_persistence(request, host)?;
    apply_ambient(request, host)?;
    apply_handles(request, host)?;
    Ok(applied)
}

fn apply_models(request: &mut Map<String, Value>, host: &Map<String, Value>) -> Result<(), String> {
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
        let has_config = request.get("model").is_some_and(|value| !value.is_null());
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
        // A host model provider serves the model: its options are the model configuration.
        let options = match host.get("model_provider_options") {
            None | Some(Value::Null) => json!({}),
            Some(options @ Value::Object(_)) => options.clone(),
            Some(_) => {
                return Err(invalid_argument(format!(
                    "{op} model_provider_options must be an object"
                )))
            }
        };
        request.insert("model".into(), options);
    } else if request.get("model").is_some_and(Value::is_null) {
        // An unset model is the empty configuration (the defaults).
        request.insert("model".into(), json!({}));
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
                if flag(primitive, "has_executor")? {
                    applied.executors.push(name.to_string());
                }
                if !names.insert(name.to_string()) {
                    return Err(format!("Duplicate tool name: {name}"));
                }
            }
            "subagent_definition" => {
                let name = non_empty(&descriptor, "name").unwrap_or(name).to_string();
                if !name.is_empty() && !names.insert(name.clone()) {
                    return Err(format!("Duplicate tool name: {name}"));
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
                    return Err(format!("Duplicate tool name: {name}"));
                }
                descriptor.insert("name".into(), json!(name));
                applied.sent.push(name.clone());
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
        // A handle the request already names wins over the host's alias for it.
        if let Some(handle) = handle.as_str() {
            if absent(request, field) {
                request.insert(field.clone(), json!(handle));
            }
        }
    }
    Ok(())
}
