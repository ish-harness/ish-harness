//! The Rust runner's glue over the generated `ish-harness` SDK: one shared client, the typed call of an operation from
//! a JSON payload (`dispatch.rs`, generated), the coded error shape every probe reads and the host handlers (tools,
//! host model, lifecycle, policy decision) every agent probe builds from a plain closure.

use ish_harness::conformance::{AgentHandlers, HostTool, LifecycleHandler, ModelHandler, PolicyDecisionHandler, ToolHandler};
use ish_harness::errors::Error;
use ish_harness::types::{AgentRunRequest, ModelResponse};
use ish_harness::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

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
                .filter(|details| details.as_object().map_or(true, |o| !o.is_empty())),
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
    serde_json::from_value(value)
        .map_err(|e| Error::new(e.to_string(), Some("invalid_argument"), None, None))
}

pub fn to_json<T: Serialize>(value: T) -> Result<Value, Error> {
    serde_json::to_value(value).map_err(|e| Error::new(e.to_string(), None, None, None))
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
        None => Err(Error::new(
            format!("the SDK has no typed method for {operation}"),
            Some(crate::dispatch::UNREPRESENTABLE),
            None,
            None,
        )),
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
pub fn agent_request(request: Value) -> Result<AgentRunRequest, Error> {
    typed(request)
}

/// One agent run with the handlers given; the typed response as JSON.
pub fn run_agent(
    request: Value,
    handlers: AgentHandlers,
    cancel: Option<&Cancellation>,
) -> Result<Value, Error> {
    let typed_request = agent_request(request)?;
    to_json(ish_harness::conformance::agent_run(typed_request, handlers, cancel, false)?)
}

/// One agent run through the asynchronous form of the call (a blocking call serves its handlers one at a time).
pub fn run_agent_async(request: Value, handlers: AgentHandlers) -> Result<Value, Error> {
    let typed_request = agent_request(request)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    to_json(runtime.block_on(ish_harness::conformance::agent_run_async(typed_request, handlers))?)
}

/// One streamed agent run: `on_event` sees every event as it is pulled; the run's response (null after an early stop).
pub fn stream_agent(
    request: Value,
    handlers: AgentHandlers,
    cancel: Option<&Cancellation>,
    mut on_event: impl FnMut(Value),
) -> Result<Value, Error> {
    let request = agent_request(request)?;
    let stream = ish_harness::conformance::agent_stream(request, handlers, cancel, false)?;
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
        Ok(response) if to_json(&response)? == to_json(ish_harness::types::AgentRunResponse::default())? => Ok(Value::Null),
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
    ModelHandler::blocking(move |request, _chunks, _cancel| {
        let request = to_json(&request)?;
        typed::<ModelResponse>(handler(request)?)
    })
}

/// A host lifecycle hook: the request as JSON in, the replacement context (null: none) out.
pub fn lifecycle_handler<F>(handler: F) -> LifecycleHandler
where
    F: Fn(Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    LifecycleHandler::blocking(move |request, _cancel| handler(to_json(&request)?))
}

/// A host policy decision: the request as JSON in, the decision out.
pub fn policy_handler<F>(handler: F) -> PolicyDecisionHandler
where
    F: Fn(Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    PolicyDecisionHandler::blocking(move |request, _cancel| handler(request))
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
    let mut store = ish_harness::Persistence::new();
    if !options["mode"].is_null() {
        store = store.mode(typed::<ish_harness::types::WalMode>(options["mode"].clone())?);
    }
    if let Some(capacity) = options["capacity"].as_i64() {
        store = store.capacity(capacity);
    }
    if !options["overflow_policy"].is_null() {
        store = store.overflow_policy(typed::<ish_harness::types::WalOverflowPolicy>(options["overflow_policy"].clone())?);
    }
    if let Some(flag) = options["workflow_adapter"].as_bool() {
        store = store.workflow_adapter(flag);
    }
    if let Some(flag) = options["scan_mode"].as_bool() {
        store = store.scan_mode(flag);
    }
    if !options["connector_methods"].is_null() {
        store = store.connector_methods(typed::<Vec<ish_harness::types::StorageMethod>>(options["connector_methods"].clone())?);
    }
    let store = store.storage(move |request: ish_harness::types::StorageRequest| function(to_json(&request)?));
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
                        request["filters"].as_object().map_or(true, |filters| {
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
                None,
                None,
            )),
        }
    }
}
