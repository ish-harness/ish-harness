//! The case kind `public_runs`: runs of the public `Agent` over a workspace of their own. Mirrors `public_runs` of the Python runner.

use crate::host::{self, typed, InvokeError};
use base64::Engine;
use ish_harness::types::{
    AgentRunRequest, ChatMessage, CompactionEnded, CostRateProvenance, SessionTrajectoryRequest,
    SubagentDefinition, SubagentEnded, ToolToggles, TraceTrajectoryRequest,
};
use ish_harness::{
    Agent, Cancellation, McpClient, McpClientOptions, Sandbox, SandboxOptions, Tool, Trace,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// `$workspace`, `$mock` and `$mcp_server` (the command line of the fixture server) in every string of the value.
fn substitute(value: &Value, root: &str, mock: &str) -> Value {
    match value {
        Value::String(text) => {
            let server = std::env::var("ISH_CONFORMANCE_MCP_SERVER_LINE").unwrap_or_default();
            json!(text
                .replace("$workspace", root)
                .replace("$mock", mock)
                .replace("$mcp_server", &server))
        }
        Value::Array(items) => items
            .iter()
            .map(|item| substitute(item, root, mock))
            .collect(),
        Value::Object(members) => members
            .iter()
            .map(|(key, item)| (key.clone(), substitute(item, root, mock)))
            .collect::<Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// `path` is dotted; a step that is a number is an index; `*` is the whole answer. A missing member is null.
fn member(value: &Value, path: &str) -> Value {
    if path == "*" {
        return value.clone();
    }
    path.split('.')
        .try_fold(value, |value, step| match value {
            Value::Array(items) => items.get(step.parse::<usize>().ok()?),
            other => other.get(step),
        })
        .cloned()
        .unwrap_or(Value::Null)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// The answers of a tool with `answers`: the argument of that name. `after` maps such an argument to the one whose call
/// has to end first, so the calls end only when they run together, in the order it gives.
struct Answers {
    argument: String,
    after: Value,
    ended: Mutex<BTreeSet<String>>,
    changed: Condvar,
}

impl Answers {
    fn answer(&self, arguments: &Map<String, Value>) -> Value {
        let name = arguments
            .get(&self.argument)
            .map(text)
            .unwrap_or_default()
            .to_string();
        let ended = self.ended.lock().expect("no call panics");
        let (mut ended, waited) = self
            .changed
            .wait_timeout_while(ended, Duration::from_secs(30), |ended| {
                self.after[&name]
                    .as_str()
                    .is_some_and(|other| !ended.contains(other))
            })
            .expect("no call panics");
        ended.insert(name.clone());
        self.changed.notify_all();
        if waited.timed_out() {
            json!(format!("{name} ran alone"))
        } else {
            json!(name)
        }
    }
}

fn tool(entry: &Value) -> Tool {
    let result = entry["result"].clone();
    let answers = entry["answers"].as_str().map(|argument| Answers {
        argument: argument.to_string(),
        after: entry["after"].clone(),
        ended: Mutex::default(),
        changed: Condvar::new(),
    });
    let tool = Tool::new(
        text(&entry["name"]),
        text(&entry["description"]),
        text(&entry["parameters"]),
        move |arguments: Map<String, Value>, _cancel: Cancellation| {
            Ok(match &answers {
                Some(answers) => answers.answer(&arguments),
                None => result.clone(),
            })
        },
    );
    let tool = match entry["read_only"].as_bool() {
        Some(read_only) => tool.read_only(read_only),
        None => tool,
    };
    let tool = match entry["mutates"].as_bool() {
        Some(mutates) => tool.mutates(mutates),
        None => tool,
    };
    match entry["max_result_chars"].as_i64() {
        Some(limit) => tool.max_result_chars(limit),
        None => tool,
    }
}

/// The MCP clients of the agent's `mcp_clients`, each started from its command line.
fn clients(members: &Value) -> Result<Vec<McpClient>, InvokeError> {
    let mut clients = Vec::new();
    for entry in members["mcp_clients"].as_array().into_iter().flatten() {
        let mut options = McpClientOptions::new();
        for (name, value) in entry.as_object().into_iter().flatten() {
            options = match name.as_str() {
                "command" => options.command(text(value)),
                other => {
                    return Err(InvokeError::new(format!(
                        "MCP client member '{other}' is not one the runner knows"
                    )))
                }
            };
        }
        clients.push(McpClient::new(options)?);
    }
    Ok(clients)
}

fn agent(
    members: &Value,
    sandbox: Option<&Sandbox>,
    clients: &[McpClient],
) -> Result<Agent, InvokeError> {
    let mut agent = Agent::new();
    for (key, value) in members.as_object().into_iter().flatten() {
        let number = || value.as_f64().unwrap_or_default();
        let count = || value.as_i64().unwrap_or_default();
        agent = match key.as_str() {
            "instructions" => agent.instructions(text(value)),
            "model_config" => agent.model_config(value.clone()),
            "preset" => agent.preset(text(value)),
            "reasoning_effort" => agent.reasoning_effort(text(value)),
            "tools" => agent.tools(value.as_array().into_iter().flatten().map(tool)),
            "tool_toggles" => agent.tool_toggles(typed::<ToolToggles>(value.clone())?),
            "max_turns" => agent.max_turns(count()),
            "max_tool_result_chars" => agent.max_tool_result_chars(count()),
            "max_total_tokens" => agent.max_total_tokens(count()),
            "context_window_tokens" => agent.context_window_tokens(count()),
            "compaction_ceiling" => agent.compaction_ceiling(count()),
            "finish_gate" => agent.finish_gate(value == &json!(true)),
            "enable_circuit_breaker" => agent.enable_circuit_breaker(value == &json!(true)),
            "mcp_clients" => agent.mcp_clients(clients),
            "subagent_definitions" => {
                agent.subagent_definitions(typed::<Vec<SubagentDefinition>>(value.clone())?)
            }
            "skill_paths" => agent.skill_paths(typed::<Vec<String>>(value.clone())?),
            "max_cost_usd" => agent.max_cost_usd(number()),
            "prompt_cost_per_million_tokens" => agent.prompt_cost_per_million_tokens(number()),
            "completion_cost_per_million_tokens" => {
                agent.completion_cost_per_million_tokens(number())
            }
            "cost_rate_provenance" => {
                agent.cost_rate_provenance(typed::<CostRateProvenance>(value.clone())?)
            }
            "on_budget_exceeded" => agent.on_budget_exceeded(text(value)),
            other => {
                return Err(InvokeError::new(format!(
                    "agent member '{other}' is not one the runner knows"
                )))
            }
        };
    }
    Ok(match sandbox {
        Some(sandbox) => agent.sandbox(sandbox),
        None => agent,
    })
}

/// A session of the agent with these prompts, and its trajectory, written to `path` too. The steps are compared without
/// their times; `timed` tells that every step had one.
fn session_trajectory(agent: &Agent, prompts: &Value, path: &Path) -> Result<Value, InvokeError> {
    let session = agent.start_session()?;
    let mut contents = Vec::new();
    let (mut kinds, mut typed_events) = (Vec::<String>::new(), Vec::new());
    for prompt in prompts.as_array().into_iter().flatten() {
        let stream = session.prompt(text(prompt))?;
        while let Some(event) = stream.next()? {
            let kind = event.event_type;
            let payload = host::to_json(&event.data)?;
            match kind.as_str() {
                "subagent" => typed_events.push(host::to_json(&typed::<SubagentEnded>(payload)?)?),
                "compaction" => typed_events
                    .push(json!({"archive_id": typed::<CompactionEnded>(payload)?.archive_id})),
                _ => {}
            }
            if kinds.last() != Some(&kind) {
                kinds.push(kind);
            }
        }
        contents.push(stream.result()?.content);
        stream.close()?;
    }
    let mut trajectory = host::to_json(&session.trajectory_with(
        SessionTrajectoryRequest::new().path(path.to_string_lossy().to_string()),
    )?)?;
    let written = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let written = written.as_ref() == Some(&trajectory);
    let same_session = trajectory["session_id"] == host::to_json(&session.id()?)?;
    session.close()?;
    let mut timed = true;
    for step in trajectory["steps"].as_array_mut().into_iter().flatten() {
        let time = step
            .as_object_mut()
            .and_then(|step| step.remove("timestamp"));
        timed &= time.is_some_and(|time| time.is_string());
    }
    // the session's id is its own in every run
    let id = trajectory["session_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let trajectory: Value = serde_json::from_str(&trajectory.to_string().replace(&id, "$session"))
        .map_err(|error| InvokeError::new(error.to_string()))?;
    Ok(
        json!({"contents": contents, "trajectory": trajectory, "written": written,
               "same_session": same_session, "timed": timed, "kinds": kinds, "typed": typed_events}),
    )
}

fn answer(
    entry: &Value,
    agent: &Agent,
    members: &Value,
    root: &Path,
) -> Result<Value, InvokeError> {
    let mut options = AgentRunRequest::new();
    if let Some(history) = entry["options"].get("history") {
        options = options.history(typed::<Vec<ChatMessage>>(history.clone())?);
    }
    let prompt = text(&entry["prompt"]);
    match entry["call"].as_str().unwrap_or("run") {
        "configuration" => Ok(host::to_json(&agent.configuration()?)?),
        "stream" => {
            let stream = agent.stream_with(prompt, options)?;
            let kept = entry["events"].as_array().cloned().unwrap_or_default();
            let mut events = Vec::new();
            while let Some(event) = stream.next()? {
                if kept.contains(&json!(event.event_type)) {
                    let data = host::to_json(&event)?["data"].clone();
                    let mut keys: Vec<String> = data
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(key, _)| key.clone())
                        .collect();
                    keys.sort();
                    events.push(json!({"event_type": event.event_type, "data_keys": keys}));
                }
            }
            let result = host::to_json(&stream.result()?)?;
            stream.close()?;
            Ok(json!({"events": events, "result": result}))
        }
        "trajectory" => {
            let path = root.join("trajectory.json");
            let trajectory = Trace::trajectory_with(
                agent.run(prompt)?,
                TraceTrajectoryRequest::new()
                    .model(text(&members["model_config"]["name"]))
                    .path(path.to_string_lossy().to_string()),
            )?;
            let trajectory = host::to_json(&trajectory)?;
            let written = fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok());
            Ok(json!({"written": written.as_ref() == Some(&trajectory), "trajectory": trajectory}))
        }
        "session_trajectory" => session_trajectory(
            agent,
            &entry["prompts"],
            &root.join("out").join("trajectory.json"),
        ),
        // The functions of a blocking run are called one at a time, those of this one together.
        "run_async" => {
            let runtime = tokio::runtime::Runtime::new()
                .map_err(|error| InvokeError::new(error.to_string()))?;
            let result = runtime.block_on(agent.run_with_async(prompt, options))?;
            Ok(host::to_json(&result)?)
        }
        _ => Ok(host::to_json(&agent.run_with(prompt, options)?)?),
    }
}

pub fn public_runs(case: &Value, storage: &str) -> Result<Value, InvokeError> {
    let mock = std::env::var("ISH_CONFORMANCE_MOCK_URL").unwrap_or_default();
    let io = |error: std::io::Error| InvokeError::new(error.to_string());
    let mut results = Map::new();
    for entry in case["runs"].as_array().into_iter().flatten() {
        let key = text(&entry["key"]);
        let root = Path::new(storage).join(key);
        fs::create_dir_all(&root).map_err(io)?;
        for (name, content) in entry["files"].as_object().into_iter().flatten() {
            fs::write(root.join(name), text(content)).map_err(io)?;
        }
        for (name, data) in entry["binary_files"].as_object().into_iter().flatten() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(text(data))
                .map_err(|error| InvokeError::new(error.to_string()))?;
            fs::write(root.join(name), bytes).map_err(io)?;
        }
        let folder = root.to_string_lossy();
        let members = substitute(&entry["agent"], &folder, &mock);
        let sandbox = match entry.get("sandbox") {
            None => None,
            Some(settings) => {
                let settings = substitute(settings, &folder, &mock);
                let mut options = SandboxOptions::new();
                for (name, value) in settings.as_object().into_iter().flatten() {
                    options = match name.as_str() {
                        "root_dir" => options.root_dir(text(value)),
                        "read_only" => options.read_only(value == &json!(true)),
                        "isolated" => options.isolated(value == &json!(true)),
                        other => {
                            return Err(InvokeError::new(format!(
                                "sandbox member '{other}' is not one the runner knows"
                            )))
                        }
                    };
                }
                Some(Sandbox::new(options)?)
            }
        };
        let clients = clients(&members)?;
        let agent = agent(&members, sandbox.as_ref(), &clients)?;
        let mut found = Map::new();
        match answer(entry, &agent, &members, &root) {
            Ok(answer) => {
                for path in entry["fields"].as_array().into_iter().flatten() {
                    found.insert(text(path).to_string(), member(&answer, text(path)));
                }
            }
            Err(error) => {
                found.insert("code".into(), json!(error.code));
                let details = error.details.unwrap_or(Value::Null);
                for path in entry["error_fields"].as_array().into_iter().flatten() {
                    found.insert(text(path).to_string(), member(&details, text(path)));
                }
            }
        }
        for client in &clients {
            client.close()?;
        }
        if let Some(sandbox) = &sandbox {
            sandbox.close()?;
        }
        if let Some(name) = entry["file"].as_str() {
            found.insert(
                "file".into(),
                json!(fs::read_to_string(root.join(name)).ok()),
            );
        }
        results.insert(key.to_string(), found.into());
    }
    Ok(results.into())
}
