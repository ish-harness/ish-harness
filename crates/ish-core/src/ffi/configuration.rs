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
    let mut prepared = super::agent_definition::prepare_agent_request(agent)?;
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
    let config = crate::runner::RunnerConfig::from_json(&request.to_string());
    let model_config = request.get("model").cloned().unwrap_or_else(|| json!({}));
    let functions = super::agent_host::named(args)?;
    let models = if functions.is_some_and(|host| host.has(super::completion::HANDLER_MODEL)) {
        Vec::new()
    } else {
        let timeout = request.get("timeout").and_then(Value::as_f64);
        crate::models::model_backend_from_config(&model_config, timeout)?.settings()
    };
    // A run takes at most 256 as its cap.
    let max_turns = request
        .get("max_turns")
        .and_then(Value::as_u64)
        .map(|turns| turns.min(256) as usize)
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
