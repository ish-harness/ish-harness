//! `agent.configuration`: what an agent definition resolves to, every default filled in.

use super::handles::UniversalHandleRegistry;
use crate::engine::configuration::{run_configuration, Definition, Shell};
use serde_json::{json, Value};

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    match op {
        "agent.configuration" => Some(resolve(args, reg)),
        _ => None,
    }
}

/// The definition goes through the steps of a run up to its first request: nothing is sent and no program is started,
/// so the tools of its MCP servers are not listed.
fn resolve(args: &Value, reg: &UniversalHandleRegistry) -> Result<Value, String> {
    let agent = args
        .get("agent")
        .filter(|agent| agent.is_object())
        .ok_or_else(|| super::invalid_argument("agent must be an object (the agent definition)"))?;
    {
        use super::request_walk::{readable, Kind};
        readable(
            agent,
            "agent",
            &[
                ("timeout", Kind::Number),
                ("max_turns", Kind::Count),
                ("preset", Kind::Text),
            ],
        )?;
    }
    let timeout = agent.get("timeout").and_then(Value::as_f64);
    super::validate_runner_execution_options(&Value::Null, timeout)?;
    let host_model = super::agent_host::named(args)?
        .is_some_and(|host| host.has(super::completion::HANDLER_MODEL));
    let mut prepared = super::agent_definition::prepare_agent_request_for(agent, host_model)?;
    if let Some(object) = prepared.as_object_mut() {
        object.remove("mcp_servers");
    }
    let _resources = super::agent_definition::RunResources::acquire(&mut prepared)?;
    let normalized = super::normalize_agent_request(&prepared)?;
    let planned = super::plan_agent_run(&normalized, reg)?;
    let request = planned.request;
    let list = |key: &str| -> Vec<&Value> {
        request
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .collect()
    };
    let mut tools: Vec<String> = list("tools")
        .into_iter()
        .filter(|tool| tool.get("exposed_to_model").and_then(Value::as_bool) != Some(false))
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    if let Some((_, reader)) = super::output_reader_plan(&request, reg) {
        tools.push(reader);
    }
    if !list("subagents").is_empty() && !tools.iter().any(|name| name == "task") {
        tools.push("task".into());
    }
    // The sandboxes behind the run's built-in tools.
    let sandboxes: Vec<(&str, &str)> = list("tools")
        .into_iter()
        .filter_map(|tool| {
            Some((
                tool.get("operation")?.as_str()?,
                tool.pointer("/base_payload/handle")?.as_str()?,
            ))
        })
        .filter(|(_, handle)| reg.sandboxes.contains_key(*handle))
        .collect();
    let shell = sandboxes
        .iter()
        .find(|(operation, _)| *operation == "sandbox.bash")
        .and_then(|(_, handle)| reg.sandboxes.get(*handle))
        .map(|sandbox| Shell {
            default_timeout_seconds: match sandbox.value() {
                crate::caps::Sandbox::Local(sandbox) => sandbox.command_defaults.default_timeout,
                crate::caps::Sandbox::Separate(sandbox) => sandbox.default_timeout(),
            }
            .unwrap_or(crate::caps::shell::DEFAULT_BASH_TIMEOUT_SECONDS),
        });
    let functions = super::agent_host::named(args)?;
    // As a run refuses it: nothing else would serve that draft.
    if super::host_draft(&request)
        && !functions
            .as_ref()
            .is_some_and(|host| host.has(super::completion::HANDLER_DRAFT_MODEL))
    {
        return Err(super::host_draft_unserved());
    }
    let config = super::engine_config(&request, host_model);
    if let Some(error) = config.request_config_error.clone() {
        return Err(super::refused_member(error));
    }
    // The models of the sub-agents are made as a run makes them.
    super::agent_definition::make_subagent_models(&request, config.model_timeout)?;
    let model_config = request.get("model").cloned().unwrap_or_else(|| json!({}));
    let models = if host_model {
        Vec::new()
    } else {
        let timeout = request.get("timeout").and_then(Value::as_f64);
        let model = crate::models::model_backend_from_config(&model_config, timeout)
            .map_err(super::caller_mistake)?;
        super::refuse_built_model(model.as_ref())?;
        model.settings()
    };
    super::agent_definition::refuse_nested_models(
        &request,
        config.speculative_draft_model.as_deref(),
        config.model_timeout,
    )?;
    let max_turns = request
        .get("max_turns")
        .and_then(Value::as_u64)
        .map(super::turn_cap)
        .or((config.max_turns != usize::MAX).then_some(config.max_turns));
    let definition = Definition {
        name: super::resolved_agent_name(&request).to_string(),
        preset: request
            .get("preset")
            .and_then(Value::as_str)
            .map(str::to_string),
        system_prompt: super::prepare_agent_system_prompt(&request),
        tools,
        max_turns,
        max_depth: super::resolved_max_depth(&request),
        shell,
        read_only: planned.read_only,
        isolated: sandboxes.iter().any(|(_, handle)| {
            let sandbox = reg.sandboxes.get(*handle);
            sandbox.is_some_and(|s| s.local().is_some_and(|s| s.isolated))
        }),
    };
    Ok(run_configuration(&definition, &config, &models))
}

#[cfg(test)]
#[path = "configuration_tests.rs"]
mod tests;
