//! The Rust runner's glue over the generated `ish-harness` SDK: one shared client, the typed call of an operation from
//! a JSON payload (`dispatch.rs`, generated), the coded error shape every probe reads and the host handlers (tools,
//! host model, lifecycle, policy decision) every agent probe builds from a plain closure.

use ish_harness::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::OnceLock;

/// The one client of the runner.
pub fn client() -> &'static IshClient {
    static CLIENT: OnceLock<IshClient> = OnceLock::new();
    CLIENT.get_or_init(|| IshClient::open(ClientOptions::default()).expect("open the SDK client"))
}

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
            code: Some(error.code().to_string()).filter(|code| !code.is_empty()),
            details: Some(Value::Object(error.details().clone()))
                .filter(|details| details.as_object().map_or(true, |o| !o.is_empty())),
            cause: error.cause().map(|cause| cause.message().to_string()),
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
    match crate::dispatch::call(client(), operation, payload.clone()) {
        Some(Err(error)) if error.code() == crate::dispatch::UNREPRESENTABLE => {
            raw(operation, &payload)
        }
        Some(answer) => answer,
        None if operation == "agent.run" => run_agent(payload, AgentHandlers::default(), None),
        None => raw(operation, &payload),
    }
}

/// One operation sent to the Rust core as the JSON it was given, for the probes the SDK's typed API cannot carry: an
/// operation Rust keeps internal (the SDK has no method for it) or a value of another JSON type than the request
/// member declares. Rust's own answer, or its own refusal, is what the probe observes.
pub fn raw(operation: &str, payload: &Value) -> Result<Value, Error> {
    let answer = ish_core::ffi::ish_invoke_json(operation, &payload.to_string());
    let envelope: Value =
        serde_json::from_str(&answer).map_err(|e| Error::new(e.to_string(), None, None, None))?;
    if envelope["ok"].as_bool() == Some(true) {
        return Ok(envelope.get("data").cloned().unwrap_or(Value::Null));
    }
    let message = envelope["error"].as_str().unwrap_or_default();
    Err(Error::new(
        message,
        envelope["code"].as_str(),
        envelope.get("details").and_then(Value::as_object).cloned(),
        None,
    ))
}

pub fn invoke(operation: &str, payload: Value) -> Result<Value, InvokeError> {
    call(operation, payload).map_err(InvokeError::from)
}

/// `{"ok": true, "data"}` or the error envelope of a call, for the probes that read a whole envelope.
pub fn envelope(result: Result<Value, Error>) -> Value {
    match result {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(error) => {
            let mut out = json!({"ok": false, "error": error.message(), "code": Some(error.code()).filter(|code| !code.is_empty())});
            if !error.details().is_empty() {
                out["details"] = Value::Object(error.details().clone());
            }
            out
        }
    }
}

/// The envelope of one typed operation call.
pub fn call_envelope(operation: &str, payload: Value) -> Value {
    envelope(call(operation, payload))
}

/// The typed agent request of a JSON payload; a model given as a bare string is the SDK's `ModelConfig::from_name`.
pub fn agent_request(request: Value) -> Result<AgentRunRequest, Error> {
    let mut request = request;
    let named = request["model"].as_str().map(ModelConfig::from_name);
    if let Some(model) = named {
        request["model"] = to_json(model)?;
    }
    typed(request)
}

/// One agent run with the handlers given; the typed response as JSON.
pub fn run_agent(
    request: Value,
    handlers: AgentHandlers,
    cancel: Option<&CancellationToken>,
) -> Result<Value, Error> {
    match agent_request(request.clone()) {
        Ok(typed_request) => to_json(client().agent_run(typed_request, handlers, cancel)?),
        Err(_) => raw("agent.run", &request),
    }
}

/// One streamed agent run: `on_event` sees every event as it is pulled; the run's response (null after an early stop).
pub fn stream_agent(
    request: Value,
    handlers: AgentHandlers,
    cancel: Option<&CancellationToken>,
    mut on_event: impl FnMut(Value),
) -> Result<Value, Error> {
    let request = agent_request(request)?;
    let stream = client().agent_stream(request, handlers, cancel)?;
    let mut failure = None;
    loop {
        match stream.next() {
            Ok(Some(event)) => on_event(Value::Object(event.into_iter().collect())),
            Ok(None) => break,
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    let result = stream.result();
    let _ = stream.close();
    if let Some(error) = failure {
        return Err(error);
    }
    match result? {
        Some(response) => to_json(response),
        None => Ok(Value::Null),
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
                    descriptor: typed(descriptor)?,
                    handler: tool.clone(),
                });
            }
        }
        *tools = kept;
    }
    // The request's `workflows` descriptors become host workflows, each served by the same handler.
    if let Some(Value::Array(workflows)) = object.remove("workflows") {
        for descriptor in workflows {
            handlers.workflows.push(HostWorkflow {
                descriptor: typed(descriptor)?,
                handler: tool.clone(),
            });
        }
    }
    if let Some(Value::Array(subagents)) = object.remove("host_subagents") {
        for descriptor in subagents {
            handlers.host_subagents.push(HostSubagent {
                descriptor: typed(descriptor)?,
                handler: subagent.clone(),
            });
        }
    }
    object.remove("registered_tools");
    Ok(())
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

    /// The storage handler of this connector; `workflow_steps` serves the workflow-adapter methods when given.
    pub fn handler(&self) -> StorageHandler {
        let this = self.clone();
        StorageHandler::blocking(move |request, _cancel| {
            let request = serde_json::to_value(&request)
                .map_err(|e| Error::new(e.to_string(), None, None, None))?;
            this.serve(&request)
        })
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
