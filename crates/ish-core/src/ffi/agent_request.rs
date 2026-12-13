use super::{ish_invoke_json, UniversalHandleRegistry};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) fn dispatch(
    operation: &str,
    args: &Value,
    registry: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    Some(match operation {
        "agent.request.plan" => plan_agent_request(args, registry),
        "agent.request.compose" => compose_agent_request(args, registry),
        _ => return None,
    })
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
        .get("agent_name")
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
            return Err("Each agent tool requires a non-empty 'name' field".into());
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
            json!({
                "handle":handle,
                "max_active":args.get("max_active_skills").cloned().unwrap_or(Value::Null)
            }),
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
            json!({
                "handle":handle,
                "agent_name":agent_name,
                "default_key":args.get("context_default_key"),
                "storage_dir":args.get("context_storage_dir")
            }),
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

    let mut prompt = args
        .get("system_prompt")
        .or_else(|| args.get("instructions"))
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
            json!({
                "handle":handle,
                "include_context":context_projections.is_empty() && !context_already_attached,
                "storage_dir":args.get("context_storage_dir")
            }),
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
        "system_prompt": prompt,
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
/// `request` is the canonical `agent.run` request. `planner` contains only
/// host-adapter metadata that cannot be part of the portable request (for
/// example host callback descriptors or prompt previews). Planner fields win
/// when both objects contain a key. Rust applies `agent.request.plan`, folds
/// workflow descriptors into the final tool list, and publishes the callback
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

    let mut planning = request.clone();
    if let Some(planner) = planner {
        planning.extend(planner.clone());
    }
    // Every binding needs this order to build its host callback table. It is
    // a Rust result, not an SDK-specific registration policy.
    planning.insert("order_host_tools".into(), Value::Bool(true));
    let planned = plan_agent_request(&Value::Object(planning), registry)?;

    let mut composed = request.clone();
    composed.insert("system_prompt".into(), planned["system_prompt"].clone());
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
    if let Some(order) = planned.get("host_tool_order").and_then(Value::as_array) {
        if let Some(existing) = request.get("registered_tools").and_then(Value::as_array) {
            let allowed: HashSet<&str> = existing.iter().filter_map(Value::as_str).collect();
            let mut ordered: Vec<Value> = order
                .iter()
                .filter(|item| item.as_str().is_some_and(|name| allowed.contains(name)))
                .cloned()
                .collect();
            let seen: HashSet<String> = ordered
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            for item in existing {
                if let Some(name) = item.as_str() {
                    if !seen.contains(name) {
                        ordered.push(Value::String(name.to_string()));
                    }
                }
            }
            composed.insert("registered_tools".into(), Value::Array(ordered));
        } else {
            composed.insert("registered_tools".into(), Value::Array(order.clone()));
        }
    }

    Ok(json!({
        "request": composed,
        "host_subagent_names": planned["host_subagent_names"],
        "context_tool_names": planned["context_tool_names"],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> UniversalHandleRegistry {
        UniversalHandleRegistry::default()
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
    fn plans_host_and_native_subagents_and_context_prompt_in_canonical_order() {
        let registry = registry();
        let request = json!({
            "instructions":"Base instructions",
            "subagents":[{"name":"zeta","description":"Z child"}],
            "host_subagents":[{"name":"alpha","description":"A child","return_direct":true}],
            "context_host_entries":[{"key":"profile","text":"trusted profile"}]
        });
        let planned = plan_agent_request(&request, &registry).unwrap();
        let prompt = planned["system_prompt"].as_str().unwrap();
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
        echoed["system_prompt"] = planned["system_prompt"].clone();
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
            planned["system_prompt"],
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
        assert!(by_handle["system_prompt"]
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
        assert!(omitted["system_prompt"]
            .as_str()
            .unwrap()
            .contains("- `alpha`: Subagent alpha"));
        assert_eq!(omitted["tools"][0]["return_direct"], false);
        assert_eq!(omitted["tools"][0]["requires_approval"], false);
        let flagged = plan(json!([{"name": "alpha", "description": "Does work",
            "return_direct": true, "requires_approval": true}]));
        assert_eq!(flagged["tools"][0]["return_direct"], true);
        assert_eq!(flagged["tools"][0]["requires_approval"], true);
        assert!(flagged["system_prompt"]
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
}
