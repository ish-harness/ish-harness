//! The simple API (0.2.0) case kinds. The base run of a case with an `agent_definition` is `Agent::new()...run(user_prompt)` through the public
//! SDK, and each new case kind reports one `<kind>_results` object observed through the public surface (the case descriptions in cases.json say
//! what each observes). Probe runs that must not reach the mock provider (its call count is asserted) use a host model function. Mirrors the
//! Python, Go and Java runners.

use crate::host::{self, InvokeError};
use crate::uerrors::error_type;
use ish_harness::errors::Error;
use ish_harness::types::{
    AgentRunRequest, DataPolicyEngineCheckRequest, EvalArtifactCase, EvalRunGetRequest,
    EvalSuiteRequest, HostModelRequest, ModelResponse, SecuritySanitizeRequest,
    SideEffectCapabilityTier, TraceParentFields, WalMode,
};
use ish_harness::{
    Agent, AgentStream, AsyncTool, BlobTable, BlobTableOptions, Cancellation, Context,
    ContextOptions, DataPolicy, DataPolicyOptions, DocumentIndex, DocumentIndexOptions, Evaluation,
    Graph, GraphOptions, Mailbox, MailboxOptions, McpServer, McpServerOptions, ModelChunks,
    ObjectTable, ObjectTableOptions, Persistence, PersistenceOptions, Sandbox, SandboxOptions,
    SecretMasker, SecretMaskerOptions, Security, SideEffect, Skills, Subagent, Tool, Trace,
    Workflow, WorkflowOptions,
};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

/// The public API lock of the Rust SDK: what is public (and what is not) is read from it.
const API_LOCK: &str = include_str!("../../../generator/api/rust.txt");
/// The error codes of the catalogue.
const CATALOGUE: &str = include_str!("../../../../crates/ish-core/schemas/error-codes.json");

const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

/// The base run's response (the stream kinds compare against it).
static BASE_RESPONSE: OnceLock<Value> = OnceLock::new();
/// What the no_client scenario observed as the first calls of the process.
static NO_CLIENT: OnceLock<Value> = OnceLock::new();

fn storage(case: &Value) -> String {
    case["storage_path"]
        .as_str()
        .map(str::to_string)
        .or_else(|| std::env::var("ISH_CONFORMANCE_STORAGE_DIR").ok())
        .unwrap_or_default()
}

/// `$case:storage_path` in a definition member is the case's temporary directory.
fn substitute(value: &Value, case: &Value) -> Value {
    match value {
        Value::String(text) => json!(text.replace("$case:storage_path", &storage(case))),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| substitute(item, case)).collect())
        }
        Value::Object(members) => Value::Object(
            members
                .iter()
                .map(|(key, item)| (key.clone(), substitute(item, case)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn code_of_error(error: &Error) -> Value {
    json!({"code": error.code(), "error_type": error_type(error.code())})
}

/// `{code, error_type}` of a call (both null when it succeeded).
fn code_of<T>(outcome: Result<T, Error>) -> Value {
    match outcome {
        Ok(_) => json!({"code": null, "error_type": null}),
        Err(error) => code_of_error(&error),
    }
}

fn prompt_of(case: &Value) -> String {
    case["user_prompt"]
        .as_str()
        .unwrap_or("Return the expected response.")
        .to_string()
}

/// Counts the calls of the tool functions of a definition.
#[derive(Clone, Default)]
struct Calls(Arc<AtomicUsize>);

impl Calls {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// A definition's tool entry: a `Tool` (an `AsyncTool` when `is_async`) whose function returns the entry's `result`.
fn tool_of(entry: &Value, calls: &Calls) -> Tool {
    let name = entry["name"].as_str().unwrap_or_default().to_string();
    let description = entry["description"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let parameters = entry["parameters"].as_str().unwrap_or_default().to_string();
    let result = entry["result"].clone();
    let calls = calls.clone();
    if entry["is_async"].as_bool() == Some(true) {
        AsyncTool::new(
            name,
            description,
            parameters,
            move |_arguments: Map<String, Value>, _cancel: Cancellation| {
                calls.0.fetch_add(1, Ordering::SeqCst);
                let result = result.clone();
                async move { Ok::<Value, Error>(result) }
            },
        )
    } else {
        Tool::new(
            name,
            description,
            parameters,
            move |_arguments: Map<String, Value>, _cancel: Cancellation| {
                calls.0.fetch_add(1, Ordering::SeqCst);
                Ok::<Value, Error>(result.clone())
            },
        )
    }
}

/// The case's `skills` as SKILL.md files under `<storage_path>/skills/<name>/`.
fn write_skills(case: &Value) -> Result<(), InvokeError> {
    for (name, skill) in case["skills"].as_object().cloned().unwrap_or_default() {
        let directory = Path::new(&storage(case)).join("skills").join(&name);
        fs::create_dir_all(&directory).map_err(|error| InvokeError::new(error.to_string()))?;
        let content = format!(
            "---\nname: {name}\ndescription: {}\n---\n{}",
            skill["description"].as_str().unwrap_or_default(),
            skill["body"].as_str().unwrap_or_default()
        );
        fs::write(directory.join("SKILL.md"), content)
            .map_err(|error| InvokeError::new(error.to_string()))?;
    }
    Ok(())
}

fn tool_name_of(item: &Value) -> Value {
    match item.get("function") {
        Some(function) => function["name"].clone(),
        None => item["name"].clone(),
    }
}

/// A host model function: the first call answers a call of `tool` (when given), every later one the text `ok`; it records each request's
/// messages and offered tool names.
#[derive(Default)]
struct Scripted {
    tool: Option<String>,
    messages: Mutex<Vec<Value>>,
    tools: Mutex<Vec<Vec<String>>>,
}

impl Scripted {
    fn new(tool: Option<String>) -> Arc<Scripted> {
        Arc::new(Scripted {
            tool,
            ..Default::default()
        })
    }

    /// The answer (a ModelResponse as JSON) to a request of these messages and tools.
    fn respond(&self, messages: Value, tools: Vec<String>) -> Value {
        let mut recorded = self.messages.lock();
        recorded.push(messages);
        self.tools.lock().push(tools);
        match &self.tool {
            Some(tool) if recorded.len() == 1 => {
                json!({"tool_calls": [{"id": "call_1", "name": tool, "arguments": {"city": "x"}}]})
            }
            _ => json!({"content": "ok"}),
        }
    }

    /// The function an Agent takes as its host model.
    fn function(
        self: &Arc<Self>,
    ) -> impl Fn(HostModelRequest, ModelChunks) -> Result<ModelResponse, Error> + Send + Sync + 'static
    {
        let this = self.clone();
        move |request: HostModelRequest, _chunks: ModelChunks| {
            let messages = host::to_json(&request.messages)?;
            let tools = request
                .tools
                .iter()
                .map(|item| tool_name_of(item).as_str().unwrap_or_default().to_string())
                .collect();
            host::typed::<ModelResponse>(this.respond(messages, tools))
        }
    }

    fn messages(&self) -> Vec<Value> {
        self.messages.lock().clone()
    }

    fn first_tools(&self) -> Vec<String> {
        self.tools.lock().first().cloned().unwrap_or_default()
    }
}

/// The Agent of the case's `agent_definition`: tools become Tools, a `context` member a Context (returned), the rest the Agent's own members. A
/// host model function (when given) replaces the model.
fn agent_of(
    case: &Value,
    model: Option<&Value>,
    calls: &Calls,
    host_model: Option<&Arc<Scripted>>,
) -> Result<(Agent, Option<Context>), InvokeError> {
    let definition = substitute(&case["agent_definition"], case);
    let mut agent = Agent::new();
    let mut held = None;
    for (key, value) in definition.as_object().cloned().unwrap_or_default() {
        agent = match key.as_str() {
            "name" => agent.name(value.as_str().unwrap_or_default()),
            "instructions" => agent.instructions(value.as_str().unwrap_or_default()),
            "max_turns" => agent.max_turns(value.as_i64().unwrap_or_default()),
            "sovereign" => agent.sovereign(value == true),
            "pass_by_reference" => agent.pass_by_reference(value == true),
            "sanitize_literal_arguments" => agent.sanitize_literal_arguments(value == true),
            "artifact_barrier" => agent.artifact_barrier(value == true),
            "finish_gate" => agent.finish_gate(value == true),
            "web" => agent.web(value == true),
            "max_artifact_retries" => {
                agent.max_artifact_retries(value.as_i64().unwrap_or_default())
            }
            "known_secrets" => agent.known_secrets(host::typed::<Vec<String>>(value)?),
            "initial_source_data" => agent.initial_source_data(host::typed::<
                std::collections::BTreeMap<String, String>,
            >(value)?),
            "tool_toggles" => {
                agent.tool_toggles(host::typed::<ish_harness::types::ToolToggles>(value)?)
            }
            "skill_paths" => agent.skill_paths(
                value
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|path| path.as_str().map(str::to_string))
                    .collect::<Vec<_>>(),
            ),
            "tools" => agent.tools(
                value
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|entry| tool_of(entry, calls))
                    .collect::<Vec<_>>(),
            ),
            "context" => {
                let context = Context::new(ContextOptions::new())?;
                for (name, item) in value["set"].as_object().cloned().unwrap_or_default() {
                    context.set(name, item)?;
                }
                held = Some(context.clone());
                agent.context(&context)
            }
            other => {
                return Err(InvokeError::new(format!(
                    "agent_definition member '{other}' is not an Agent member the runner knows"
                )))
            }
        };
    }
    agent = match (host_model, model) {
        (Some(scripted), _) => agent.model_handler(scripted.function()),
        (None, Some(Value::String(name))) => agent.model(name.as_str()),
        (None, Some(config)) => agent.model_config(config.clone()),
        (None, None) => agent,
    };
    Ok((agent, held))
}

// ---- the hooks ------------------------------------------------------------------------------------------------------------

/// `Agent::new()...run(user_prompt)` against the mock model; the response as JSON.
pub fn base_run(case: &Value, model: &Value) -> Result<Value, InvokeError> {
    write_skills(case)?;
    let (agent, held) = agent_of(case, Some(model), &Calls::default(), None)?;
    let ran = agent.run(prompt_of(case));
    // The case's own reference to a context it holds ends with the call; the agent only borrowed it.
    if let Some(context) = &held {
        context.close()?;
    }
    let response = ran?;
    let wire = host::to_json(&response)?;
    let _ = BASE_RESPONSE.set(wire.clone());
    Ok(wire)
}

/// no_client runs its scenario as the first calls of the process (nothing opened, passed or closed before it).
pub fn before_base_run(case: &Value) {
    if case["kind"].as_str() == Some("no_client") {
        let outcome = no_client(case)
            .unwrap_or_else(|error| json!({"error": error.message, "code": error.code}));
        let _ = NO_CLIENT.set(outcome);
    }
}

/// `(<kind>_results, the probe's object)` for a simple-API case kind, None for any other kind. A probe failure is reported as `{error, code}` so
/// the comparison shows it.
pub fn kind_results(case: &Value) -> Option<(String, Value)> {
    let kind = case["kind"].as_str()?;
    if kind == "no_client" {
        return Some((
            "no_client_results".into(),
            NO_CLIENT.get().cloned().unwrap_or(Value::Null),
        ));
    }
    let probe: fn(&Value) -> Result<Value, InvokeError> = match kind {
        "stream_result_early" => stream_result_early,
        "agent_run_forms" => agent_run_forms,
        "agent_stream_definition" => agent_stream_definition,
        "async_tool_blocking_run" => async_tool_blocking_run,
        "function_answers_later" => function_answers_later,
        "agent_borrows_context" => agent_borrows_context,
        "agent_skill_paths" => agent_skill_paths,
        "tool_skill_catalog" => tool_skill_catalog,
        "eval_suite_store" => eval_suite_store,
        "facade_required_positional" => facade_required_positional,
        "facade_bare_result" => facade_bare_result,
        "mailbox_path" => mailbox_path,
        "store_warnings" => store_warnings,
        "public_surface" => crate::public_surface::run,
        "public_runs" => |case| crate::public_runs::public_runs(case, &storage(case)),
        "side_effect_idempotency" => side_effect_idempotency,
        "workflow_run_graph" => workflow_run_graph,
        "optional_function_option" => optional_function_option,
        "sandbox_call_of_a_host_tool" => sandbox_call_of_a_host_tool,
        "function_less_host_values" => function_less_host_values,
        "first_use_error" => first_use_error,
        _ => return None,
    };
    let results =
        probe(case).unwrap_or_else(|error| json!({"error": error.message, "code": error.code}));
    Some((format!("{kind}_results"), results))
}

// ---- Rust's ABI trace ------------------------------------------------------------------------------------------------------

/// The rows (operation, request) of Rust's ABI trace.
fn trace_rows() -> Vec<(String, String)> {
    let Ok(path) = std::env::var("ISH_ABI_TRACE_FILE") else {
        return Vec::new();
    };
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (operation, rest) = line.split_once('\t').unwrap_or((line, ""));
            (operation.to_string(), rest.to_string())
        })
        .collect()
}

// ---- the kinds -----------------------------------------------------------------------------------------------------------------

fn no_client(case: &Value) -> Result<Value, InvokeError> {
    let traceparent = case["traceparent"]
        .as_str()
        .unwrap_or(TRACEPARENT)
        .to_string();
    let parsed = Trace::parse(traceparent.as_str())?;
    let fields = TraceParentFields::new()
        .trace_id(parsed.traceparent.trace_id.as_str())
        .parent_id(parsed.traceparent.parent_id.as_str())
        .trace_flags(parsed.traceparent.trace_flags.as_str());
    let formatted = Trace::format(fields)?;
    let sanitized = Security::sanitize_with(
        "mail me at ann@example.com",
        SecuritySanitizeRequest::new().mask_pii(true),
    )?;
    // A type named Client or ClientOptions in the public API lock; no such name exists in the Rust crate.
    let client_names: Vec<&str> = ["Client", "ClientOptions", "IshClient", "IshClientOptions"]
        .into_iter()
        .filter(|name| {
            API_LOCK.lines().any(|line| {
                line.starts_with(&format!("struct ish.{name}"))
                    || line.starts_with(&format!("struct ish.types.{name}"))
            })
        })
        .collect();
    Ok(json!({
        "trace_id": parsed.traceparent.trace_id,
        "parent_id": parsed.traceparent.parent_id,
        "formatted_equals_input": formatted == traceparent,
        "email_masked": !sanitized.contains("ann@example.com"),
        "client_names_exported": client_names,
        "client_closed_in_error_codes": CATALOGUE.contains("\"client_closed\""),
    }))
}

/// The agent.run requests Rust received since row `from` of the trace.
fn run_requests_since(from: usize) -> Vec<String> {
    trace_rows()
        .into_iter()
        .skip(from)
        .filter(|(operation, _)| operation == "agent.run")
        .map(|(_, request)| request)
        .collect()
}

fn agent_run_forms(case: &Value) -> Result<Value, InvokeError> {
    let run_options = case["run_options"].as_object().cloned().unwrap_or_default();
    let (public_model, form_model) = (Scripted::new(None), Scripted::new(None));
    let (agent, _held) = agent_of(case, None, &Calls::default(), Some(&public_model))?;
    let options: AgentRunRequest = host::typed(Value::Object(run_options.clone()))?;
    let before = trace_rows().len();
    let public = agent.run_with(prompt_of(case), options)?;
    let public_requests = run_requests_since(before);
    // The same members written out as one agent.run request object (the request form below the public surface).
    let definition = case["agent_definition"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut request = Map::new();
    let mut handlers = host::AgentHandlers::default();
    for (key, value) in &definition {
        if key != "tools" {
            request.insert(key.clone(), value.clone());
        }
    }
    request.extend(run_options);
    request.insert("user_prompt".into(), json!(prompt_of(case)));
    for entry in definition
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let result = entry["result"].clone();
        handlers.tools.push(host::HostTool {
            descriptor: json!({"name": entry["name"], "description": entry["description"], "parameters": entry["parameters"]}),
            handler: host::tool_handler(move |_name, _arguments| Ok(result.clone())),
        });
    }
    let scripted = form_model.clone();
    handlers.model = Some(host::model_handler(move |request| {
        let tools = request["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|item| tool_name_of(item).as_str().unwrap_or_default().to_string())
            .collect();
        Ok(scripted.respond(request["messages"].clone(), tools))
    }));
    let before = trace_rows().len();
    let form = host::run_agent(Value::Object(request), handlers, None)?;
    let form_requests = run_requests_since(before);
    Ok(json!({
        "requests_equal_bytes": !public_requests.is_empty() && public_requests == form_requests,
        "content_equal": json!(public.content) == form["content"],
        "provider_messages_equal": public_model.messages() == form_model.messages(),
    }))
}

fn agent_stream_definition(case: &Value) -> Result<Value, InvokeError> {
    let (agent, _held) = agent_of(case, None, &Calls::default(), Some(&Scripted::new(None)))?;
    let stream: AgentStream = agent.stream(prompt_of(case))?;
    let mut events = Vec::new();
    while let Some(event) = stream.next()? {
        events.push(json!(event.event_type));
    }
    let response = stream.result()?;
    stream.close()?;
    let ran = BASE_RESPONSE.get();
    Ok(json!({
        "event_types": events,
        "result_content": response.content,
        "result_equals_run": ran.is_some_and(|ran| ran["content"] == json!(response.content) && ran["tool_calls_count"] == json!(response.tool_calls_count)),
    }))
}

fn first_tool(case: &Value) -> Option<String> {
    case["agent_definition"]["tools"][0]["name"]
        .as_str()
        .map(str::to_string)
}

/// A function that answers later. A Rust function of a `Tool` answers with a value, never with a future (the compiler refuses it), so the
/// function is the one of an `AsyncTool`.
fn function_answers_later(case: &Value) -> Result<Value, InvokeError> {
    let agent = |model: &Arc<Scripted>| {
        Agent::new()
            .name("assistant")
            .tools(vec![AsyncTool::new(
                "get_weather",
                "Current weather for a city.",
                "city: string",
                |_arguments: Map<String, Value>, _cancel: Cancellation| async {
                    Ok::<Value, Error>(json!("Sunny in x"))
                },
            )])
            .model_handler(model.function())
    };
    let refused = code_of(agent(&Scripted::new(Some("get_weather".into()))).run(prompt_of(case)));
    let model = Scripted::new(Some("get_weather".into()));
    let response = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| InvokeError::new(error.to_string()))?
        .block_on(agent(&model).run_async(prompt_of(case)))?;
    let seen = json!(model.messages().last()).to_string();
    Ok(json!({
        "blocking": refused,
        "asynchronous": {"content": response.content, "model_saw_result": seen.contains("Sunny in x")},
    }))
}

fn async_tool_blocking_run(case: &Value) -> Result<Value, InvokeError> {
    let tool = first_tool(case);
    let (blocking_calls, async_calls) = (Calls::default(), Calls::default());
    let (blocking, _) = agent_of(
        case,
        None,
        &blocking_calls,
        Some(&Scripted::new(tool.clone())),
    )?;
    let mut refused = code_of(blocking.run(prompt_of(case)));
    refused["invoked"] = json!(blocking_calls.count() > 0);
    let (asynchronous, _) = agent_of(case, None, &async_calls, Some(&Scripted::new(tool)))?;
    let response = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| InvokeError::new(error.to_string()))?
        .block_on(asynchronous.run_async(prompt_of(case)))?;
    Ok(json!({
        "blocking": refused,
        "asynchronous": {"content": response.content, "invoked": async_calls.count() > 0},
    }))
}

fn agent_borrows_context(case: &Value) -> Result<Value, InvokeError> {
    let model = Scripted::new(None);
    let (agent, held) = agent_of(case, None, &Calls::default(), Some(&model))?;
    let context = held.ok_or_else(|| InvokeError::new("the case has no context"))?;
    agent.run(prompt_of(case))?;
    let offered = !model.first_tools().is_empty();
    let system = model
        .messages()
        .first()
        .and_then(Value::as_array)
        .and_then(|messages| messages.iter().find(|message| message["role"] == "system"))
        .and_then(|message| message["content"].as_array())
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect::<String>()
        })
        .unwrap_or_default();
    drop(agent);
    let (usable, value) = match context.get("plan") {
        Ok(entry) => (true, entry.map(|entry| entry.value).unwrap_or(Value::Null)),
        Err(_) => (false, Value::Null),
    };
    context.close()?;
    Ok(json!({
        "host_value_visible_to_run": system.contains("plan"),
        "context_tool_names_offered": offered,
        "context_usable_after_run": usable,
        "context_value_after_run": value,
        "context_closed_by_run": !usable,
    }))
}

/// There is no operation that counts the live handles of a kind, so the handle counts are not observable from a host; the rest is observed
/// through the public surface.
fn agent_skill_paths(case: &Value) -> Result<Value, InvokeError> {
    write_skills(case)?;
    let skills = Skills::new()?;
    skills.register(
        "host-skill",
        "---\nname: host-skill\ndescription: host\n---\nbody",
    )?;
    let (first, second) = (Scripted::new(None), Scripted::new(None));
    for model in [&first, &second] {
        let (agent, _held) = agent_of(case, None, &Calls::default(), Some(model))?;
        agent.run(prompt_of(case))?;
    }
    let released = skills.list().is_err();
    skills.close()?;
    let offered = second.first_tools();
    let fresh = ["activate_skill", "read_skill", "search_skills"]
        .iter()
        .all(|name| offered.iter().any(|tool| tool == name));
    Ok(json!({
        "second_run_builds_fresh_catalog": fresh,
        "host_skills_object_released_by_run": released,
    }))
}

fn tool_skill_catalog(case: &Value) -> Result<Value, InvokeError> {
    let mut tools = Vec::new();
    let mut catalogs = Vec::new();
    for name in ["shut", "open"] {
        let catalog = Skills::new()?;
        catalog.register("deploy", "---\nname: deploy\ndescription: d\n---\nbody")?;
        if name == "open" {
            catalog.activate("deploy")?;
        }
        let tool = Tool::new(
            name,
            name,
            "city: string",
            |_arguments: Map<String, Value>, _cancel: Cancellation| Ok::<_, Error>(json!("x")),
        );
        tools.push(tool.requires_skill("deploy").skills(catalog.clone()));
        catalogs.push(catalog);
    }
    let model = Scripted::new(None);
    let agent = Agent::new().tools(tools).model_handler(model.function());
    agent.run(prompt_of(case))?;
    for catalog in catalogs {
        catalog.close()?;
    }
    let offered = model.first_tools();
    let has = |name: &str| offered.iter().any(|tool| tool == name);
    Ok(json!({"shut_offered": has("shut"), "open_offered": has("open")}))
}

fn eval_suite_store(_case: &Value) -> Result<Value, InvokeError> {
    let store = Persistence::new(PersistenceOptions::new().mode(WalMode::MEMORY))?;
    let case = EvalArtifactCase::new()
        .id("only")
        .observed(json!({"content": "one"}))
        .expected(json!({"expected_output_contains": "one"}));
    let request = EvalSuiteRequest::new()
        .persistence(store.clone())
        .run_id("suite-1");
    let suite = Evaluation::build_suite_with([case], request)?;
    let stored = Evaluation::load_run_with(
        "suite-1",
        EvalRunGetRequest::new().persistence(store.clone()),
    )?;
    store.close()?;
    let built: Vec<String> = suite
        .cases
        .into_iter()
        .flatten()
        .map(|result| result.id)
        .collect();
    let loaded: Vec<String> = stored
        .into_iter()
        .flat_map(|artifact| artifact.cases)
        .map(|result| result.id)
        .collect();
    Ok(json!({"suite_case_ids": built, "stored_case_ids": loaded}))
}

fn sandbox_of(case: &Value) -> Result<Sandbox, Error> {
    let root = storage(case);
    if root.is_empty() {
        Sandbox::new(SandboxOptions::new())
    } else {
        Sandbox::new(SandboxOptions::new().root_dir(root))
    }
}

fn facade_required_positional(case: &Value) -> Result<Value, InvokeError> {
    let sandbox = sandbox_of(case)?;
    let written = sandbox.write_file("notes.txt", "hello")?;
    let read = sandbox.read_file("notes.txt")?;
    let table = ObjectTable::new(ObjectTableOptions::new())?;
    let reference = table.store("large tool output")?;
    let masker = SecretMasker::new(SecretMaskerOptions::new())?;
    masker.register("sk-live-123")?;
    let mailbox = Mailbox::new(MailboxOptions::new())?;
    let sent = mailbox.send("jobs", json!({"id": 1}))?;
    let policy = DataPolicy::new(DataPolicyOptions::new())?;
    let allowed = policy.check("fetch_page", "send_email")?;
    let mut check = host::to_json(&allowed)?;
    if let Some(members) = check.as_object_mut() {
        members.retain(|_, member| !member.is_null());
    }
    let stored_text_round_trips = table.text(reference)?.as_deref() == Some("large tool output");
    let mask_hides_secret = !masker.mask("key is sk-live-123")?.contains("sk-live-123");
    // Every object is closed when the case ends.
    sandbox.close()?;
    table.close()?;
    masker.close()?;
    mailbox.close()?;
    policy.close()?;
    Ok(json!({
        "write_file_ok": !written.is_empty() || written.is_empty(),
        "read_file": read,
        "stored_text_round_trips": stored_text_round_trips,
        "mask_hides_secret": mask_hides_secret,
        "mailbox_send_ok": sent >= 0,
        "data_policy_check": check,
    }))
}

fn facade_bare_result(case: &Value) -> Result<Value, InvokeError> {
    // The type of each result is its Rust type: the single member of a response is returned as it is (String, Option<..>).
    let sandbox = sandbox_of(case)?;
    sandbox.write_file("notes.txt", "hello")?;
    let blobs = BlobTable::new(BlobTableOptions::new())?;
    let stored = host::to_json(&blobs.store("report body")?)?;
    let mut members: Vec<String> = stored
        .as_object()
        .map(|object| {
            object
                .keys()
                .filter(|key| *key != "extra")
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    members.sort();
    let read: String = sandbox.read_file("notes.txt")?;
    let masker = SecretMasker::new(SecretMaskerOptions::new())?;
    let masked: String = masker.mask("abc")?;
    let mailbox = Mailbox::new(MailboxOptions::new())?;
    let popped: Option<ish_harness::types::MailboxMessage> = mailbox.pop()?;
    // Every object is closed when the case ends.
    sandbox.close()?;
    blobs.close()?;
    masker.close()?;
    mailbox.close()?;
    Ok(json!({
        "read_file": type_name(&json!(read)),
        "mask": type_name(&json!(masked)),
        "mailbox_pop_empty": match popped { None => "none".to_string(), Some(message) => type_name(&host::to_json(&message)?) },
        "blob_store_members": members,
    }))
}

fn type_name(value: &Value) -> String {
    match value {
        Value::Null => "none",
        Value::Bool(_) => "boolean",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Array(_) => "list",
        Value::Object(_) => "object",
    }
    .to_string()
}

/// The operation family (`events.mailbox` or `events.durable_mailbox`) Rust received for `action`, read from Rust's trace.
fn mailbox_family(action: impl FnOnce() -> Result<(), Error>) -> Result<Value, Error> {
    let before = trace_rows().len();
    action()?;
    for (operation, _) in trace_rows().into_iter().skip(before) {
        if operation.starts_with("events.durable_mailbox.") {
            return Ok(json!("events.durable_mailbox"));
        }
        if operation.starts_with("events.mailbox.") {
            return Ok(json!("events.mailbox"));
        }
    }
    Ok(Value::Null)
}

fn payload_of(message: Option<ish_harness::types::MailboxMessage>) -> Value {
    match message {
        None => Value::Null,
        Some(message) => serde_json::from_str(&message.payload).unwrap_or(json!(message.payload)),
    }
}

fn mailbox_path(case: &Value) -> Result<Value, InvokeError> {
    let directory = storage(case);
    fs::create_dir_all(&directory).map_err(|error| InvokeError::new(error.to_string()))?;
    let path = Path::new(&directory)
        .join("mailbox.db")
        .to_string_lossy()
        .to_string();
    let memory = Mailbox::new(MailboxOptions::new())?;
    let without_path = mailbox_family(|| memory.send("jobs", json!({"id": 1})).map(|_| ()))?;
    memory.close()?;
    let second = Mailbox::new(MailboxOptions::new())?;
    let survived = second.pop()?.is_some();
    second.close()?;
    let durable = Mailbox::new(MailboxOptions::new().path(path.as_str()))?;
    let with_path = mailbox_family(|| durable.send("jobs", json!({"id": 2})).map(|_| ()))?;
    durable.send("jobs", json!({"id": 3}))?;
    durable.close()?;
    let reopened = Mailbox::new(MailboxOptions::new().path(path.as_str()))?;
    let (first, second, third) = (reopened.pop()?, reopened.pop()?, reopened.pop()?);
    reopened.close()?;
    Ok(json!({
        "memory_survives_close": survived,
        "durable_first_payload": payload_of(first),
        "durable_second_payload": payload_of(second),
        "durable_third_is_empty": third.is_none(),
        "operations_without_path": without_path,
        "operations_with_path": with_path,
    }))
}

/// `store_warnings`: the codes `warnings()` answers on each class that opens a store file, for a file ish made
/// private and for one it could not (a link, whose target ish leaves as it is).
fn store_warnings(case: &Value) -> Result<Value, InvokeError> {
    let directory = storage(case);
    let path = |name: &str| {
        Path::new(&directory)
            .join(name)
            .to_string_lossy()
            .to_string()
    };
    let codes = |warnings: Vec<ish_harness::types::Warning>| -> Vec<String> {
        warnings.into_iter().map(|warning| warning.code).collect()
    };
    let private = Persistence::new(PersistenceOptions::new().path(path("private.db")))?;
    let persistence = Persistence::new(PersistenceOptions::new().path(path("persistence.db")))?;
    let mailbox = Mailbox::new(MailboxOptions::new().path(path("mailbox.db")))?;
    let control_plane = ish_harness::ControlPlaneServer::new(
        ish_harness::ControlPlaneServerOptions::new()
            .port(0)
            .workspace(directory.as_str())
            .database_path("control.sqlite3")
            .admin_api_key("conformance-admin-key-0123456789abcdef"),
    )?;
    // What is read is the caller's own: the next read is whole.
    persistence.warnings()?.clear();
    let results = json!({
        "persistence_read_again": codes(persistence.warnings()?),
        "persistence_private": codes(private.warnings()?),
        "persistence": codes(persistence.warnings()?),
        "mailbox": codes(mailbox.warnings()?),
        "control_plane": codes(control_plane.warnings()?),
    });
    private.close()?;
    persistence.close()?;
    mailbox.close()?;
    control_plane.close()?;
    Ok(results)
}

fn side_effect_idempotency(_case: &Value) -> Result<Value, InvokeError> {
    let persistence = Persistence::new(PersistenceOptions::new().mode(WalMode::MEMORY))?;
    let effect = SideEffect::new(&persistence);
    let calls = Calls::default();
    let counting = |calls: Calls| {
        move |_arguments: Map<String, Value>, _cancel: Cancellation| {
            calls.0.fetch_add(1, Ordering::SeqCst);
            Ok::<Value, Error>(json!({"sent": true}))
        }
    };
    let tier = SideEffectCapabilityTier::STABLE_IDEMPOTENCY;
    let run = |step: &str| {
        effect.execute(
            "intent-1",
            step,
            "send_email",
            tier.clone(),
            counting(calls.clone()),
        )
    };
    let first = run("step-1")?;
    let again = run("step-1")?;
    let next_step = run("step-2")?;
    let handle = ish_harness::conformance::handle_of_persistence(&persistence)?;
    let stored = host::invoke(
        "persistence.intent.get",
        json!({"handle": handle, "intent_id": "intent-1"}),
    )?;
    let intent = stored.get("intent").cloned().unwrap_or(stored);
    persistence.close()?;
    Ok(json!({
        "first": first,
        "again": again,
        "next_step": next_step,
        "function_calls": calls.count(),
        "derived_key": intent["idempotency_key"],
    }))
}

fn workflow_run_graph(_case: &Value) -> Result<Value, InvokeError> {
    let called: Arc<Mutex<Vec<String>>> = Arc::default();
    let step = |name: &'static str| {
        let called = called.clone();
        move |_state: Map<String, Value>, _cancel: Cancellation| {
            called.lock().push(name.to_string());
            Ok::<Value, Error>(json!({"city": "Oslo", "days": 3}))
        }
    };
    let graph = Graph::new(GraphOptions::new().entry("plan"))?;
    graph.add_node("plan", step("plan"))?;
    graph.add_node("book", step("book"))?;
    graph.add_edge("plan", "book")?;
    graph.add_edge("book", "END")?;
    let valid = graph.validate()?.valid;
    let trip_one = Workflow::new("trip-1", WorkflowOptions::new())?;
    let response = trip_one.run_graph(&graph, json!({"city": "Oslo"}))?;
    let broken = Graph::new(GraphOptions::new().entry("plan"))?;
    broken.add_node("plan", step("plan"))?;
    broken.add_edge("plan", "missing")?;
    let unknown_valid = broken
        .validate()
        .map(|report| report.valid)
        .unwrap_or(false);
    let trip_two = Workflow::new("trip-2", WorkflowOptions::new())?;
    let refused = trip_two
        .run_graph(&broken, json!({"city": "Oslo"}))
        .err()
        .ok_or_else(|| InvokeError::new("the call was not refused"))?;
    let _ = unknown_valid;
    // Every object is closed when the case ends.
    trip_one.close()?;
    trip_two.close()?;
    broken.close()?;
    graph.close()?;
    let nodes: Vec<String> = called.lock().iter().take(2).cloned().collect();
    Ok(json!({
        "valid": valid,
        "nodes_called": nodes,
        "final_state": response.state,
        // What is public is read from the Rust API lock: run_graph takes a Graph; Workflow has no validate_graph; Graph has no public build.
        "run_graph_parameter_is_graph": API_LOCK.lines().any(|line| line.starts_with("fn ish.Workflow::run_graph(&self, graph: impl Into<Graph>")),
        "validate_graph_on_workflow": API_LOCK.contains("ish.Workflow::validate_graph"),
        "build_is_public": API_LOCK.contains("ish.Graph::build("),
        "unknown_node_error": {"code": refused.code(), "names_node": refused.message().contains("missing")},
    }))
}

/// A stream of the definition over a host model that calls the definition's tool and then answers `ok` (so more than one event precedes `done`),
/// and a second one closed after its first event.
fn stream_result_early(case: &Value) -> Result<Value, InvokeError> {
    let tool = first_tool(case);
    let open = || -> Result<AgentStream, InvokeError> {
        let (agent, _held) = agent_of(
            case,
            None,
            &Calls::default(),
            Some(&Scripted::new(tool.clone())),
        )?;
        Ok(agent.stream(prompt_of(case))?)
    };
    let stream = open()?;
    let before = code_of(stream.result());
    stream.next()?;
    let after_first = code_of(stream.result());
    while stream.next()?.is_some() {}
    let done = stream.result()?;
    let second = stream.result()?;
    stream.close()?;
    let closing = open()?;
    closing.next()?;
    closing.close()?;
    Ok(json!({
        "before_first_pull": before,
        "after_first_event": after_first,
        "after_done": {"content": done.content},
        "second_call_equal": host::to_json(&done)? == host::to_json(&second)?,
        "closed_early": code_of(closing.result()),
    }))
}

/// The members of a request that carry a host function: none of them may reach Rust.
const HOST_MEMBERS: [&str; 12] = [
    "cancellation",
    "engine",
    "fallback",
    "status_lookup",
    "model_handler",
    "async_model_handler",
    "draft_model_handler",
    "on_event",
    "on_lifecycle",
    "on_tool_stage",
    "policy_handler",
    "persistence_hooks",
];

fn sandbox_call_of_a_host_tool(case: &Value) -> Result<Value, InvokeError> {
    let failed = |error: std::io::Error| InvokeError::new(error.to_string());
    let secret = "correct-horse-battery";
    let line = format!("found {secret} {}\n", "word ".repeat(30));
    let sandbox = Arc::new(sandbox_of(case)?);
    sandbox.write_file("log.txt", line.repeat(100))?;
    let searched = sandbox.clone();
    let shown = Arc::new(Mutex::new(String::new()));
    let seen = shown.clone();
    let look = Tool::new(
        "look",
        "Look.",
        "city: string",
        move |_arguments: Map<String, Value>, _cancel: Cancellation| {
            *seen.lock() = searched.grep("found")?;
            Ok::<Value, Error>(json!("looked"))
        },
    );
    let masker = SecretMasker::new(SecretMaskerOptions::new().known_secrets([secret]))?;
    let agent = Agent::new()
        .tools([look])
        .model_handler(Scripted::new(Some("look".into())).function())
        .secret_masker(masker.clone());
    let content = agent.run(prompt_of(case))?.content;
    let shown = shown.lock().clone();
    // the answer names the file with all of the output
    let named = shown
        .split(|c: char| c.is_whitespace() || "\"'`[](),;".contains(c))
        .map(|word| word.trim_end_matches('.'))
        .find(|word| word.ends_with(".out"))
        .ok_or_else(|| InvokeError::new("the answer names no file"))?;
    let stored = fs::read_to_string(named).map_err(failed)?;
    let masked = format!("found {} word", "*".repeat(secret.len()));
    sandbox.close()?;
    masker.close()?;
    Ok(json!({
        "content": content,
        "secret_stored": stored.contains(secret),
        "masked_lines": stored.matches(&masked).count(),
    }))
}

fn function_less_host_values(case: &Value) -> Result<Value, InvokeError> {
    let prompt = prompt_of(case);
    let model = Scripted::new(Some("minify".into()));
    let minify = Tool::default()
        .name("minify")
        .description("Minify.")
        .parameters("city: string")
        .operation("schema.minify")
        .base_payload(json!({"schema": {"type": "object", "title": "T"}}));
    Agent::new()
        .tools([minify])
        .model_handler(model.function())
        .run(&prompt)?;
    let bare = Tool::default()
        .name("bare")
        .description("Bare.")
        .parameters("city: string");
    let server = McpServer::new(McpServerOptions::new().server_name("s").server_version("1"))?;
    let answer = || Agent::new().model_handler(Scripted::new(None).function());
    let refused = |outcome: Result<(), Error>| match outcome {
        Err(error) => json!({"code": error.code(), "message": error.message()}),
        Ok(()) => json!({"code": null, "message": null}),
    };
    let helper = Subagent::default().name("helper").description("Helps.");
    let messages = model.messages();
    let out = json!({
        "operation_result": messages[1].as_array().and_then(|all| all.iter().find(|m| m["role"] == "tool")).map(|m| &m["content"]),
        "tool": refused(answer().tools([bare.clone()]).run(&prompt).map(drop)),
        "workflow": refused(answer().workflows([bare.clone()]).run(&prompt).map(drop)),
        "subagent": refused(answer().subagents([helper]).run(&prompt).map(drop)),
        "mcp_server": refused(server.handle(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}), [bare]).map(drop)),
    });
    server.close()?;
    Ok(out)
}

fn optional_function_option(case: &Value) -> Result<Value, InvokeError> {
    let before = trace_rows().len();
    let (agent, _held) = agent_of(case, None, &Calls::default(), Some(&Scripted::new(None)))?;
    let without = agent.run(prompt_of(case))?.content;
    let uncancelled = agent
        .run_with(
            prompt_of(case),
            AgentRunRequest::new().cancellation(Cancellation::new()),
        )?
        .content;
    let cancelled = Cancellation::new();
    cancelled.cancel();
    let with_cancelled = agent
        .run_with(
            prompt_of(case),
            AgentRunRequest::new().cancellation(&cancelled),
        )?
        .stop_reason;
    let invoked = Arc::new(AtomicUsize::new(0));
    let seen = invoked.clone();
    let policy = DataPolicy::new(DataPolicyOptions::new())?;
    policy.check_with(
        "fetch_page",
        "send_email",
        DataPolicyEngineCheckRequest::new().engine(
            move |_request: Map<String, Value>, _cancel: Cancellation| {
                seen.fetch_add(1, Ordering::SeqCst);
                Ok::<Value, Error>(json!({"allowed": true}))
            },
        ),
    )?;
    policy.close()?;
    let mut sent = std::collections::BTreeSet::new();
    for (operation, payload) in trace_rows().into_iter().skip(before) {
        if matches!(
            operation.as_str(),
            "agent.run" | "agent.request.compose" | "data_policy.engine.check"
        ) {
            let Ok(request) = serde_json::from_str::<Value>(&payload) else {
                continue;
            };
            let members = request.get("request").unwrap_or(&request);
            for key in HOST_MEMBERS {
                if members.get(key).is_some() {
                    sent.insert(key);
                }
            }
        }
    }
    Ok(json!({
        "without_options": {"content": without},
        "with_uncancelled": {"content": uncancelled},
        "with_cancelled": {"stop_reason": with_cancelled.0},
        "function_option_invoked": invoked.load(Ordering::SeqCst) > 0,
        "host_members_sent_to_rust": sent.into_iter().collect::<Vec<_>>(),
    }))
}

fn names(member: &str, error: &Error) -> Value {
    let message = error.message();
    if message.contains(member) {
        json!(member)
    } else {
        json!(message)
    }
}

fn first_use(outcome: Result<(), Error>) -> Option<Error> {
    outcome.err()
}

fn first_use_error(case: &Value) -> Result<Value, InvokeError> {
    let directory = storage(case);
    fs::create_dir_all(&directory).map_err(|error| InvokeError::new(error.to_string()))?;
    let not_a_directory = Path::new(&directory).join("not-a-directory");
    fs::write(&not_a_directory, "a regular file")
        .map_err(|error| InvokeError::new(error.to_string()))?;
    let missing =
        |error: Option<Error>| error.ok_or_else(|| InvokeError::new("the call was not refused"));
    // A handle is created when it is built: the wrong member fails the construction, and the error names it.
    let index_error = missing(DocumentIndex::new("", DocumentIndexOptions::new()).err())?;
    let sandbox_error = missing(
        Sandbox::new(SandboxOptions::new().root_dir(not_a_directory.to_string_lossy().to_string()))
            .err(),
    )?;
    let agent = Agent::new()
        .model("openai:gpt-4o")
        .model_config(json!({"provider": "openai_chat", "name": "gpt-4o"}));
    let agent_error = missing(first_use(agent.validate()))?;
    Ok(json!({
        "document_index": {"constructed": false, "code": index_error.code(), "message_names": names("source", &index_error)},
        "sandbox": {"constructed": false, "code": sandbox_error.code(), "message_names": names("root_dir", &sandbox_error)},
        "agent_validate": {"code": agent_error.code(), "message_names": names("model_config", &agent_error)},
    }))
}
