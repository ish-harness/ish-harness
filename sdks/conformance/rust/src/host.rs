//! The Rust runner's glue over the generated `ish-harness` SDK: one shared client, the typed call of an operation from
//! a JSON payload (`dispatch.rs`, generated), the coded error shape every probe reads and the host handlers (tools,
//! host model, lifecycle, policy decision) every agent probe builds from a plain closure.

use ish_harness::errors::Error;
use ish_harness::types::{
    AgentRunRequest, HostModelRequest, LifecycleRequest, ModelResponse, StreamEvent,
};
use ish_harness::Cancellation;
use ish_harness::{Agent, AsyncSubagent, AsyncTool, Subagent, Tool};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// An SDK error as the probes read it: Rust's message, code and details, and the host error that caused it.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct InvokeError {
    pub message: String,
    pub code: Option<String>,
    pub details: Option<Value>,
    pub cause: Option<String>,
}

impl InvokeError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            details: None,
            cause: None,
        }
    }

    pub fn from_error(error: &Error) -> Self {
        Self {
            message: error.message().to_string(),
            code: error.code().map(str::to_string),
            details: Some(Value::Object(error.raw_details().clone()))
                .filter(|details| details.as_object().is_none_or(|o| !o.is_empty())),
            cause: error.cause().map(|cause| cause.to_string()),
        }
    }
}

impl From<Error> for InvokeError {
    fn from(error: Error) -> Self {
        InvokeError::from_error(&error)
    }
}

pub fn typed<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|e| {
        Error::new(
            e.to_string(),
            Some("invalid_argument"),
            serde_json::Map::new(),
            None,
        )
    })
}

pub fn to_json<T: Serialize>(value: T) -> Result<Value, Error> {
    serde_json::to_value(value)
        .map_err(|e| Error::new(e.to_string(), None, serde_json::Map::new(), None))
}

// ---- the native bridge (the runner reaches the core in-process, as the other runners reach it through their loader) ----------

fn decode_envelope(text: Option<String>) -> Result<Value, Error> {
    use std::ffi::{CStr, CString};
    let raw = text.and_then(|text| CString::new(text).ok());
    let answer = unsafe {
        let out = ish_core::ffi::c_api::ish_ffi_envelope_normalize(
            raw.as_ref().map_or(std::ptr::null(), |raw| raw.as_ptr()),
        );
        if out.is_null() {
            None
        } else {
            let owned = CStr::from_ptr(out).to_string_lossy().into_owned();
            ish_core::ffi::ish_ffi_free(out);
            Some(owned)
        }
    };
    let text = answer.ok_or_else(|| {
        Error::new(
            "native answered null",
            Some("native_null"),
            serde_json::Map::new(),
            None,
        )
    })?;
    let answer: Value = serde_json::from_str(&text).map_err(|error| {
        Error::new(
            error.to_string(),
            Some("envelope_malformed"),
            serde_json::Map::new(),
            None,
        )
    })?;
    if answer["ok"].as_bool() == Some(true) {
        return Ok(answer.get("data").cloned().unwrap_or(Value::Null));
    }
    Err(Error::new(
        answer["error"].as_str().unwrap_or_default(),
        answer["code"].as_str(),
        answer["details"].as_object().cloned().unwrap_or_default(),
        None,
    ))
}

/// The payload as the text Rust reads: a non-finite number travels as the bare token JSON cannot hold (the marked strings of the typed values).
fn encode_text(payload: &Value) -> String {
    let mut text = payload.to_string();
    for (mark, token) in [
        ("\"\\u0000ish:NaN\\u0000\"", "NaN"),
        ("\"\\u0000ish:+Inf\\u0000\"", "Infinity"),
        ("\"\\u0000ish:-Inf\\u0000\"", "-Infinity"),
    ] {
        if text.contains(mark) {
            text = text.replace(mark, token);
        }
    }
    text
}

/// One call of the native bridge with a JSON payload: Rust's answer as JSON, or its typed error.
pub fn native(operation: &str, payload: &Value) -> Result<Value, Error> {
    use std::ffi::CString;
    let nul = |_| {
        Error::new(
            "nul byte in a native argument",
            Some("nul_byte"),
            serde_json::Map::new(),
            None,
        )
    };
    let (op, body) = (
        CString::new(operation).map_err(nul)?,
        CString::new(encode_text(payload)).map_err(nul)?,
    );
    let answer = unsafe {
        let out = ish_core::ffi::ish_ffi_call(op.as_ptr(), body.as_ptr());
        if out.is_null() {
            None
        } else {
            let owned = std::ffi::CStr::from_ptr(out).to_string_lossy().into_owned();
            ish_core::ffi::ish_ffi_free(out);
            Some(owned)
        }
    };
    decode_envelope(answer)
}

/// A value of the SDK's type from JSON Rust sent.
pub fn from_json<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|e| {
        Error::new(
            e.to_string(),
            Some("decode_failed"),
            serde_json::Map::new(),
            None,
        )
    })
}

/// The milliseconds Rust decides a wait of `timeout` seconds lasts (`ish_ffi_union_variant("WaitTimeout", ..)`), or its invalid_argument error.
pub fn wait_milliseconds(timeout: Option<f64>) -> Result<u64, Error> {
    use std::ffi::{CStr, CString};
    let (union, value) = (
        CString::new("WaitTimeout").expect("name"),
        CString::new(json!(timeout).to_string()).expect("value"),
    );
    let answer = unsafe {
        let out = ish_core::ffi::c_api::ish_ffi_union_variant(union.as_ptr(), value.as_ptr());
        if out.is_null() {
            None
        } else {
            let owned = CStr::from_ptr(out).to_string_lossy().into_owned();
            ish_core::ffi::ish_ffi_free(out);
            Some(owned)
        }
    };
    let data = decode_envelope(answer)?;
    Ok(data["milliseconds"].as_u64().unwrap_or(0))
}

/// The typed call of one operation: the payload becomes the SDK's request type, the typed response comes back as JSON.
pub fn call(operation: &str, payload: Value) -> Result<Value, Error> {
    let operation = if matches!(
        operation,
        "mcp.transport.close" | "events.durable_mailbox.close"
    ) {
        "handle.close"
    } else {
        operation
    };
    match crate::dispatch::call(operation, payload.clone()) {
        Some(answer) => answer,
        None if operation == "agent.run" => run_agent(payload, AgentHandlers::default(), None),
        None => crate::dispatch::raw(operation, &payload),
    }
}

pub fn invoke(operation: &str, payload: Value) -> Result<Value, InvokeError> {
    call(operation, payload).map_err(InvokeError::from)
}

/// `{"ok": true, "data"}` or the error envelope of a call, for the probes that read a whole envelope.
pub fn envelope(result: Result<Value, Error>) -> Value {
    match result {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(error) => {
            let mut out = json!({"ok": false, "error": error.message(), "code": error.code()});
            if !error.raw_details().is_empty() {
                out["details"] = Value::Object(error.raw_details().clone());
            }
            out
        }
    }
}

/// The envelope of one typed operation call.
pub fn call_envelope(operation: &str, payload: Value) -> Value {
    envelope(call(operation, payload))
}

/// The typed agent request of a JSON payload.
///
/// The objects a request holds are not members of its JSON form (Rust fills their handles): the handle members of the payload become the
/// class objects over those handles, set through the request's builder methods and kept alive for the process (the runner owns the handles).
pub fn agent_request(request: Value) -> Result<AgentRunRequest, Error> {
    use ish_harness::conformance as held;
    fn keep<T: Clone>(object: T) -> T {
        std::mem::forget(object.clone());
        object
    }
    let handle = |key: &str| request.get(key).and_then(Value::as_str).map(str::to_string);
    // The members the request holds as values (not as JSON) are set below: left in the JSON they would be taken for extra members.
    let mut plain = request.clone();
    if let Some(members) = plain.as_object_mut() {
        for key in [
            "tools",
            "workflows",
            "subagents",
            "blob_table_handle",
            "object_table_handle",
            "persistence_handle",
            "data_policy_handle",
            "secret_masker_handle",
            "skill_catalog_handle",
            "context_handle",
            "memory_handle",
            "sandbox_handle",
            "plan_handle",
            "event_bus_handle",
            "mcp_client_handles",
        ] {
            members.remove(key);
        }
    }
    let mut built: AgentRunRequest = typed(plain)?;
    // The tools, workflows and subagents of a request are values of its own types (their JSON form carries no host function).
    for descriptor in request["tools"].as_array().into_iter().flatten() {
        built
            .tools
            .get_or_insert_with(Vec::new)
            .push(typed(descriptor.clone())?);
    }
    for descriptor in request["workflows"].as_array().into_iter().flatten() {
        built
            .workflows
            .get_or_insert_with(Vec::new)
            .push(typed(descriptor.clone())?);
    }
    // The Rust-run children (wire key `subagents`) are `SubagentDefinition` values on `subagent_definitions`; the host-run ones come from the
    // handlers.
    built.subagent_definitions.clear();
    for definition in request["subagents"].as_array().into_iter().flatten() {
        let value: ish_harness::types::SubagentDefinition = typed(definition.clone())?;
        built.subagent_definitions.push(value);
    }
    if let Some(h) = handle("blob_table_handle") {
        built = built.blob_table(keep(held::attach_blob_table(h)));
    }
    if let Some(h) = handle("object_table_handle") {
        built = built.object_table(keep(held::attach_object_table(h)));
    }
    if let Some(h) = handle("persistence_handle") {
        built = built.persistence(keep(held::attach_persistence(h)));
    }
    if let Some(h) = handle("data_policy_handle") {
        built = built.data_policy(keep(held::attach_data_policy(h)));
    }
    if let Some(h) = handle("secret_masker_handle") {
        built = built.secret_masker(keep(held::attach_secret_masker(h)));
    }
    if let Some(h) = handle("skill_catalog_handle") {
        built = built.skills(keep(held::attach_skills(h)));
    }
    if let Some(h) = handle("context_handle") {
        built = built.context(keep(held::attach_context(h)));
    }
    if let Some(h) = handle("memory_handle") {
        built = built.memory(keep(held::attach_memory(h)));
    }
    if let Some(h) = handle("sandbox_handle") {
        built = built.sandbox(keep(held::attach_sandbox(h)));
    }
    if let Some(h) = handle("plan_handle") {
        built = built.plan(keep(held::attach_plan(h)));
    }
    if let Some(h) = handle("event_bus_handle") {
        built = built.event_bus(keep(held::attach_event_bus(h)));
    }
    if let Some(handles) = request.get("mcp_client_handles").and_then(Value::as_array) {
        built = built.mcp_clients(
            handles
                .iter()
                .filter_map(Value::as_str)
                .map(|h| keep(held::attach_mcp_client(h)))
                .collect::<Vec<_>>(),
        );
    }
    Ok(built)
}

// ---- host handlers of a run (runner-owned; the run is built through the public `Agent` and its builder methods) ------------

type BlockingFn =
    Arc<dyn Fn(String, Value, Option<&Cancellation>) -> Result<Value, Error> + Send + Sync>;
type BoxedFuture = Pin<Box<dyn Future<Output = Result<Value, Error>> + Send>>;
type AsyncFn = Arc<dyn Fn(String, Value, Option<&Cancellation>) -> BoxedFuture + Send + Sync>;

/// A host function of a tool, workflow step, subagent or MCP handler: blocking, or asynchronous (refused by a blocking call).
#[derive(Clone)]
pub enum ToolHandler {
    Blocking(BlockingFn),
    Async(AsyncFn),
}

impl ToolHandler {
    pub fn blocking<F>(run: F) -> Self
    where
        F: Fn(String, Value, Option<&Cancellation>) -> Result<Value, Error> + Send + Sync + 'static,
    {
        ToolHandler::Blocking(Arc::new(run))
    }

    pub fn asynchronous<F, Fut>(run: F) -> Self
    where
        F: Fn(String, Value, Option<&Cancellation>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, Error>> + Send + 'static,
    {
        ToolHandler::Async(Arc::new(move |name, args, cancel| {
            Box::pin(run(name, args, cancel))
        }))
    }
}

/// A host event sink of a stream: the event in, an error ends the run.
#[derive(Clone)]
pub struct StreamHandler(Arc<dyn Fn(StreamEvent) -> Result<(), Error> + Send + Sync>);

impl StreamHandler {
    pub fn blocking<F>(run: F) -> Self
    where
        F: Fn(StreamEvent, Option<&Cancellation>) -> Result<(), Error> + Send + Sync + 'static,
    {
        StreamHandler(Arc::new(move |event| run(event, None)))
    }
}

type JsonFn = Arc<dyn Fn(Value) -> Result<Value, Error> + Send + Sync>;

/// A host model, lifecycle hook or policy decision: the request as JSON in, the answer as JSON out.
#[derive(Clone)]
pub struct ModelHandler(JsonFn);
#[derive(Clone)]
pub struct LifecycleHandler(JsonFn);
#[derive(Clone)]
pub struct PolicyDecisionHandler(JsonFn);

/// A host tool, workflow or subagent of a run: its descriptor as the runner holds it and the function that serves it.
pub struct HostTool {
    pub descriptor: Value,
    pub handler: ToolHandler,
}

/// The host handlers of one run.
#[derive(Default)]
pub struct AgentHandlers {
    pub tools: Vec<HostTool>,
    pub workflows: Vec<HostTool>,
    pub host_subagents: Vec<HostTool>,
    pub stream: Option<StreamHandler>,
    pub lifecycle: Option<LifecycleHandler>,
    pub model: Option<ModelHandler>,
    pub policy_decision: Option<PolicyDecisionHandler>,
}

fn tool_from(name: &str, descriptor: Value, handler: &ToolHandler) -> Result<Tool, Error> {
    let described: Tool = if descriptor.is_null() {
        Tool::default()
    } else {
        typed(descriptor)?
    };
    let mut built = match handler.clone() {
        ToolHandler::Blocking(run) => {
            let key = name.to_string();
            Tool::new(name, "", "", move |args, cancel| {
                run(key.clone(), Value::Object(args), Some(&cancel))
            })
        }
        ToolHandler::Async(run) => {
            let key = name.to_string();
            AsyncTool::new(name, "", "", move |args, cancel| {
                run(key.clone(), Value::Object(args), Some(&cancel))
            })
        }
    };
    built.name = described.name;
    built.description = described.description;
    built.parameters = described.parameters;
    built.operation = described.operation;
    built.schema = described.schema;
    built.base_payload = described.base_payload;
    built.arguments_field = described.arguments_field;
    built.requires_approval = described.requires_approval;
    built.secret_inputs = described.secret_inputs;
    built.raw_handles = described.raw_handles;
    built.exposed_to_model = described.exposed_to_model;
    built.read_only = described.read_only;
    built.return_direct = described.return_direct;
    built.parallel_safe = described.parallel_safe;
    built.mutates = described.mutates;
    built.staged = described.staged;
    built.unfoldable = described.unfoldable;
    built.unfold_strategy = described.unfold_strategy;
    built.requires_skill = described.requires_skill;
    built.skills = described.skills;
    built.result_text_field = described.result_text_field;
    built.entity_type = described.entity_type;
    built.output_schema = described.output_schema;
    built.input_schema = described.input_schema;
    Ok(built)
}

fn subagent_from(name: &str, descriptor: Value, handler: &ToolHandler) -> Result<Subagent, Error> {
    let described: Subagent = if descriptor.is_null() {
        Subagent::default()
    } else {
        typed(descriptor)?
    };
    let mut built = match handler.clone() {
        ToolHandler::Blocking(run) => {
            let key = name.to_string();
            Subagent::new(name, "", move |args, cancel| {
                run(key.clone(), Value::Object(args), Some(&cancel))
            })
        }
        ToolHandler::Async(run) => {
            let key = name.to_string();
            AsyncSubagent::new(name, "", move |args, cancel| {
                run(key.clone(), Value::Object(args), Some(&cancel))
            })
        }
    };
    built.name = described.name;
    built.description = described.description;
    built.return_direct = described.return_direct;
    built.requires_approval = described.requires_approval;
    Ok(built)
}

/// A tool served by `handler`.
pub fn tool(name: &str, handler: ToolHandler) -> Tool {
    tool_from(name, Value::Null, &handler)
        .map(|tool| tool.name(name))
        .expect("tool")
}

/// A subagent served by `handler`.
pub fn subagent(name: &str, handler: ToolHandler) -> Subagent {
    subagent_from(name, Value::Null, &handler)
        .map(|subagent| subagent.name(name))
        .expect("subagent")
}

/// The function a request's handler member takes (`engine`, `status_lookup`, `fallback`): the handler's name is the member's. An
/// asynchronous handler has no such form in the public API (its members take blocking functions).
pub fn function_of(
    handler: &ToolHandler,
    name: &str,
) -> impl Fn(serde_json::Map<String, Value>, Cancellation) -> Result<Value, Error> + Send + Sync + 'static
{
    let (handler, name) = (handler.clone(), name.to_string());
    move |args, cancel| match &handler {
        ToolHandler::Blocking(run) => run(name.clone(), Value::Object(args), Some(&cancel)),
        ToolHandler::Async(_) => Err(Error::new(
            "an asynchronous handler cannot be set through the public request members",
            Some("invalid_argument"),
            serde_json::Map::new(),
            None,
        )),
    }
}

fn descriptor_name(descriptor: &Value) -> String {
    descriptor["name"].as_str().unwrap_or_default().to_string()
}

/// The agent a run goes through: the handlers become the agent's host values and its builder methods; what the JSON request
/// holds (its members and descriptors) stays the per-run request.
fn agent_of(request: &mut AgentRunRequest, handlers: AgentHandlers) -> Result<Agent, Error> {
    let mut agent = Agent::new();
    for host in handlers.tools {
        let name = descriptor_name(&host.descriptor);
        request.tools.get_or_insert_with(Vec::new).push(tool_from(
            &name,
            host.descriptor,
            &host.handler,
        )?);
    }
    for host in handlers.workflows {
        let name = descriptor_name(&host.descriptor);
        request
            .workflows
            .get_or_insert_with(Vec::new)
            .push(tool_from(&name, host.descriptor, &host.handler)?);
    }
    for host in handlers.host_subagents {
        let name = descriptor_name(&host.descriptor);
        request
            .subagents
            .get_or_insert_with(Vec::new)
            .push(subagent_from(&name, host.descriptor, &host.handler)?);
    }
    if let Some(StreamHandler(run)) = handlers.stream {
        agent = agent.on_event(move |event| run(event));
    }
    if let Some(LifecycleHandler(run)) = handlers.lifecycle {
        agent = agent.on_lifecycle(move |request: LifecycleRequest| run(to_json(&request)?));
    }
    if let Some(ModelHandler(run)) = handlers.model {
        agent = agent.model_handler(move |request: HostModelRequest, _chunks| {
            typed::<ModelResponse>(run(to_json(&request)?)?)
        });
    }
    if let Some(PolicyDecisionHandler(run)) = handlers.policy_decision {
        agent = agent.policy_handler(move |request| run(request));
    }
    Ok(agent)
}

/// One agent run with the handlers given; the typed response as JSON.
pub fn run_agent(
    request: Value,
    handlers: AgentHandlers,
    cancel: Option<&Cancellation>,
) -> Result<Value, Error> {
    let mut request = agent_request(request)?;
    let agent = agent_of(&mut request, handlers)?;
    request.cancellation = cancel.cloned();
    let prompt = std::mem::take(&mut request.user_prompt); // the prompt is the run's own argument, never also a per-run option
    to_json(agent.run_with(prompt, request)?)
}

/// One agent run through the asynchronous form of the call (a blocking call serves its handlers one at a time).
pub fn run_agent_async(request: Value, handlers: AgentHandlers) -> Result<Value, Error> {
    let mut request = agent_request(request)?;
    let agent = agent_of(&mut request, handlers)?;
    let prompt = std::mem::take(&mut request.user_prompt); // the prompt is the run's own argument, never also a per-run option
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    to_json(runtime.block_on(agent.run_with_async(prompt, request))?)
}

/// One agent stream with the handlers given.
pub fn open_stream(
    request: Value,
    handlers: AgentHandlers,
    cancel: Option<&Cancellation>,
) -> Result<ish_harness::AgentStream, Error> {
    let mut request = agent_request(request)?;
    let agent = agent_of(&mut request, handlers)?;
    request.cancellation = cancel.cloned();
    let prompt = std::mem::take(&mut request.user_prompt); // the prompt is the run's own argument, never also a per-run option
    agent.stream_with(prompt, request)
}

/// One streamed agent run: `on_event` sees every event as it is pulled; the run's response (null after an early stop).
pub fn stream_agent(
    request: Value,
    handlers: AgentHandlers,
    cancel: Option<&Cancellation>,
    mut on_event: impl FnMut(Value),
) -> Result<Value, Error> {
    let stream = open_stream(request, handlers, cancel)?;
    let mut failure = None;
    loop {
        match stream.next() {
            Ok(Some(event)) => on_event(serde_json::to_value(&event).expect("stream event")),
            Ok(None) => break,
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    let result = stream.result();
    let closed = stream.close();
    if let Some(error) = failure {
        return Err(error);
    }
    closed?;
    match result {
        Ok(response)
            if to_json(&response)? == to_json(ish_harness::types::AgentRunResponse::default())? =>
        {
            Ok(Value::Null)
        }
        Ok(response) => to_json(response),
        Err(error) if error.code() == Some("stream_not_finished") => Ok(Value::Null),
        Err(error) => Err(error),
    }
}

// ---- handlers from plain closures -------------------------------------------------------------------------------

/// A blocking host handler (tool, workflow step, subagent, MCP handler, ...): name and arguments in, a JSON value out.
pub fn tool_handler<F>(handler: F) -> ToolHandler
where
    F: Fn(&str, &Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    ToolHandler::blocking(move |name, args, _cancel| handler(&name, &args))
}

/// A host model: the request as JSON in, the response as JSON out.
pub fn model_handler<F>(handler: F) -> ModelHandler
where
    F: Fn(Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    ModelHandler(Arc::new(handler))
}

/// A host lifecycle hook: the request as JSON in, the replacement context (null: none) out.
pub fn lifecycle_handler<F>(handler: F) -> LifecycleHandler
where
    F: Fn(Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    LifecycleHandler(Arc::new(handler))
}

/// A host policy decision: the request as JSON in, the decision out.
pub fn policy_handler<F>(handler: F) -> PolicyDecisionHandler
where
    F: Fn(Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    PolicyDecisionHandler(Arc::new(handler))
}

/// Moves the host tools (descriptors without an `operation`) and the host subagents out of the request into the
/// handlers; the SDK composes `registered_tools` and the callback order from them.
pub fn host_primitives(
    request: &mut Value,
    handlers: &mut AgentHandlers,
    tool: &ToolHandler,
    subagent: &ToolHandler,
) -> Result<(), Error> {
    let Some(object) = request.as_object_mut() else {
        return Ok(());
    };
    if let Some(Value::Array(tools)) = object.get_mut("tools") {
        let mut kept = Vec::new();
        for descriptor in std::mem::take(tools) {
            if descriptor.get("operation").is_some_and(|op| !op.is_null()) {
                kept.push(descriptor);
            } else {
                handlers.tools.push(HostTool {
                    descriptor,
                    handler: tool.clone(),
                });
            }
        }
        *tools = kept;
    }
    // The request's `workflows` descriptors become host workflows, each served by the same handler.
    if let Some(Value::Array(workflows)) = object.remove("workflows") {
        for descriptor in workflows {
            handlers.workflows.push(HostTool {
                descriptor,
                handler: tool.clone(),
            });
        }
    }
    if let Some(Value::Array(subagents)) = object.remove("host_subagents") {
        for descriptor in subagents {
            handlers.host_subagents.push(HostTool {
                descriptor,
                handler: subagent.clone(),
            });
        }
    }
    object.remove("registered_tools");
    Ok(())
}

/// A persistence store whose records the host stores: `options` are the connector's request members.
pub fn connect_store<F>(options: Value, function: F) -> Result<ish_harness::Persistence, Error>
where
    F: Fn(Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    let mut store = ish_harness::PersistenceOptions::new();
    if !options["mode"].is_null() {
        store = store.mode(typed::<ish_harness::types::WalMode>(
            options["mode"].clone(),
        )?);
    }
    if let Some(capacity) = options["capacity"].as_i64() {
        store = store.capacity(capacity);
    }
    if !options["overflow_policy"].is_null() {
        store = store.overflow_policy(typed::<ish_harness::types::WalOverflowPolicy>(
            options["overflow_policy"].clone(),
        )?);
    }
    if let Some(flag) = options["workflow_adapter"].as_bool() {
        store = store.workflow_adapter(flag);
    }
    if let Some(flag) = options["scan_mode"].as_bool() {
        store = store.scan_mode(flag);
    }
    if !options["connector_methods"].is_null() {
        store = store.connector_methods(typed::<Vec<ish_harness::types::StorageMethod>>(
            options["connector_methods"].clone(),
        )?);
    }
    let store =
        ish_harness::Persistence::new(store.storage(
            move |request: ish_harness::types::StorageRequest| function(to_json(&request)?),
        ))?;
    ish_harness::conformance::handle_of_persistence(&store)?;
    Ok(store)
}

// ---- an in-memory host storage connector ------------------------------------------------------------------------

/// A host-owned record map served as a persistence storage connector (the connector bridge of every SDK).
#[derive(Clone, Default)]
pub struct MemoryConnector {
    rows: std::sync::Arc<parking_lot::Mutex<std::collections::HashMap<(String, String), Value>>>,
}

fn compare_values(left: Option<&Value>, right: Option<&Value>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(Value::Number(a)), Some(Value::Number(b))) => a
            .as_f64()
            .partial_cmp(&b.as_f64())
            .unwrap_or(Ordering::Equal),
        (Some(Value::String(a)), Some(Value::String(b))) => a.cmp(b),
        (Some(a), Some(b)) => a.to_string().cmp(&b.to_string()),
    }
}

impl MemoryConnector {
    pub fn get(&self, collection: &str, key: &str) -> Option<Value> {
        self.rows
            .lock()
            .get(&(collection.to_string(), key.to_string()))
            .cloned()
    }

    pub fn put(&self, collection: &str, key: &str, record: Value) {
        self.rows
            .lock()
            .insert((collection.to_string(), key.to_string()), record);
    }

    fn all(&self, collection: &str) -> Vec<Value> {
        self.rows
            .lock()
            .iter()
            .filter(|((name, _), _)| name == collection)
            .map(|(_, value)| value.clone())
            .collect()
    }

    /// The storage function of this connector, as `connect_store` takes it.
    pub fn function(&self) -> impl Fn(Value) -> Result<Value, Error> + Send + Sync + 'static {
        let this = self.clone();
        move |request| this.serve(&request)
    }

    fn serve(&self, request: &Value) -> Result<Value, Error> {
        let collection = request["collection"].as_str().unwrap_or_default();
        let key = request["key"].as_str().unwrap_or_default();
        match request["op"].as_str().unwrap_or_default() {
            "get" => Ok(self.get(collection, key).unwrap_or(Value::Null)),
            "put" => {
                self.put(collection, key, request["record"].clone());
                Ok(Value::Null)
            }
            "put_if" => {
                let mut rows = self.rows.lock();
                let slot = (collection.to_string(), key.to_string());
                let expected = request["expected_revision"].as_u64();
                let allowed = match (rows.get(&slot), expected) {
                    (Some(_), None) | (None, Some(_)) => false,
                    (None, None) => true,
                    (Some(existing), Some(expected)) => {
                        existing.get("revision").and_then(Value::as_u64) == Some(expected)
                    }
                };
                if allowed {
                    rows.insert(slot, request["record"].clone());
                }
                Ok(Value::Bool(allowed))
            }
            "query" | "scan" => {
                let mut rows: Vec<Value> = self
                    .all(collection)
                    .into_iter()
                    .filter(|row| {
                        request["filters"].as_object().is_none_or(|filters| {
                            filters.iter().all(|(k, v)| row.get(k) == Some(v))
                        })
                    })
                    .collect();
                if let Some(order_by) = request["order_by"].as_str() {
                    rows.sort_by(|a, b| {
                        compare_values(a.get(order_by), b.get(order_by))
                            .then_with(|| compare_values(a.get("key"), b.get("key")))
                    });
                    if request["descending"].as_bool() == Some(true) {
                        rows.reverse();
                    }
                }
                if let Some(limit) = request["limit"].as_u64() {
                    rows.truncate(limit as usize);
                }
                Ok(Value::Array(rows))
            }
            "delete" => Ok(Value::Bool(
                self.rows
                    .lock()
                    .remove(&(collection.to_string(), key.to_string()))
                    .is_some(),
            )),
            other => Err(Error::new(
                format!("unsupported storage operation {other}"),
                None,
                serde_json::Map::new(),
                None,
            )),
        }
    }
}

/// A graph spec (entry, nodes, edges, conditional and parallel edges, reducers) built in Rust through the graph operations; the handle of the
/// built graph.
pub fn build_graph(spec: &Value) -> Result<String, Error> {
    let mut created = serde_json::Map::new();
    for key in ["entry", "max_steps", "compensate_on_failure"] {
        if let Some(value) = spec.get(key).filter(|value| !value.is_null()) {
            created.insert(key.to_string(), value.clone());
        }
    }
    let handle = call("workflow.graph.create", Value::Object(created))?["handle"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    for node in spec["nodes"].as_array().cloned().unwrap_or_default() {
        let mut flat = node.as_object().cloned().unwrap_or_default();
        let name = flat
            .remove("id")
            .or_else(|| flat.get("name").cloned())
            .unwrap_or(Value::Null);
        flat.insert("name".to_string(), name);
        flat.insert("handle".to_string(), json!(handle));
        call("workflow.graph.add_node", Value::Object(flat))?;
    }
    for (source, targets) in spec["edges"].as_object().cloned().unwrap_or_default() {
        for target in targets.as_array().cloned().unwrap_or_default() {
            call(
                "workflow.graph.add_edge",
                json!({"handle": handle, "source": source, "target": target}),
            )?;
        }
    }
    for (source, edge) in spec["conditional_edges"]
        .as_object()
        .cloned()
        .unwrap_or_default()
    {
        call(
            "workflow.graph.add_conditional",
            json!({"handle": handle, "source": source, "branches": edge["branches"], "default": edge["default"]}),
        )?;
    }
    for (source, targets) in spec["parallel_edges"]
        .as_object()
        .cloned()
        .unwrap_or_default()
    {
        call(
            "workflow.graph.add_parallel",
            json!({"handle": handle, "source": source, "targets": targets}),
        )?;
    }
    for (name, reducer) in spec["reducers"].as_object().cloned().unwrap_or_default() {
        call(
            "workflow.graph.set_reducer",
            json!({"handle": handle, "field": name, "reducer": reducer}),
        )?;
    }
    Ok(handle)
}

/// The SecretMasker object of a handle the runner holds: the same object for every call (the last holder of an object closes its handle).
pub fn kept_masker(handle: &str) -> ish_harness::SecretMasker {
    static KEPT: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<String, ish_harness::SecretMasker>>,
    > = std::sync::OnceLock::new();
    KEPT.get_or_init(Default::default)
        .lock()
        .entry(handle.to_string())
        .or_insert_with(|| ish_harness::conformance::attach_secret_masker(handle))
        .clone()
}
