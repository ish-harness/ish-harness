use super::{ish_invoke_json, UniversalHandleRegistry};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) fn dispatch(
    operation: &str,
    args: &Value,
    registry: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    Some(match operation {
        "agent.request.compose" => compose_agent_request(args, registry),
        "agent.request.layer" => layer_agent_request(args),
        _ => return None,
    })
}

/// `payload` without its null members: a member the request does not have is absent, never null.
fn without_null(mut payload: Value) -> Value {
    if let Some(members) = payload.as_object_mut() {
        members.retain(|_, member| !member.is_null());
    }
    payload
}

fn operation_data(operation: &str, payload: Value) -> Result<Value, String> {
    let raw = ish_invoke_json(operation, &payload.to_string());
    let envelope: Value = serde_json::from_str(&raw)
        .map_err(|error| format!("{operation} returned invalid JSON: {error}"))?;
    if envelope.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(envelope
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Rust request planning operation failed")
            .to_string());
    }
    envelope
        .get("data")
        .cloned()
        .ok_or_else(|| format!("{operation} returned no data"))
}

/// The `entity_type` of an agent-callable workflow tool (agent.run `workflows`).
pub(crate) const WORKFLOW_ENTITY: &str = "workflow";

fn name(tool: &Value) -> &str {
    tool.get("name").and_then(Value::as_str).unwrap_or("")
}

fn replace_or_append(tools: &mut Vec<Value>, incoming: Value) {
    let incoming_name = name(&incoming).to_string();
    if let Some(index) = tools.iter().position(|item| name(item) == incoming_name) {
        tools[index] = incoming;
    } else {
        tools.push(incoming);
    }
}

fn attach_prompt(base: &str, block: &str) -> Result<String, String> {
    if block.is_empty() {
        return Ok(base.to_string());
    }
    let data = operation_data(
        "skills.attach_prompt",
        json!({"prompt":base,"catalog_prompt":block}),
    )?;
    Ok(data
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or(base)
        .to_string())
}

/// Computes the canonical request metadata shared by all language SDKs.
/// Opaque host callback functions remain host-owned; their JSON descriptors are
/// planned here alongside native subagents and Rust-backed context/skill tools.
pub(super) fn plan_agent_request(
    args: &Value,
    registry: &UniversalHandleRegistry,
) -> Result<Value, String> {
    let agent_name = args
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(super::DEFAULT_AGENT_NAME);
    let context_handle = args
        .get("context_handle")
        .and_then(Value::as_str)
        .or_else(|| {
            args.get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|tool| {
                    tool.get("operation").and_then(Value::as_str)
                        == Some("context.blackboard.action")
                })
                .and_then(|tool| tool.pointer("/base_payload/handle"))
                .and_then(Value::as_str)
        })
        .filter(|handle| !handle.is_empty());
    let skill_handle = args
        .get("skill_catalog_handle")
        .and_then(Value::as_str)
        .or_else(|| {
            args.get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|tool| {
                    matches!(
                        tool.get("operation").and_then(Value::as_str),
                        Some("skills.activate" | "skills.get")
                    )
                })
                .and_then(|tool| tool.pointer("/base_payload/handle"))
                .and_then(Value::as_str)
        })
        .filter(|handle| !handle.is_empty());

    let mut tools = args
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // A host may send every host primitive with its `entity_type`: an entry of type `subagent` is not a model
    // tool (the `task` tool fronts it); `order_host_tools` still orders it among the host's callbacks. Any other
    // entity type a host sends is dropped: only `workflows` entries become workflow tools.
    let mut host_names: Vec<String> = tools.iter().map(|tool| name(tool).to_string()).collect();
    tools.retain(|tool| tool.get("entity_type").and_then(Value::as_str) != Some("subagent"));
    for tool in &mut tools {
        if let Some(object) = tool.as_object_mut() {
            object.remove("entity_type");
        }
    }
    // `workflows`: agent-callable workflows, host tool descriptors of the same shape as `tools`
    // entries. Each becomes a model tool after the tools, of entity type `workflow`: lifecycle
    // observers see its calls as workflow events (entity_type `workflow`), not tool events.
    match args.get("workflows") {
        None | Some(Value::Null) => {}
        Some(Value::Array(workflows)) => {
            for workflow in workflows {
                let mut workflow = workflow.clone();
                let Some(object) = workflow.as_object_mut() else {
                    return Err("Each agent workflow must be a tool descriptor object".into());
                };
                object.insert("entity_type".into(), json!(WORKFLOW_ENTITY));
                host_names.push(name(&workflow).to_string());
                tools.push(workflow);
            }
        }
        Some(_) => return Err("workflows must be an array of tool descriptors or None".into()),
    }
    let mut user_names = HashSet::new();
    for tool in &tools {
        let tool_name = name(tool);
        if tool_name.is_empty() {
            return Err(super::invalid_argument(
                "Each agent tool requires a non-empty 'name' field",
            ));
        }
        if tool_name.starts_with(super::RESERVED_TOOL_PREFIX) {
            return Err(super::invalid_argument(format!(
                "Tool names beginning '{}' are reserved for Rust-defined invocations: {tool_name}",
                super::RESERVED_TOOL_PREFIX
            )));
        }
        if !user_names.insert(tool_name.to_string()) {
            return Err(format!("Duplicate tool name: {tool_name}"));
        }
    }

    let native_subagents = args
        .get("subagents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let host_subagents = args
        .get("host_subagents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !native_subagents.is_empty() && user_names.contains("task") && host_subagents.is_empty() {
        return Err(super::invalid_argument(
            "Portable subagents reserve the model-facing tool name 'task'",
        ));
    }

    if !host_subagents.is_empty() {
        let task_data = operation_data(
            "subagent.task.schema",
            json!({"host_subagents":host_subagents,"include_description":true}),
        )?;
        let task_tool = task_data
            .get("tool")
            .cloned()
            .ok_or("Rust did not return a host subagent task descriptor")?;
        // Host subagents own the model-facing `task` name: an application tool
        // with that name is replaced (existing SDK behaviour, kept for
        // compatibility), as is the Rust descriptor echoed back by a host that
        // planned first and runs second.
        replace_or_append(&mut tools, task_tool);
    }

    // Explicit application tools win collisions with automatically supplied
    // skill tools. Context tools intentionally win last, matching the shared
    // blackboard routing contract in every adapter.
    if let Some(handle) = skill_handle {
        let skill_data = operation_data(
            "skills.agent_tools",
            without_null(json!({
                "handle":handle,
                "max_active":args.get("max_active_skills").cloned().unwrap_or(Value::Null)
            })),
        )?;
        for tool in skill_data
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if !user_names.contains(name(tool)) {
                replace_or_append(&mut tools, tool.clone());
            }
        }
    }
    if let Some(handle) = context_handle {
        let context_data = operation_data(
            "context.agent_tools",
            without_null(json!({
                "handle":handle,
                "agent_name":agent_name,
                "default_key":args.get("context_default_key"),
                "storage_dir":args.get("context_storage_dir")
            })),
        )?;
        for tool in context_data
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            replace_or_append(&mut tools, tool.clone());
        }
    }
    if let Some(context_tools) = args.get("context_tools").and_then(Value::as_array) {
        for tool in context_tools {
            replace_or_append(&mut tools, tool.clone());
        }
    }
    // The other objects an agent takes (rule 10): Rust adds each one's tools, and the memory its prompt block. An explicit
    // application tool of the same name wins, as for skills.
    let mut object_prompt_blocks: Vec<String> = Vec::new();
    for (member, operation, extra_payload) in [
        ("memory_handle", "memory.agent_tools", json!({})),
        (
            "sandbox_handle",
            "sandbox.tools",
            without_null(json!({"tool_toggles": args.get("tool_toggles")})),
        ),
        ("plan_handle", "plan.agent_tools", json!({})),
        (
            "event_bus_handle",
            "events.agent_tools",
            json!({"agent_name": agent_name}),
        ),
    ] {
        let Some(handle) = args
            .get(member)
            .and_then(Value::as_str)
            .filter(|handle| !handle.is_empty())
        else {
            continue;
        };
        let mut payload = extra_payload;
        payload["handle"] = json!(handle);
        for tool in operation_data(operation, payload)?
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if !user_names.contains(name(tool)) {
                replace_or_append(&mut tools, tool.clone());
            }
        }
        if member == "memory_handle" {
            let block = operation_data("memory.prompt", json!({"handle": handle}))?;
            if let Some(block) = block
                .get("prompt_block")
                .and_then(Value::as_str)
                .filter(|block| !block.is_empty())
            {
                object_prompt_blocks.push(block.to_string());
            }
        }
    }
    for handle in args
        .get("mcp_client_handles")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|handle| !handle.is_empty())
    {
        for tool in operation_data("mcp.transport.agent_tools", json!({"handle": handle}))?
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if !user_names.contains(name(tool)) {
                replace_or_append(&mut tools, tool.clone());
            }
        }
    }
    if args.get("web").and_then(Value::as_bool) == Some(true) {
        for tool in operation_data("web.tools", json!({}))?
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if !user_names.contains(name(tool)) {
                replace_or_append(&mut tools, tool.clone());
            }
        }
    }

    // Descriptors Rust's own producers handed out carry their schema in `schema`: the run reads one `parameters`.
    for tool in tools.iter_mut() {
        super::agent_definition::expand_tool_parameters(tool, "a tool")?;
    }

    let mut prompt = args
        .get("instructions")
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.trim().is_empty())
        .unwrap_or(crate::engine::DEFAULT_AGENT_SYSTEM_PROMPT)
        .to_string();
    let mut prompt_subagents: Vec<(String, String)> = native_subagents
        .iter()
        .chain(host_subagents.iter())
        .filter_map(|subagent| {
            let name = subagent.get("name")?.as_str()?.to_string();
            let description = subagent
                .get("description")
                .and_then(Value::as_str)
                .filter(|description| !description.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Subagent {name}"));
            Some((name, description))
        })
        .collect();
    prompt_subagents.sort_by(|left, right| left.0.cmp(&right.0));
    prompt_subagents.dedup_by(|left, right| left.0 == right.0);
    let missing_subagents = prompt_subagents
        .into_iter()
        .filter(|(child_name, description)| {
            !prompt.contains(&format!("- `{child_name}`: {description}"))
        })
        .collect::<Vec<_>>();

    let mut context_projections = args
        .get("context_projections")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some((
                entry.get("key")?.as_str()?.to_string(),
                entry.get("value")?.as_str()?.to_string(),
            ))
        })
        .collect::<Vec<_>>();
    let mut context_block = args
        .get("context_prompt")
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.is_empty())
        .map(str::to_string);
    let host_previews = args
        .get("context_host_entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(handle) = context_handle {
        if let Some(keys) = args.get("context_keys").and_then(Value::as_array) {
            for key in keys.iter().filter_map(Value::as_str) {
                if let Some(host_entry) = host_previews
                    .iter()
                    .find(|entry| entry.get("key").and_then(Value::as_str) == Some(key))
                {
                    let formatted = operation_data(
                        "context.format_host_entries",
                        json!({"prompt":"","entries":[host_entry]}),
                    )?;
                    let preview = formatted
                        .pointer("/entries/0/preview")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    context_projections.push((key.to_string(), preview.to_string()));
                    continue;
                }
                let entry = operation_data("context.get", json!({"handle":handle,"key":key}))?;
                let Some(value) = entry
                    .pointer("/entry/value")
                    .filter(|value| !value.is_null())
                else {
                    continue;
                };
                let projected =
                    operation_data("context.prompt_projection", json!({"value":value}))?;
                context_projections.push((
                    key.to_string(),
                    projected
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ));
            }
        }
        let context_already_attached =
            prompt.contains("[Shared Context Active (") || prompt.contains("### Shared Context:");
        let prompt_data = operation_data(
            "context.prompt",
            without_null(json!({
                "handle":handle,
                "include_context":context_projections.is_empty() && !context_already_attached,
                "storage_dir":args.get("context_storage_dir")
            })),
        )?;
        let mut block = prompt_data
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if context_projections.is_empty() && !host_previews.is_empty() {
            let formatted = operation_data(
                "context.format_host_entries",
                json!({"prompt":block,"entries":host_previews}),
            )?;
            block = formatted
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or(&block)
                .to_string();
        }
        if !block.is_empty() {
            context_block = Some(block);
        }
    } else if context_block.is_none() && !host_previews.is_empty() {
        let formatted = operation_data(
            "context.format_host_entries",
            json!({"prompt":"","entries":host_previews}),
        )?;
        context_block = formatted
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::to_string);
    }
    if !missing_subagents.is_empty() || !context_projections.is_empty() || context_block.is_some() {
        prompt = crate::runner::assemble_system_prompt(
            &prompt,
            &missing_subagents,
            &context_projections,
            context_block.as_deref(),
        );
    }
    if let Some(skill_prompt) = args.get("skill_prompt").and_then(Value::as_str) {
        prompt = attach_prompt(&prompt, skill_prompt)?;
    }
    for block in &object_prompt_blocks {
        prompt = attach_prompt(&prompt, block)?;
    }
    if let Some(handle) = skill_handle {
        let skill_data = operation_data(
            "skills.prompt",
            json!({
                "handle":handle,
                // Unset (absent or null) keeps Rust's default of 40 listed skills.
                "max_items":args.get("max_skill_prompt_items").filter(|value| !value.is_null()).cloned().unwrap_or(json!(40)),
                "catalog_format":args.get("catalog_format").and_then(Value::as_str).unwrap_or("standard")
            }),
        )?;
        prompt = attach_prompt(
            &prompt,
            skill_data
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )?;
    }

    // Validate the final descriptor list after context precedence and task
    // replacement. Any conflict here would make callback routing ambiguous.
    let mut names = HashSet::new();
    for tool in &tools {
        let tool_name = name(tool);
        if !names.insert(tool_name.to_string()) {
            return Err(format!("Duplicate tool name: {tool_name}"));
        }
    }
    let _ = registry; // Handle lookup is performed by the operation dispatches above.
                      // `order_host_tools: true`: Rust's precedence and order for the names the host sent, then the host's other
                      // names in its own order (the order a host keeps its tool callbacks in).
    let host_tool_order = (args.get("order_host_tools").and_then(Value::as_bool) == Some(true))
        .then(|| {
            let planned_names: Vec<&str> = tools.iter().map(name).collect();
            planned_names
                .iter()
                .copied()
                .filter(|planned| host_names.iter().any(|host| host == planned))
                .chain(
                    host_names
                        .iter()
                        .map(String::as_str)
                        .filter(|host| !planned_names.contains(host)),
                )
                .map(str::to_string)
                .collect::<Vec<_>>()
        });
    let mut planned = json!({
        "instructions": prompt,
        "tools": tools,
        "subagents": native_subagents,
        "host_subagent_names": host_subagents.iter().filter_map(|item| item.get("name").cloned()).collect::<Vec<_>>(),
        "context_tool_names": tools.iter().filter(|tool| tool.get("operation").and_then(Value::as_str).is_some_and(|op| op.starts_with("context."))).filter_map(|tool| tool.get("name").cloned()).chain(args.get("context_tools").and_then(Value::as_array).into_iter().flatten().filter_map(|tool| tool.get("name").cloned())).collect::<Vec<_>>(),
    });
    if let Some(order) = host_tool_order {
        planned["host_tool_order"] = json!(order);
    }
    Ok(planned)
}

/// Builds the one wire request used by every public agent call form.
///
/// `request` is the canonical `agent.run` request. `host` holds the facts a host reports about what it was
/// given (see [`super::agent_host_facts`]): Rust partitions its primitives, replaces the model by a model
/// provider's options, orders the persistence hooks, defaults the delegation and context and decides which
/// primitive names the host serves. `planner` contains only host-adapter metadata that cannot be part of the
/// portable request (for example prompt previews); its fields win when both objects contain a key. Rust
/// plans the request, folds workflow descriptors into the final tool list and publishes the callback
/// registration order alongside the ready-to-run request.
fn compose_agent_request(
    args: &Value,
    registry: &UniversalHandleRegistry,
) -> Result<Value, String> {
    let request = args
        .get("request")
        .and_then(Value::as_object)
        .ok_or_else(|| super::invalid_argument("agent.request.compose requires object request"))?;
    let planner = match args.get("planner") {
        None | Some(Value::Null) => None,
        Some(Value::Object(value)) => Some(value),
        Some(_) => {
            return Err(super::invalid_argument(
                "agent.request.compose planner must be an object",
            ))
        }
    };
    let mut request = request.clone();
    let applied = match args.get("host") {
        None | Some(Value::Null) => super::agent_host_facts::Applied::default(),
        Some(host) => super::agent_host_facts::apply(&mut request, host)?,
    };

    let mut planning = request.clone();
    if let Some(planner) = planner {
        planning.extend(planner.clone());
    }
    if !applied.planner_entries.is_empty() {
        let tools = planning
            .entry("tools")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| super::invalid_argument("tools must be an array"))?;
        tools.extend(applied.planner_entries.iter().cloned());
    }
    // Every binding needs this order to build its host callback table. It is
    // a Rust result, not an SDK-specific registration policy.
    planning.insert("order_host_tools".into(), Value::Bool(true));
    let planned = plan_agent_request(&Value::Object(planning), registry)?;

    let mut composed = request.clone();
    composed.insert("instructions".into(), planned["instructions"].clone());
    // Split planned tools back into wire `tools` and wire `workflows` (stripping the
    // planner's internal `entity_type`) so handing `composed` directly to `agent.run`
    // is idempotent and preserves workflow lifecycle identity.
    let mut model_tools = Vec::new();
    let mut workflow_tools = Vec::new();
    for tool in planned["tools"].as_array().into_iter().flatten() {
        if tool.get("entity_type").and_then(Value::as_str) == Some(WORKFLOW_ENTITY) {
            let mut item = tool.clone();
            if let Some(object) = item.as_object_mut() {
                object.remove("entity_type");
            }
            workflow_tools.push(item);
        } else {
            model_tools.push(tool.clone());
        }
    }
    composed.insert("tools".into(), Value::Array(model_tools));
    if workflow_tools.is_empty() {
        composed.remove("workflows");
    } else {
        composed.insert("workflows".into(), Value::Array(workflow_tools));
    }
    composed.insert("subagents".into(), planned["subagents"].clone());
    // The order names the primitives the host sent: a request's own Rust-run tools (context, memory, ...) are
    // planned among them but have no host callable to place in the host's table.
    let order: Vec<Value> = planned
        .get("host_tool_order")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| {
            !applied.primitives_given
                || item
                    .as_str()
                    .is_some_and(|name| applied.sent.iter().any(|sent| sent == name))
        })
        .cloned()
        .collect();
    // The names the host serves: the ones the request already lists plus the executors the host reported.
    let existing: Option<Vec<String>> = request
        .get("registered_tools")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        });
    if existing.is_some() || applied.primitives_given {
        let mut allowed: Vec<String> = existing.unwrap_or_default();
        for executor in &applied.executors {
            if !allowed.contains(executor) {
                allowed.push(executor.clone());
            }
        }
        let mut ordered: Vec<Value> = order
            .iter()
            .filter(|item| {
                item.as_str()
                    .is_some_and(|name| allowed.iter().any(|a| a == name))
            })
            .cloned()
            .collect();
        let seen: HashSet<String> = ordered
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        for name in allowed {
            if !seen.contains(&name) {
                ordered.push(Value::String(name));
            }
        }
        composed.insert("registered_tools".into(), Value::Array(ordered));
    } else if planned.get("host_tool_order").is_some() {
        composed.insert("registered_tools".into(), Value::Array(order.clone()));
    }

    Ok(json!({
        "request": composed,
        "host_subagent_names": planned["host_subagent_names"],
        "context_tool_names": planned["context_tool_names"],
        "primitive_order": order,
        "subagent_runs": applied.subagent_runs,
        "host_members": applied.host_members,
        "host_primitives": applied.host_primitives,
    }))
}

/// `agent.request.layer`: the one request a run is made of, from layers of defaults a host carries (a
/// facade's constructor values, a runner's configuration, the run's own fields), lowest layer first.
///
/// A member that is absent from a layer (a missing key) leaves the lower layers' value; a member that is
/// present overrides it, whatever its value: `null`, `""`, `0`, `false`, an empty array or object. Arrays and
/// objects replace as a whole, they are never merged. A `null` layer is an empty one.
fn layer_agent_request(args: &Value) -> Result<Value, String> {
    let layers = args
        .get("layers")
        .and_then(Value::as_array)
        .ok_or_else(|| super::invalid_argument("agent.request.layer requires a layers array"))?;
    let mut merged = serde_json::Map::new();
    for (index, layer) in layers.iter().enumerate() {
        match layer {
            Value::Null => {}
            Value::Object(members) => {
                for (key, value) in members {
                    merged.insert(key.clone(), value.clone());
                }
            }
            _ => {
                return Err(super::invalid_argument(format!(
                    "agent.request.layer layers[{index}] must be an object or null"
                )))
            }
        }
    }
    Ok(json!({"request": merged}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> UniversalHandleRegistry {
        UniversalHandleRegistry::default()
    }

    #[test]
    fn a_request_rust_plans_with_never_carries_a_null_member() {
        let sent = without_null(json!({"handle": "h", "storage_dir": null, "default_key": null}));
        assert_eq!(sent, json!({"handle": "h"}));
        // what is given stays, however empty: false, 0, "" and {} are values
        let given = json!({"handle": "h", "include_context": false, "max_active": 0, "storage_dir": "", "extra": {}});
        assert_eq!(without_null(given.clone()), given);
        assert_eq!(without_null(json!("not an object")), json!("not an object"));
    }

    #[test]
    fn objects_given_to_the_agent_join_it_with_their_tools() {
        fn call(operation: &str, payload: Value) -> Value {
            let request = json!({"operation": operation, "payload": payload});
            let out: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
                operation,
                &payload.to_string(),
            ))
            .unwrap();
            assert_eq!(out["ok"], true, "{request}: {out}");
            out["data"].clone()
        }
        let memory = call("memory.create", json!({}))["handle"].clone();
        let plan = call("plan.create", json!({}))["handle"].clone();
        let events = call("events.create", json!({}))["handle"].clone();
        let planned = call(
            "agent.request.compose",
            json!({"request": {
                "memory_handle": memory, "plan_handle": plan, "event_bus_handle": events,
                "web": true,
                "tools": [{"name": "mine", "description": "an explicit tool"}]
            }}),
        );
        let names: Vec<&str> = planned["request"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"mine"), "{names:?}");
        let joined = names.len();
        assert!(
            joined > 4,
            "memory, plan, events and web tools joined: {names:?}"
        );
        // Without the objects only the explicit tool remains.
        let alone = call(
            "agent.request.compose",
            json!({"request": {"tools": [{"name": "mine", "description": "an explicit tool"}]}}),
        );
        assert_eq!(alone["request"]["tools"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn workflows_are_planned_after_the_tools_as_workflow_entities() {
        let registry = registry();
        let planned = plan_agent_request(
            &json!({
                "tools": [{"name": "lookup", "entity_type": "tool"}],
                "workflows": [{"name": "publish", "description": "Publish a report",
                               "parameters": {"type": "object"}}]
            }),
            &registry,
        )
        .unwrap();
        let tools = planned["tools"].as_array().unwrap();
        assert_eq!(tools[0], json!({"name": "lookup"}));
        assert_eq!(tools[1]["name"], "publish");
        assert_eq!(tools[1]["entity_type"], WORKFLOW_ENTITY);
        // Only `workflows` makes a workflow: a `tools` entry marked as one stays a plain tool.
        let marked = plan_agent_request(
            &json!({"tools": [{"name": "sneaky", "entity_type": WORKFLOW_ENTITY}]}),
            &registry,
        )
        .unwrap();
        assert_eq!(marked["tools"][0], json!({"name": "sneaky"}));
        assert_eq!(
            plan_agent_request(
                &json!({"tools": [{"name": "publish"}], "workflows": [{"name": "publish"}]}),
                &registry
            )
            .unwrap_err(),
            "Duplicate tool name: publish"
        );
        assert!(plan_agent_request(&json!({"workflows": "publish"}), &registry).is_err());
        assert!(plan_agent_request(&json!({"workflows": ["publish"]}), &registry).is_err());
    }

    #[test]
    fn compose_produces_one_ready_request_for_every_agent_call_form() {
        let composed = compose_agent_request(
            &json!({
                "request": {
                    "user_prompt": "ship it",
                    "temperature": 0.25,
                    "tools": [{"name": "lookup", "description": "Look up"}],
                    "workflows": [{"name": "publish", "description": "Publish"}]
                },
                "planner": {
                    "host_subagents": [{"name": "reviewer", "description": "Review"}]
                }
            }),
            &registry(),
        )
        .unwrap();
        let request = &composed["request"];
        assert_eq!(request["user_prompt"], "ship it");
        assert_eq!(request["temperature"], 0.25);
        assert_eq!(request["registered_tools"], json!(["lookup", "publish"]));
        let tools = request["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "lookup");
        assert_eq!(tools[1]["name"], "task");
        let workflows = request["workflows"].as_array().unwrap();
        assert_eq!(workflows.len(), 1);
        assert_eq!(workflows[0]["name"], "publish");
        assert!(workflows[0].get("entity_type").is_none());
        assert_eq!(composed["host_subagent_names"], json!(["reviewer"]));
        // Handing the composed request to `agent.run` (`plan_agent_request`) preserves workflow entity_type.
        let replanned = plan_agent_request(request, &registry()).unwrap();
        let replanned_tools = replanned["tools"].as_array().unwrap();
        assert!(replanned_tools
            .iter()
            .any(|tool| tool["name"] == "publish" && tool["entity_type"] == WORKFLOW_ENTITY));
    }

    #[test]
    fn compose_rejects_non_object_request_and_planner() {
        assert!(compose_agent_request(&json!({"request": []}), &registry())
            .unwrap_err()
            .contains("requires object request"));
        assert!(
            compose_agent_request(&json!({"request": {}, "planner": []}), &registry())
                .unwrap_err()
                .contains("planner must be an object")
        );
    }

    #[test]
    fn rejects_duplicate_user_tools_and_reserved_native_task_name() {
        let registry = registry();
        let duplicate = json!({
            "tools": [
                {"name":"lookup","parameters":{"type":"object"}},
                {"name":"lookup","parameters":{"type":"object"}}
            ]
        });
        assert_eq!(
            plan_agent_request(&duplicate, &registry).unwrap_err(),
            "Duplicate tool name: lookup"
        );

        let reserved = json!({
            "tools": [{"name":"task"}],
            "subagents": [{"name":"researcher","description":"Find useful context"}]
        });
        assert_eq!(
            plan_agent_request(&reserved, &registry).unwrap_err(),
            super::super::invalid_argument(
                "Portable subagents reserve the model-facing tool name 'task'"
            )
        );
    }

    #[test]
    fn a_host_tool_cannot_take_a_name_rust_reserves_for_its_own_invocations() {
        let registry = registry();
        for name in ["__ish_host_subagent", "__ish_host_persistence", "__ish_x"] {
            let error =
                plan_agent_request(&json!({"tools": [{"name": name}]}), &registry).unwrap_err();
            assert_eq!(
                error,
                super::super::invalid_argument(format!(
                    "Tool names beginning '__ish_' are reserved for Rust-defined invocations: {name}"
                )),
            );
        }
        assert!(plan_agent_request(
            &json!({"tools": [{"name": "ish_tool"}, {"name": "_ish_"}]}),
            &registry
        )
        .is_ok());
    }

    #[test]
    fn plans_host_and_native_subagents_and_context_prompt_in_canonical_order() {
        let registry = registry();
        let request = json!({
            "instructions":"Base instructions",
            "subagents":[{"name":"zeta","description":"Z child"}],
            "host_subagents":[{"name":"alpha","description":"A child","return_direct":true}],
            "context_host_entries":[{"key":"profile","text":"trusted profile"}]
        });
        let planned = plan_agent_request(&request, &registry).unwrap();
        let prompt = planned["instructions"].as_str().unwrap();
        assert!(
            prompt.find("- `alpha`: A child").unwrap() < prompt.find("- `zeta`: Z child").unwrap()
        );
        assert!(prompt.contains("[Host Context Active (1 items)]:"));
        assert!(prompt.contains("- `profile`: trusted profile"));
        assert_eq!(planned["host_subagent_names"], json!(["alpha"]));
        assert_eq!(planned["subagents"], request["subagents"]);
        assert_eq!(planned["tools"][0]["name"], "task");
    }

    #[test]
    fn host_subagents_replace_an_application_tool_named_task() {
        let planned = plan_agent_request(
            &json!({
                "tools": [{"name": "task", "description": "My own task tool"}],
                "host_subagents": [{"name": "alpha", "description": "A child"}]
            }),
            &registry(),
        )
        .unwrap();
        let tools = planned["tools"].as_array().unwrap();
        let task: Vec<_> = tools.iter().filter(|tool| tool["name"] == "task").collect();
        assert_eq!(task.len(), 1);
        assert_ne!(task[0]["description"], "My own task tool");
        assert!(task[0]["description"].as_str().unwrap().contains("alpha"));
    }

    #[test]
    fn planning_its_own_host_task_descriptor_again_is_idempotent() {
        let request = json!({
            "tools": [{"name": "lookup"}],
            "host_subagents": [{"name": "alpha", "description": "A child", "return_direct": true}]
        });
        let planned = plan_agent_request(&request, &registry()).unwrap();
        let mut echoed = request.clone();
        echoed["tools"] = planned["tools"].clone();
        echoed["instructions"] = planned["instructions"].clone();
        assert_eq!(plan_agent_request(&echoed, &registry()).unwrap(), planned);
        // A host that echoes only the name, description and parameters (Python).
        echoed["tools"][1] = json!({
            "name": "task",
            "description": planned["tools"][1]["description"],
            "parameters": planned["tools"][1]["parameters"]
        });
        assert_eq!(plan_agent_request(&echoed, &registry()).unwrap(), planned);
    }

    #[test]
    fn context_tools_take_precedence_and_report_the_planned_names() {
        let registry = crate::ffi::global_registry();
        let context = crate::context::ContextStore::new();
        let handle = "context_agent_request_plan_test";
        registry.contexts.insert(handle.into(), context);
        let request = json!({"context_handle":handle,"tools":[{"name":"blackboard","description":"user override"}]});
        let planned = plan_agent_request(&request, registry).unwrap();
        assert_eq!(
            planned["tools"][0]["name"], "blackboard",
            "planned={planned}"
        );
        assert_eq!(
            planned["context_tool_names"],
            json!([
                "blackboard",
                "write_context",
                "read_context",
                "list_context",
                "grep_context",
                "read_context_slice"
            ])
        );
        registry.contexts.remove(handle);
    }

    #[test]
    fn a_blackboard_only_context_handle_mounts_only_the_blackboard_tool() {
        let registry = crate::ffi::global_registry();
        let created = operation_data("context.create", json!({"blackboard_only": true})).unwrap();
        let handle = created["handle"].as_str().unwrap();
        let planned = plan_agent_request(&json!({"context_handle": handle}), registry).unwrap();
        assert_eq!(planned["context_tool_names"], json!(["blackboard"]));
        let names: Vec<&str> = planned["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, ["blackboard"], "planned={planned}");
        // An explicit request still wins over the handle's default.
        let full = operation_data(
            "context.agent_tools",
            json!({"handle": handle, "blackboard_only": false}),
        )
        .unwrap();
        assert_eq!(full["tools"].as_array().unwrap().len(), 6);
        operation_data("handle.close", json!({"handle": handle})).unwrap();
        assert!(!registry.context_blackboard_only.contains_key(handle));
    }

    #[test]
    fn empty_instruction_uses_the_rust_owned_default_prompt() {
        let planned = plan_agent_request(
            &json!({"instructions":""}),
            &UniversalHandleRegistry::default(),
        )
        .unwrap();
        assert_eq!(
            planned["instructions"],
            crate::engine::DEFAULT_AGENT_SYSTEM_PROMPT
        );
    }

    #[test]
    fn the_context_handle_alone_selects_its_storage_directory() {
        let registry = crate::ffi::global_registry();
        let directory = tempfile::tempdir().unwrap();
        let with_storage = "context_agent_request_storage_test";
        let without_storage = "context_agent_request_plain_test";
        registry
            .contexts
            .insert(with_storage.into(), crate::context::ContextStore::new());
        registry
            .contexts
            .insert(without_storage.into(), crate::context::ContextStore::new());
        registry.context_storage_dirs.insert(
            with_storage.into(),
            directory.path().to_string_lossy().into_owned(),
        );
        std::fs::write(directory.path().join("notes.txt"), "x").unwrap();
        let names = |handle: &str| {
            let planned = plan_agent_request(&json!({"context_handle": handle}), registry).unwrap();
            planned["context_tool_names"].to_string()
        };
        assert!(names(with_storage).contains("write_artifact"));
        assert!(!names(without_storage).contains("write_artifact"));
        // The handle's directory is what an explicit context_storage_dir would have supplied.
        let explicit = plan_agent_request(
            &json!({"context_handle": without_storage,
                "context_storage_dir": directory.path().to_string_lossy()}),
            registry,
        )
        .unwrap();
        let by_handle =
            plan_agent_request(&json!({"context_handle": with_storage}), registry).unwrap();
        assert_eq!(
            explicit["context_tool_names"],
            by_handle["context_tool_names"]
        );
        assert!(by_handle["instructions"]
            .as_str()
            .unwrap()
            .contains("notes.txt"));
        registry.contexts.remove(with_storage);
        registry.contexts.remove(without_storage);
        registry.context_storage_dirs.remove(with_storage);
    }

    #[test]
    fn host_subagent_descriptors_are_normalised_by_rust() {
        // Raw descriptors as a caller wrote them: omitted, empty and blank descriptions and
        // omitted flags plan the same way.
        let plan = |descriptors: Value| {
            plan_agent_request(
                &json!({"instructions": "Base", "host_subagents": descriptors}),
                &UniversalHandleRegistry::default(),
            )
            .unwrap()
        };
        let omitted = plan(json!([{"name": "alpha"}]));
        assert_eq!(plan(json!([{"name": "alpha", "description": ""}])), omitted);
        assert_eq!(
            plan(
                json!([{"name": "alpha", "description": "  ", "return_direct": false,
                "requires_approval": false}])
            ),
            omitted
        );
        assert!(omitted["instructions"]
            .as_str()
            .unwrap()
            .contains("- `alpha`: Subagent alpha"));
        assert_eq!(omitted["tools"][0]["return_direct"], false);
        assert_eq!(omitted["tools"][0]["requires_approval"], false);
        let flagged = plan(json!([{"name": "alpha", "description": "Does work",
            "return_direct": true, "requires_approval": true}]));
        assert_eq!(flagged["tools"][0]["return_direct"], true);
        assert_eq!(flagged["tools"][0]["requires_approval"], true);
        assert!(flagged["instructions"]
            .as_str()
            .unwrap()
            .contains("- `alpha`: Does work"));
        assert!(plan_agent_request(
            &json!({"host_subagents": [{"name": " "}]}),
            &UniversalHandleRegistry::default()
        )
        .is_err());
    }

    #[test]
    fn duplicate_tool_names_are_rejected_by_the_planner() {
        let error = plan_agent_request(
            &json!({"tools": [{"name": "a"}, {"name": "a"}]}),
            &UniversalHandleRegistry::default(),
        )
        .unwrap_err();
        assert_eq!(error, "Duplicate tool name: a");
    }

    #[test]
    fn subagent_entity_entries_are_not_model_tools_and_host_order_follows_the_plan() {
        let planned = plan_agent_request(
            &json!({
                "tools": [
                    {"name": "helper", "entity_type": "subagent"},
                    {"name": "lookup", "description": "", "entity_type": "tool"},
                    {"name": "task", "description": "", "entity_type": "tool"}
                ],
                "host_subagents": [{"name": "helper", "description": "Helps"}],
                "order_host_tools": true
            }),
            &UniversalHandleRegistry::default(),
        )
        .unwrap();
        let tools = planned["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert!(tools.iter().all(|tool| tool.get("entity_type").is_none()));
        assert_eq!(
            planned["host_tool_order"],
            json!(["lookup", "task", "helper"])
        );
        // A request without entity types keeps every tool.
        let plain = plan_agent_request(
            &json!({"tools": [{"name": "b"}, {"name": "a"}], "order_host_tools": true}),
            &UniversalHandleRegistry::default(),
        )
        .unwrap();
        assert_eq!(plain["host_tool_order"], json!(["b", "a"]));
        // Without the flag the response is unchanged.
        let unordered = plan_agent_request(
            &json!({"tools": [{"name": "b"}]}),
            &UniversalHandleRegistry::default(),
        )
        .unwrap();
        assert!(unordered.get("host_tool_order").is_none());
    }

    /// Composes with the facts of one layer holding every host member at once: `host` names the facts of that
    /// layer (`primitives`, `model_arguments`, `persistence_hooks`) beside the host members that are not layered.
    fn compose(request: Value, host: Value) -> Result<Value, String> {
        let mut host = host;
        if let Some(members) = host.as_object_mut() {
            let facts: serde_json::Map<String, Value> =
                ["primitives", "model_arguments", "persistence_hooks"]
                    .into_iter()
                    .filter_map(|fact| members.remove(fact).map(|value| (fact.to_string(), value)))
                    .collect();
            if !facts.is_empty() {
                let mut member = serde_json::Map::from_iter([("member".to_string(), json!("all"))]);
                member.extend(facts);
                members.insert("layers".into(), json!([{"members": [member]}]));
            }
        }
        compose_layers(request, host)
    }

    fn compose_layers(request: Value, host: Value) -> Result<Value, String> {
        compose_agent_request(&json!({"request": request, "host": host}), &registry())
    }

    #[test]
    fn host_primitives_are_partitioned_and_registered_by_rust() {
        let composed = compose(
            json!({"user_prompt": "go", "registered_tools": ["earlier"]}),
            json!({"primitives": [
                {"kind": "tool", "name": "lookup", "has_executor": true,
                 "descriptor": {"description": "Look up", "read_only": true}},
                {"kind": "tool", "name": "rust_op", "has_executor": false,
                 "descriptor": {"description": "Runs in Rust", "operation": "context.get"}},
                {"kind": "workflow", "name": "publish", "has_executor": true,
                 "descriptor": {"description": "Publish"}},
                {"kind": "subagent_definition",
                 "descriptor": {"name": "researcher", "description": "Finds things"}},
                {"kind": "host_subagent", "has_executor": true, "has_agent": false,
                 "accepts_context": true, "function_name": "reviewer_fn",
                 "descriptor": {}},
                {"kind": "host_subagent", "has_executor": false, "has_agent": true,
                 "agent_name": "writer", "descriptor": {"description": "Writes", "return_direct": true}}
            ]}),
        )
        .unwrap();
        let request = &composed["request"];
        let names = |field: &str| -> Vec<String> {
            request[field]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(names("tools"), ["lookup", "rust_op", "task"]);
        assert_eq!(names("workflows"), ["publish"]);
        assert_eq!(names("subagents"), ["researcher"]);
        // Host subagent names and defaults come from Rust: the function name, else the agent name.
        assert_eq!(names("host_subagents"), ["reviewer_fn", "writer"]);
        let reviewer = &request["host_subagents"][0];
        assert_eq!(reviewer["description"], "");
        assert_eq!(reviewer["return_direct"], false);
        assert_eq!(reviewer["requires_approval"], false);
        assert_eq!(request["host_subagents"][1]["return_direct"], true);
        // Only what the host has a callable for is registered (an earlier entry stays), in Rust's order.
        assert_eq!(
            request["registered_tools"],
            json!(["lookup", "publish", "earlier"])
        );
        assert_eq!(
            composed["host_subagent_names"],
            json!(["reviewer_fn", "writer"])
        );
        // The host's own table follows the order of every primitive it sent, subagents included.
        assert_eq!(
            composed["primitive_order"],
            json!(["lookup", "rust_op", "publish", "reviewer_fn", "writer"])
        );
        assert_eq!(
            composed["subagent_runs"],
            json!([
                {"name": "reviewer_fn", "run": "execute", "accepts_context": true},
                {"name": "writer", "run": "agent", "accepts_context": false}
            ])
        );
        // A host subagent without a name of any kind is called `subagent`.
        let anonymous = compose(
            json!({}),
            json!({"primitives": [{"kind": "host_subagent", "has_executor": true}]}),
        )
        .unwrap();
        assert_eq!(anonymous["host_subagent_names"], json!(["subagent"]));
    }

    #[test]
    fn host_primitives_that_cannot_register_are_refused_with_rusts_words() {
        let refused = |primitives: Value| compose(json!({}), json!({"primitives": primitives}));
        let error = refused(json!([
            {"kind": "tool", "name": "a", "has_executor": true},
            {"kind": "workflow", "name": "a", "has_executor": true}
        ]))
        .unwrap_err();
        assert_eq!(error, "Duplicate tool name: a");
        let error = refused(json!([
            {"kind": "tool", "name": "task", "has_executor": true},
            {"kind": "host_subagent", "name": "task", "has_executor": true}
        ]))
        .unwrap_err();
        assert_eq!(error, "Duplicate tool name: task");
        let error =
            refused(json!([{"kind": "tool", "name": "", "has_executor": true}])).unwrap_err();
        assert_eq!(
            error,
            super::super::invalid_argument("Each agent tool requires a non-empty 'name' field")
        );
        let error =
            refused(json!([{"kind": "host_subagent", "has_executor": false, "has_agent": false}]))
                .unwrap_err();
        assert!(
            error.contains("a subagent needs an execute handler or an agent instance"),
            "{error}"
        );
        let error = refused(json!([{"kind": "other", "name": "p"}])).unwrap_err();
        assert!(
            error.contains(
                "primitive 'p' must be a Tool, SubagentDefinition, HostSubagent or Subagent, not other"
            ),
            "{error}"
        );
        let error = refused(json!([{"kind": "robot", "name": "p"}])).unwrap_err();
        assert!(
            error.contains("does not know the primitive kind 'robot'"),
            "{error}"
        );
        let error = refused(json!("tool")).unwrap_err();
        assert!(error.contains("primitives must be an array"), "{error}");
        let error = refused(json!([3])).unwrap_err();
        assert!(
            error.contains("primitives entry must be an object"),
            "{error}"
        );
        let error =
            refused(json!([{"kind": "tool", "name": "a", "has_executor": "yes"}])).unwrap_err();
        assert!(error.contains("has_executor must be a boolean"), "{error}");
        let error = refused(json!([{"kind": "tool", "name": "a", "descriptor": []}])).unwrap_err();
        assert!(error.contains("descriptor must be an object"), "{error}");
        // The execution metadata is validated when a tool registers.
        let error = refused(json!([{"kind": "tool", "name": "a", "descriptor":
            {"read_only": "yes"}}]))
        .unwrap_err();
        assert_eq!(error, "read_only must be a boolean or None");
        let error = compose(json!({}), json!({"bogus": 1})).unwrap_err();
        assert!(error.contains("host has no member 'bogus'"), "{error}");
        let error = compose(json!({}), json!([])).unwrap_err();
        assert!(error.contains("host must be an object"), "{error}");
        // An absent or null host changes nothing.
        assert!(compose_agent_request(&json!({"request": {}, "host": null}), &registry()).is_ok());
    }

    fn tool_fact(name: &str) -> Value {
        json!({"kind": "tool", "name": name, "has_executor": true, "descriptor": {"description": name}})
    }

    fn subagent_fact(name: &str) -> Value {
        json!({"kind": "host_subagent", "has_executor": true, "descriptor": {"name": name}})
    }

    fn tool_names(composed: &Value) -> Vec<String> {
        composed["request"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn the_highest_layer_that_carries_a_host_member_serves_it() {
        // The agent carries tools, a host subagent, an event handler and persistence hooks; the run carries only tools.
        let agent = json!({"members": [
            {"member": "tools", "primitives": [tool_fact("agent_tool")]},
            {"member": "subagents", "primitives": [subagent_fact("helper")]},
            {"member": "on_event"},
            {"member": "persistence_hooks", "persistence_hooks": ["start_trace"]},
        ]});
        let run = json!({"members": [{"member": "tools", "primitives": [tool_fact("run_tool")]}]});
        let composed = compose_layers(json!({}), json!({"layers": [agent, run]})).unwrap();
        // The run's tools replace the agent's as a whole; everything else is still the agent's.
        assert_eq!(&tool_names(&composed)[..1], ["run_tool"]);
        assert!(!tool_names(&composed).contains(&"agent_tool".to_string()));
        assert_eq!(
            composed["host_members"],
            json!([
                {"member": "tools", "layer": 1},
                {"member": "subagents", "layer": 0},
                {"member": "on_event", "layer": 0},
                {"member": "persistence_hooks", "layer": 0},
            ])
        );
        assert_eq!(
            composed["host_primitives"],
            json!([
                {"name": "run_tool", "member": "tools", "layer": 1, "index": 0},
                {"name": "helper", "member": "subagents", "layer": 0, "index": 0},
            ])
        );
        assert_eq!(
            composed["request"]["host_persistence"],
            json!({"hooks": ["start_trace"]})
        );
        // The same agent with a run that carries every member: the run serves all of them.
        let all = json!({"members": [
            {"member": "tools", "primitives": [tool_fact("run_tool")]},
            {"member": "subagents", "primitives": []},
            {"member": "on_event"},
            {"member": "persistence_hooks", "persistence_hooks": []},
        ]});
        let composed = compose_layers(json!({}), json!({"layers": [agent, all]})).unwrap();
        assert_eq!(
            composed["host_members"],
            json!([
                {"member": "tools", "layer": 1},
                {"member": "subagents", "layer": 1},
                {"member": "on_event", "layer": 1},
                {"member": "persistence_hooks", "layer": 1},
            ])
        );
        assert_eq!(
            composed["host_primitives"],
            json!([{"name": "run_tool", "member": "tools", "layer": 1, "index": 0}])
        );
        assert!(composed["request"].get("host_persistence").is_none());
        assert_eq!(composed["request"]["host_subagents"], Value::Null);
    }

    #[test]
    fn a_member_a_layer_carries_replaces_the_lower_one_even_when_it_is_empty() {
        let agent = json!({"members": [{"member": "tools", "primitives": [tool_fact("a"), tool_fact("b")]}]});
        let empty = json!({"members": [{"member": "tools", "primitives": []}]});
        let composed = compose_layers(json!({}), json!({"layers": [agent, empty]})).unwrap();
        assert!(tool_names(&composed).is_empty());
        assert_eq!(composed["host_primitives"], json!([]));
        assert_eq!(
            composed["host_members"],
            json!([{"member": "tools", "layer": 1}])
        );
        // A run that carries nothing (a missing or null members list, a null layer) leaves the agent's member.
        for run in [
            json!({}),
            json!({"members": null}),
            json!({"members": []}),
            Value::Null,
        ] {
            let composed = compose_layers(json!({}), json!({"layers": [agent, run]})).unwrap();
            assert_eq!(tool_names(&composed), ["a", "b"]);
            assert_eq!(
                composed["host_primitives"],
                json!([
                    {"name": "a", "member": "tools", "layer": 0, "index": 0},
                    {"name": "b", "member": "tools", "layer": 0, "index": 1},
                ])
            );
        }
        // The order of the members the layers list does not change the request Rust composes.
        let subagents =
            json!({"members": [{"member": "subagents", "primitives": [subagent_fact("helper")]}]});
        let tools = json!({"members": [{"member": "tools", "primitives": [tool_fact("t")]}]});
        let one = compose_layers(json!({}), json!({"layers": [tools, subagents]})).unwrap();
        let other = compose_layers(json!({}), json!({"layers": [subagents, tools]})).unwrap();
        assert_eq!(one["request"], other["request"]);
        assert_eq!(one["primitive_order"], other["primitive_order"]);
        // A host that reports layers serves exactly what they carry; with none it serves nothing.
        let none = compose_layers(json!({}), json!({"layers": []})).unwrap();
        assert_eq!(none["host_members"], json!([]));
        assert_eq!(none["request"]["registered_tools"], json!([]));
    }

    #[test]
    fn layers_of_host_members_that_cannot_be_decided_are_refused_with_rusts_words() {
        let refused =
            |layers: Value| compose_layers(json!({}), json!({"layers": layers})).unwrap_err();
        let error = refused(json!("tools"));
        assert!(error.contains("layers must be an array"), "{error}");
        let error = refused(json!([3]));
        assert!(error.contains("layers entry must be an object"), "{error}");
        let error = refused(json!([{"bogus": []}]));
        assert!(error.contains("layer has no member 'bogus'"), "{error}");
        let error = refused(json!([{"members": "tools"}]));
        assert!(error.contains("layer members must be an array"), "{error}");
        let error = refused(json!([{"members": [{"member": ""}]}]));
        assert!(error.contains("need a non-empty member"), "{error}");
        let error = refused(json!([{"members": [{"primitives": []}]}]));
        assert!(error.contains("need a non-empty member"), "{error}");
        let error = refused(json!([{"members": [{"member": "tools", "bogus": 1}]}]));
        assert!(error.contains("has no fact 'bogus'"), "{error}");
        let error = refused(json!([{"members": [{"member": "tools"}, {"member": "tools"}]}]));
        assert!(
            error.contains("lists the host member 'tools' twice"),
            "{error}"
        );
        // The same member in two layers is the layering, not a duplicate.
        assert!(compose_layers(
            json!({}),
            json!({"layers": [{"members": [{"member": "tools"}]}, {"members": [{"member": "tools"}]}]})
        )
        .is_ok());
        // The facts of the winning member are checked as before: a primitive of a lower layer is never looked at.
        let broken = json!({"members": [{"member": "tools", "primitives": [{"kind": "robot"}]}]});
        let fixed = json!({"members": [{"member": "tools", "primitives": [tool_fact("ok")]}]});
        assert!(compose_layers(json!({}), json!({"layers": [broken, fixed]})).is_ok());
        let error = compose_layers(json!({}), json!({"layers": [fixed, broken]})).unwrap_err();
        assert!(
            error.contains("does not know the primitive kind 'robot'"),
            "{error}"
        );
    }

    #[test]
    fn model_facts_replace_the_model_and_the_draft_in_rust() {
        let facts = |arguments: Value, options: Value| {
            let mut request = json!({"model": null, "speculative_draft_model": null});
            if !options.is_null() {
                request["model_config"] = options;
            }
            compose(request, json!({"model_arguments": arguments}))
        };
        // A host model provider's options are the model; a draft provider is the host draft marker.
        let composed = facts(
            json!([
                {"field": "model_provider", "host_provider": true, "config": false},
                {"field": "draft_model_provider", "host_provider": true, "config": false}
            ]),
            json!({"temperature": 0.5}),
        )
        .unwrap();
        assert_eq!(
            composed["request"]["model_config"],
            json!({"temperature": 0.5})
        );
        assert_eq!(
            composed["request"]["speculative_draft_model"],
            json!({"host": true})
        );
        let composed = facts(
            json!([{"field": "model_provider", "host_provider": true, "config": false}]),
            Value::Null,
        )
        .unwrap();
        assert_eq!(composed["request"]["model_config"], json!({}));
        assert!(composed["request"].get("speculative_draft_model").is_none());
        // Without a provider an unset model stays unset and an unset draft is dropped.
        let composed = facts(json!([]), Value::Null).unwrap();
        assert!(composed["request"].get("model_config").is_none());
        assert!(composed["request"].get("speculative_draft_model").is_none());
        // The same refusals as model.argument.check.
        let error = facts(
            json!([{"field": "model", "host_provider": true, "config": false}]),
            Value::Null,
        )
        .unwrap_err();
        assert!(
            error.contains("model accepts a model config or name"),
            "{error}"
        );
        let error = facts(
            json!([{"field": "draft_model_provider", "host_provider": false, "config": false}]),
            Value::Null,
        )
        .unwrap_err();
        assert!(
            error.contains("draft_model_provider takes a HostModelProvider"),
            "{error}"
        );
        let error = facts(
            json!([{"field": "nope", "host_provider": false, "config": true}]),
            Value::Null,
        )
        .unwrap_err();
        assert!(
            error.contains("does not know the model argument nope"),
            "{error}"
        );
        let error = facts(
            json!([{"host_provider": false, "config": true}]),
            Value::Null,
        )
        .unwrap_err();
        assert!(error.contains("need a string field"), "{error}");
        let error = facts(json!([{"field": "model", "config": true}]), Value::Null).unwrap_err();
        assert!(error.contains("need a boolean host_provider"), "{error}");
        let error = facts(
            json!([{"field": "model_provider", "host_provider": true, "config": false}]),
            json!([]),
        )
        .unwrap_err();
        assert!(
            error.contains(
                "model_config must be an object when a host model provider serves the model"
            ),
            "{error}"
        );
    }

    #[test]
    fn persistence_hooks_context_delegation_and_handles_are_resolved_by_rust() {
        let registry = crate::ffi::global_registry();
        for handle in ["ctx_facts_1", "mine"] {
            registry
                .contexts
                .insert(handle.into(), crate::context::ContextStore::new());
        }
        let composed = compose(
            json!({"context_storage_dir": "/own"}),
            json!({
                "persistence_hooks": ["save_session_message", "start_trace", "start_trace", "log_span"],
                "ambient_delegation": {"depth": 1, "chain": ["a"]},
                "context": {"handle": "ctx_facts_1", "storage_dir": "/ignored"},
                "handles": {"persistence_handle": "p_1", "object_table_handle": null}
            }),
        )
        .unwrap();
        let request = &composed["request"];
        // The hooks are Rust's: each once, in the order a run calls them.
        assert_eq!(
            request["host_persistence"],
            json!({"hooks": ["start_trace", "log_span", "save_session_message"]})
        );
        assert_eq!(request["delegation"], json!({"depth": 1, "chain": ["a"]}));
        assert_eq!(request["context_handle"], "ctx_facts_1");
        assert_eq!(request["context_storage_dir"], "/own");
        assert_eq!(request["persistence_handle"], "p_1");
        assert!(request.get("object_table_handle").is_none());
        // What the request already carries wins over the host's defaults and aliases.
        let composed = compose(
            json!({"delegation": {"depth": 0}, "context_handle": "mine", "persistence_handle": "own"}),
            json!({
                "ambient_delegation": {"depth": 5},
                "context": {"handle": "ctx_facts_1", "storage_dir": "/dir"},
                "handles": {"persistence_handle": "alias"}
            }),
        )
        .unwrap();
        let request = &composed["request"];
        assert_eq!(request["delegation"], json!({"depth": 0}));
        assert_eq!(request["context_handle"], "mine");
        assert_eq!(request["context_storage_dir"], "/dir");
        assert_eq!(request["persistence_handle"], "own");
        for handle in ["ctx_facts_1", "mine"] {
            registry.contexts.remove(handle);
        }
        let refused = |host: Value| compose(json!({}), host).unwrap_err();
        // No hooks is no persistence object: the same as an absent or null list, and not an error.
        for host in [
            json!({"persistence_hooks": []}),
            json!({"persistence_hooks": null}),
            json!({}),
        ] {
            let composed = compose(json!({}), host).unwrap();
            assert!(composed["request"].get("host_persistence").is_none());
        }
        // Empty or null model facts are none given: the request keeps its defaults, no error.
        let bare = compose(json!({}), json!({})).unwrap();
        for host in [
            json!({"model_arguments": []}),
            json!({"model_arguments": null}),
            json!({"persistence_hooks": [], "model_arguments": []}),
        ] {
            assert_eq!(
                compose(json!({}), host).unwrap()["request"],
                bare["request"]
            );
        }
        let error = refused(json!({"persistence_hooks": ["start_trace", "flush"]}));
        assert!(
            error.contains("host_persistence.hooks entries must be among"),
            "{error}"
        );
        let error = refused(json!({"persistence_hooks": "start_trace"}));
        assert!(
            error.contains("persistence_hooks must be an array"),
            "{error}"
        );
        let error = refused(json!({"context": {"storage_dir": "/d"}}));
        assert!(error.contains("context needs a string handle"), "{error}");
        let error = refused(json!({"context": 3}));
        assert!(error.contains("context must be an object"), "{error}");
        let error = refused(json!({"handles": {"model_handle": "x"}}));
        assert!(
            error.contains("handles has no field 'model_handle'"),
            "{error}"
        );
    }

    #[test]
    fn compose_plans_the_instructions_and_keeps_no_alias() {
        let composed = compose(json!({"instructions": "Be long."}), json!({})).unwrap();
        assert_eq!(composed["request"]["instructions"], "Be long.");
        assert!(composed["request"].get("system_prompt").is_none());
    }

    #[test]
    fn layers_override_member_by_member_and_a_present_value_always_wins() {
        let layered = |layers: Value| layer_agent_request(&json!({"layers": layers}));
        let merged = layered(json!([
            {"model": "m", "max_turns": 5, "tools": [{"name": "a"}], "source_data": {"a": "1"},
             "name": "default", "temperature": 0.5, "stream": true},
            {"name": "runner", "source_data": {"b": "2"}},
            null,
            {"max_turns": 0, "tools": [], "temperature": null, "stream": false, "model": ""}
        ]))
        .unwrap();
        assert_eq!(
            merged["request"],
            json!({"model": "", "max_turns": 0, "tools": [], "source_data": {"b": "2"},
                   "name": "runner", "temperature": null, "stream": false})
        );
        assert_eq!(layered(json!([])).unwrap()["request"], json!({}));
        let error = layered(json!([{}, 3])).unwrap_err();
        assert!(
            error.contains("layers[1] must be an object or null"),
            "{error}"
        );
        let error = layer_agent_request(&json!({})).unwrap_err();
        assert!(error.contains("requires a layers array"), "{error}");
        let error = layer_agent_request(&json!({"layers": {}})).unwrap_err();
        assert!(error.contains("requires a layers array"), "{error}");
    }
}
