//! Public SDK probes for the 0.2.0 run options, fleet and WASI cases.

use crate::host::InvokeError;
use ish_harness::types::{
    AgentRunRequest, AgentRunResponse, AsyncFleetDrainResponse, AsyncJob, ModelResponse,
    SandboxWasmExecuteRequest, ToolCall,
};
use ish_harness::{
    Agent, Fleet, FleetOptions, Persistence, PersistenceOptions, Sandbox, SandboxOptions, Subagent,
    Tool,
};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn prompt(case: &Value) -> &str {
    case["user_prompt"].as_str().unwrap_or_default()
}

fn make_agent(
    path: &Path,
    seen: Arc<Mutex<Vec<String>>>,
    calls: Arc<Mutex<Vec<String>>>,
) -> Result<(Agent, Persistence), InvokeError> {
    let echo = Tool::new(
        "echo",
        "Execute an approved action.",
        "value: string",
        move |args, _| {
            let value = args["value"].as_str().unwrap_or_default().to_string();
            calls.lock().push(value.clone());
            Ok(value)
        },
    )
    .requires_approval(true);
    let persistence = Persistence::new(PersistenceOptions::new().path(path.to_string_lossy()))?;
    let agent =
        Agent::new()
            .name("assistant")
            .persistence(persistence.clone())
            .tools([echo])
            .model_handler(move |request, _chunks| {
                let mut messages = seen.lock();
                if messages.is_empty() {
                    messages.extend(request.messages.iter().filter(|m| m.role != "system").map(
                        |m| {
                            format!(
                                "{}:{}",
                                m.role,
                                m.content
                                    .iter()
                                    .flatten()
                                    .filter_map(|part| match part {
                                        ish_harness::types::ContentPart::TextPart(text) =>
                                            Some(text.text.as_str()),
                                        _ => None,
                                    })
                                    .collect::<String>()
                            )
                        },
                    ));
                }
                if request.messages.iter().any(|m| m.role == "tool") {
                    Ok(ModelResponse::new().content("done"))
                } else {
                    let call = ToolCall::new()
                        .id("call-1")
                        .name("echo")
                        .arguments(json!({"value": "approved"}).as_object().unwrap().clone());
                    Ok(ModelResponse::new().tool_calls([call]))
                }
            });
    Ok((agent, persistence))
}

pub fn agent_run_options(case: &Value) -> Result<Value, InvokeError> {
    let options: AgentRunRequest = serde_json::from_value(case["run_options"].clone())
        .map_err(|error| InvokeError::new(error.to_string()))?;
    let dir = std::env::temp_dir().join(format!("ish-run-options-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).map_err(|error| InvokeError::new(error.to_string()))?;
    let persistences: Mutex<Vec<Persistence>> = Mutex::new(Vec::new());
    let outcome = (|| {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (first_agent, first_store) =
            make_agent(&dir.join("first.db"), seen.clone(), calls.clone())?;
        persistences.lock().push(first_store);
        let first = first_agent.run_with(prompt(case), options.clone().resume_checkpoint(false))?;
        let (second_agent, second_store) = make_agent(
            &dir.join("second.db"),
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
        )?;
        persistences.lock().push(second_store);
        let second = second_agent.run_with(prompt(case), options.resume_checkpoint(true));
        let rejected = second
            .err()
            .is_some_and(|error| error.message().contains("has no checkpoint to resume"));
        Ok(
            json!({"content": first.content, "tool_calls": calls.lock().len(),
            "tool_arguments": *calls.lock(), "provider_messages": *seen.lock(),
            "trace_id": first.trace_id, "resume_without_checkpoint_rejected": rejected}),
        )
    })();
    // Every store is closed when the case ends.
    for persistence in persistences.lock().iter() {
        let _ = persistence.close();
    }
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

fn fleet() -> Result<Fleet, ish_harness::errors::Error> {
    Fleet::new(
        [Subagent::new(
            "researcher",
            "Researches a topic.",
            |args, _| {
                Ok(format!(
                    "Notes on {}",
                    args["prompt"].as_str().unwrap_or_default()
                ))
            },
        )],
        FleetOptions::new(),
    )
}

fn fleet_form(drained: AsyncFleetDrainResponse, jobs: Vec<AsyncJob>) -> Value {
    json!({"idle": drained.idle, "running": drained.running,
        "statuses": jobs.iter().map(|job| &job.status).collect::<Vec<_>>(),
        "results": jobs.iter().map(|job| &job.result).collect::<Vec<_>>()})
}

pub fn fleet_drains_to_completed(case: &Value) -> Result<Value, InvokeError> {
    let blocking = fleet()?;
    blocking.launch("researcher", prompt(case))?;
    let b = fleet_form(blocking.drain()?, blocking.list()?);
    blocking.close()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| InvokeError::new(error.to_string()))?;
    let a = runtime.block_on(async {
        let asynchronous = fleet()?;
        asynchronous
            .launch_async("researcher", prompt(case))
            .await?;
        let drained = asynchronous.drain_async().await?;
        let jobs = asynchronous.list_async().await?;
        asynchronous.close_async().await?;
        Ok::<Value, ish_harness::errors::Error>(fleet_form(drained, jobs))
    })?;
    Ok(json!({"blocking": b, "asynchronous": a}))
}

pub fn wasi_module_bytes(case: &Value) -> Result<Value, InvokeError> {
    let hex = case["module_hex"].as_str().unwrap_or_default();
    if hex.len() % 2 != 0 || !hex.is_ascii() {
        return Err(InvokeError::new("invalid module hex"));
    }
    let module = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| InvokeError::new(error.to_string()))?;
    let profile = json!({"required_isolation": "runtime",
        "limits": {"wall_time_ms": 1000, "memory_bytes": 131072, "output_bytes": 64}});
    let sandbox = Sandbox::new(SandboxOptions::new())?;
    let result = sandbox.run_wasi_module_with(
        module,
        SandboxWasmExecuteRequest::new()
            .profile(profile)
            .fuel_limit(100000),
    );
    sandbox.close()?;
    let result = result?;
    let hex_bytes = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    Ok(
        json!({"exit_code": result.exit_code, "timed_out": result.timed_out,
        "output_truncated": result.output_truncated, "stdout_hex": hex_bytes(&result.stdout),
        "stderr_hex": hex_bytes(&result.stderr)}),
    )
}

fn tool_name_of(item: &Value) -> String {
    let name = match item.get("function") {
        Some(function) => &function["name"],
        None => &item["name"],
    };
    name.as_str().unwrap_or_default().to_string()
}

/// A run that gives only some host members is served exactly the members Rust chose, member by member: the run's own where it gave one, the
/// agent's for every other member.
fn agent_run_host_members_merge(case: &Value) -> Result<Value, InvokeError> {
    let offered: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let called: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let tool_named = |name: &'static str| {
        let called = called.clone();
        Tool::new(
            name,
            format!("The {name} tool."),
            "value: string",
            move |_, _| {
                called.lock().push(name.to_string());
                Ok(name.to_string())
            },
        )
    };
    let seen = offered.clone();
    let agent_events = events.clone();
    let agent = Agent::new()
        .name("assistant")
        .tools([tool_named("agent_tool")])
        .on_event(move |_| {
            agent_events[0].fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .model_handler(move |request, _chunks| {
            let names: Vec<String> = request.tools.iter().map(tool_name_of).collect();
            seen.lock().push(names.clone());
            if request.messages.iter().any(|m| m.role == "tool") || names.is_empty() {
                Ok(ModelResponse::new().content("done"))
            } else {
                let call = ToolCall::new()
                    .id("call-1")
                    .name(names[0].clone())
                    .arguments(json!({"value": "x"}).as_object().unwrap().clone());
                Ok(ModelResponse::new().tool_calls([call]))
            }
        });
    let observed = |response: AgentRunResponse| {
        json!({"content": response.content,
            "tools_offered": std::mem::take(&mut *offered.lock()),
            "tools_called": std::mem::take(&mut *called.lock()),
            "agent_events_seen": events[0].swap(0, Ordering::SeqCst) > 0,
            "run_events_seen": events[1].swap(0, Ordering::SeqCst) > 0})
    };
    let tools_only = observed(agent.run_with(
        prompt(case),
        AgentRunRequest::new().tools([tool_named("run_tool")]),
    )?);
    let run_events = events.clone();
    let events_only = observed(agent.run_with(
        prompt(case),
        AgentRunRequest::new().on_event(move |_| {
            run_events[1].fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    )?);
    Ok(json!({"tools_only": tools_only, "events_only": events_only}))
}

/// A host member (`tools`) given to one run replaces the agent's for that run only; the next run is the agent's again.
pub fn agent_run_host_overrides(case: &Value) -> Result<Value, InvokeError> {
    if case.get("scenario").and_then(Value::as_str) == Some("members_merge") {
        return agent_run_host_members_merge(case);
    }
    let offered: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let called: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let tool_named = |name: &'static str| {
        let called = called.clone();
        Tool::new(
            name,
            format!("The {name} tool."),
            "value: string",
            move |_, _| {
                called.lock().push(name.to_string());
                Ok(name.to_string())
            },
        )
    };
    let seen = offered.clone();
    let agent = Agent::new()
        .name("assistant")
        .tools([tool_named("agent_tool")])
        .model_handler(move |request, _chunks| {
            let names: Vec<String> = request.tools.iter().map(tool_name_of).collect();
            seen.lock().push(names.clone());
            if request.messages.iter().any(|m| m.role == "tool") || names.is_empty() {
                Ok(ModelResponse::new().content("done"))
            } else {
                let call = ToolCall::new()
                    .id("call-1")
                    .name(names[0].clone())
                    .arguments(json!({"value": "x"}).as_object().unwrap().clone());
                Ok(ModelResponse::new().tool_calls([call]))
            }
        });
    let over = agent.run_with(
        prompt(case),
        AgentRunRequest::new().tools([tool_named("run_tool")]),
    )?;
    let over_offered = std::mem::take(&mut *offered.lock());
    let over_called = std::mem::take(&mut *called.lock());
    let plain = agent.run(prompt(case))?;
    let plain_offered = std::mem::take(&mut *offered.lock());
    let plain_called = std::mem::take(&mut *called.lock());
    Ok(
        json!({"content": over.content, "tools_offered": over_offered, "tools_called": over_called,
        "next_run": {"content": plain.content, "tools_offered": plain_offered, "tools_called": plain_called}}),
    )
}

/// A Fleet registers its subagents in the caller's order: the names Rust keeps, read after one more is registered.
pub fn fleet_registered_order(_case: &Value) -> Result<Value, InvokeError> {
    let subagents = ["zeta", "alpha", "mid"].map(|name| {
        Subagent::new(name, format!("The {name} subagent."), |_, _| {
            Ok("done".to_string())
        })
    });
    let fleet = Fleet::new(
        subagents,
        FleetOptions::new().db_path("").sqlite_synchronous(""),
    )?;
    let handle = ish_harness::conformance::handle_of_fleet(&fleet)?;
    let registered = crate::host::invoke(
        "async_fleet.register_subagent",
        json!({"handle": handle, "name": "extra"}),
    )?;
    fleet.close()?;
    Ok(json!({"subagents": registered["subagents"], "registered": registered["registered"]}))
}
