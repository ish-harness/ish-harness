//! Public SDK probes for the 0.2.0 run options, fleet and WASI cases.

use crate::host::InvokeError;
use ish_harness::types::{
    AgentRunRequest, AsyncFleetDrainResponse, AsyncJob, ModelResponse, SandboxWasmExecuteRequest,
    ToolCall,
};
use ish_harness::{Agent, Fleet, Persistence, Sandbox, Subagent, Tool};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

fn prompt(case: &Value) -> &str {
    case["user_prompt"].as_str().unwrap_or_default()
}

fn make_agent(path: &Path, seen: Arc<Mutex<Vec<String>>>, calls: Arc<Mutex<Vec<String>>>) -> Agent {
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
    Agent::new()
        .name("assistant")
        .persistence(Persistence::new().path(path.to_string_lossy()))
        .tools([echo])
        .model_handler(move |request, _chunks| {
            let mut messages = seen.lock();
            if messages.is_empty() {
                messages.extend(
                    request
                        .messages
                        .iter()
                        .filter(|m| m.role != "system")
                        .map(|m| {
                            format!("{}:{}", m.role, m.content.as_deref().unwrap_or_default())
                        }),
                );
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
        })
}

pub fn agent_run_options(case: &Value) -> Result<Value, InvokeError> {
    let options: AgentRunRequest = serde_json::from_value(case["run_options"].clone())
        .map_err(|error| InvokeError::new(error.to_string()))?;
    let dir = std::env::temp_dir().join(format!("ish-run-options-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).map_err(|error| InvokeError::new(error.to_string()))?;
    let outcome = (|| {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let first = make_agent(&dir.join("first.db"), seen.clone(), calls.clone())
            .run_with(prompt(case), options.clone().resume_checkpoint(false))?;
        let second = make_agent(
            &dir.join("second.db"),
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
        )
        .run_with(prompt(case), options.resume_checkpoint(true));
        let rejected = second
            .err()
            .is_some_and(|error| error.message().contains("has no checkpoint to resume"));
        Ok(
            json!({"content": first.content, "tool_calls": calls.lock().len(),
            "tool_arguments": *calls.lock(), "provider_messages": *seen.lock(),
            "trace_id": first.trace_id, "resume_without_checkpoint_rejected": rejected}),
        )
    })();
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

fn fleet() -> Fleet {
    Fleet::new([Subagent::new(
        "researcher",
        "Researches a topic.",
        |args, _| {
            Ok(format!(
                "Notes on {}",
                args["prompt"].as_str().unwrap_or_default()
            ))
        },
    )])
}

fn fleet_form(drained: AsyncFleetDrainResponse, jobs: Vec<AsyncJob>) -> Value {
    json!({"idle": drained.idle, "running": drained.running,
        "statuses": jobs.iter().map(|job| &job.status).collect::<Vec<_>>(),
        "results": jobs.iter().map(|job| &job.result).collect::<Vec<_>>()})
}

pub fn fleet_drains_to_completed(case: &Value) -> Result<Value, InvokeError> {
    let blocking = fleet();
    blocking.launch("researcher", prompt(case))?;
    let b = fleet_form(blocking.drain()?, blocking.list()?);
    blocking.close()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| InvokeError::new(error.to_string()))?;
    let a = runtime.block_on(async {
        let asynchronous = fleet();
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
    let result = Sandbox::new().run_wasi_module_with(
        module,
        SandboxWasmExecuteRequest::new()
            .profile(profile)
            .fuel_limit(100000),
    )?;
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
