//! One tool call of the agent an `ish code` command line builds.

use ish_caps::confine::SandboxMode;
use ish_code::agent::{create_coding_agent, CodingAgentOptions};
use ish_code::cli::{agent_options, parse_options_from, sandbox_mode, Options};
use ish_code::config::RunSettings;
use ish_data_plane::types::{ModelResponse, ToolCall};
use ish_models::{MockModel, ModelBackend};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

pub fn resolved(
    args: &[&str],
    variable: Option<&str>,
) -> Result<(Options, RunSettings, SandboxMode), String> {
    let options = parse_options_from(args.iter().map(|arg| arg.to_string()))?;
    let env = |name: &str| variable.filter(|_| name == "ISH_SANDBOX").map(String::from);
    let settings = RunSettings::resolve(&options.flags, &env, Path::new("/"), false)?;
    let mode = sandbox_mode(&options, &settings);
    Ok((options, settings, mode))
}

/// The result of one call of `tool`, and the agent's warning about its sandbox.
pub async fn call(
    args: &[&str],
    work: &Path,
    tool: &str,
    arguments: Value,
) -> (String, Option<String>) {
    let (options, settings, _) = resolved(args, None).unwrap();
    let options: CodingAgentOptions = agent_options(&options, &settings);
    let call = ToolCall {
        id: "c1".into(),
        name: tool.into(),
        arguments,
    };
    let model: Arc<dyn ModelBackend> = Arc::new(MockModel::new(vec![
        reply(None, vec![call]),
        reply(Some("done"), vec![]),
    ]));
    let agent = create_coding_agent(model, work, options).unwrap();
    let result = agent.run("go").await.unwrap();
    let texts = result
        .history
        .iter()
        .filter(|message| message.role == "tool");
    let text = texts
        .map(|message| message.text())
        .collect::<Vec<_>>()
        .join("\n");
    (text, agent.sandbox_warning.clone())
}

pub async fn bash(args: &[&str], work: &Path, script: &str) -> (String, Option<String>) {
    call(args, work, "bash", json!({"command": script})).await
}

fn reply(content: Option<&str>, tool_calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        content: content.map(str::to_owned),
        tool_calls,
        prompt_tokens: 1,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 1,
        reasoning_tokens: 0,
        total_tokens: 2,
        latency_ms: 0.0,
        provider: Some("mock".into()),
        model: Some("mock".into()),
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }
}
