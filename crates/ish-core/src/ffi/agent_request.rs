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
        .unwrap_or("agent");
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
        return Err("Portable subagents reserve the model-facing tool name 'task'".into());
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
                "max_items":args.get("max_skill_prompt_items").cloned().unwrap_or(json!(40)),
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
    Ok(json!({
        "system_prompt": prompt,
        "tools": tools,
        "subagents": native_subagents,
        "host_subagent_names": host_subagents.iter().filter_map(|item| item.get("name").cloned()).collect::<Vec<_>>(),
        "context_tool_names": tools.iter().filter(|tool| tool.get("operation").and_then(Value::as_str).is_some_and(|op| op.starts_with("context."))).filter_map(|tool| tool.get("name").cloned()).chain(args.get("context_tools").and_then(Value::as_array).into_iter().flatten().filter_map(|tool| tool.get("name").cloned())).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> UniversalHandleRegistry {
        UniversalHandleRegistry::default()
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
            "Portable subagents reserve the model-facing tool name 'task'"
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
}
