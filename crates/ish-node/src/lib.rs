use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use ish_core::persistence::{
    OverflowPolicy, SharedStorageConnector, SqliteWalLogger, StorageConnector, WalMode,
};
use ish_data_plane::tool_backend::ToolBackend;
use ish_data_plane::types::ChatMessage;
use ish_engine::{CoreRunner, RunnerCheckpointOptions, RunnerConfig};
use ish_workflows::graph::{GraphStepHandler, WorkflowGraph};
use ish_workflows::{DurableStepStore, StepFn};
use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::thread::ThreadId;
use tokio_util::sync::CancellationToken;

type ToolResult<T> = std::result::Result<T, String>;
type JsAsyncCallback = ThreadsafeFunction<String, Promise<String>, String, Status, false>;
static NEXT_CONNECTOR_HANDLE: AtomicU64 = AtomicU64::new(1);
thread_local! {
    static SYNC_STORAGE_CALLBACK: RefCell<Option<(*const Function<'static, String, String>, String)>> = const { RefCell::new(None) };
}

struct JsStorageConnector {
    async_callback: Arc<JsAsyncCallback>,
    owner_thread: ThreadId,
    handle: String,
}
unsafe impl Send for JsStorageConnector {}
unsafe impl Sync for JsStorageConnector {}

impl JsStorageConnector {
    fn invoke(&self, request: Value) -> std::result::Result<Value, String> {
        let encoded = request.to_string();
        let response = if std::thread::current().id() == self.owner_thread {
            SYNC_STORAGE_CALLBACK.with(|slot| {
                let callback = slot.borrow();
                let Some((callback, handle)) = callback.as_ref() else {
                    return Err("Synchronous StorageConnector calls must be made through PersistenceStore methods".to_string());
                };
                if handle != &self.handle { return Err("Synchronous StorageConnector callback does not match the persistence handle".into()); }
                unsafe { (&**callback).call(encoded).map_err(|error| error.to_string()) }
            })?
        } else {
            let callback = self.async_callback.clone();
            let request = encoded;
            let call = async move {
                let promise = callback
                    .call_async_catch(request)
                    .await
                    .map_err(|error| error.to_string())?;
                promise.await.map_err(|error| error.to_string())
            };
            match tokio::runtime::Handle::try_current() {
                Ok(handle)
                    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
                {
                    tokio::task::block_in_place(|| handle.block_on(call))?
                }
                _ => futures::executor::block_on(call)?,
            }
        };
        serde_json::from_str(&response)
            .map_err(|error| format!("StorageConnector callback returned invalid JSON: {error}"))
    }
}

impl StorageConnector for JsStorageConnector {
    fn get(&self, collection: &str, key: &str) -> std::result::Result<Option<Value>, String> {
        let value = self.invoke(json!({"op":"get","collection":collection,"key":key}))?;
        if value.is_null() {
            Ok(None)
        } else {
            Ok(Some(value))
        }
    }
    fn put(&self, collection: &str, key: &str, record: Value) -> std::result::Result<(), String> {
        self.invoke(json!({"op":"put","collection":collection,"key":key,"record":record}))
            .map(|_| ())
    }
    fn put_if(
        &self,
        collection: &str,
        key: &str,
        record: Value,
        expected_revision: Option<u64>,
    ) -> std::result::Result<bool, String> {
        self.invoke(json!({"op":"put_if","collection":collection,"key":key,"record":record,"expected_revision":expected_revision}))?.as_bool().ok_or_else(|| "StorageConnector.putIf must return boolean".into())
    }
    fn query(
        &self,
        collection: &str,
        filters: &BTreeMap<String, Value>,
        order_by: Option<&str>,
        descending: bool,
        limit: Option<usize>,
    ) -> std::result::Result<Vec<Value>, String> {
        self.invoke(json!({"op":"query","collection":collection,"filters":filters,"order_by":order_by,"descending":descending,"limit":limit}))?.as_array().cloned().ok_or_else(|| "StorageConnector.query must return an array".into())
    }
    fn delete(&self, collection: &str, key: &str) -> std::result::Result<bool, String> {
        self.invoke(json!({"op":"delete","collection":collection,"key":key}))?
            .as_bool()
            .ok_or_else(|| "StorageConnector.delete must return boolean".into())
    }
}

struct JsLifecycleObserver {
    callback: Arc<JsAsyncCallback>,
}

struct JsHostModel {
    callback: Arc<JsAsyncCallback>,
}

#[async_trait]
impl ish_models::HostModelCallback for JsHostModel {
    async fn generate(
        &self,
        request: ish_models::HostModelRequest,
    ) -> std::result::Result<ish_data_plane::types::ModelResponse, String> {
        let request = serde_json::to_string(&request)
            .map_err(|error| format!("Could not serialize host model request: {error}"))?;
        let promise = self
            .callback
            .call_async_catch(request)
            .await
            .map_err(|error| format!("JavaScript model callback failed: {error}"))?;
        let response = promise
            .await
            .map_err(|error| format!("JavaScript model callback rejected: {error}"))?;
        let mut response: Value = serde_json::from_str(&response).map_err(|error| {
            format!("JavaScript model callback returned invalid ModelResponse JSON: {error}")
        })?;
        ish_core::ffi::normalize_host_model_response(&mut response);
        serde_json::from_value(response).map_err(|error| {
            format!("JavaScript model callback returned invalid ModelResponse JSON: {error}")
        })
    }
}

struct JsAsyncPolicy {
    callback: Arc<JsAsyncCallback>,
}

impl JsAsyncPolicy {
    async fn evaluate(
        &self,
        request: Value,
        action: ish_core::permissions::PolicyCallbackAction,
    ) -> std::result::Result<ish_core::permissions::PolicyCallbackDecision, String> {
        let request = self
            .callback
            .call_async_catch(request.to_string())
            .await
            .map_err(|error| format!("JavaScript policy callback failed: {error}"))?;
        let response = request
            .await
            .map_err(|error| format!("JavaScript policy callback rejected: {error}"))?;
        let response: Value = serde_json::from_str(&response).map_err(|error| {
            format!("JavaScript policy callback returned invalid JSON: {error}")
        })?;
        ish_core::permissions::normalize_policy_callback_result(action, &response)
    }
}

#[async_trait]
impl ish_core::permissions::AsyncDataPlaneAccessControl for JsAsyncPolicy {
    async fn check_access(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload_length: usize,
    ) -> std::result::Result<bool, String> {
        let decision = self
            .evaluate(
                json!({"action":"authorize", "calling_agent":calling_agent,
            "source_tool":source_tool, "target_tool":target_tool, "payload_length":payload_length}),
                ish_core::permissions::PolicyCallbackAction::Authorize,
            )
            .await?;
        Ok(decision.allowed)
    }

    async fn sanitize_payload(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload: &str,
    ) -> std::result::Result<Option<String>, String> {
        let decision = self
            .evaluate(
                json!({"action":"sanitize", "calling_agent":calling_agent,
            "source_tool":source_tool, "target_tool":target_tool, "payload":payload}),
                ish_core::permissions::PolicyCallbackAction::Sanitize,
            )
            .await?;
        if !decision.allowed {
            return Err(decision
                .reason
                .unwrap_or_else(|| "Custom policy denied sanitization".into()));
        }
        Ok(decision.sanitized_payload)
    }
}

#[async_trait]
impl ish_data_plane::interceptors::LifecycleObserver for JsLifecycleObserver {
    async fn dispatch(
        &self,
        event: ish_data_plane::interceptors::LifecycleEvent,
        context: &mut ish_data_plane::interceptors::LifecycleContext,
        chunk: Option<&str>,
    ) -> std::result::Result<(), String> {
        let request =
            json!({"event": event.as_str(), "context": context, "chunk": chunk}).to_string();
        let promise = self
            .callback
            .call_async_catch(request)
            .await
            .map_err(|error| format!("JavaScript lifecycle callback failed: {error}"))?;
        let response = promise
            .await
            .map_err(|error| format!("JavaScript lifecycle callback rejected: {error}"))?;
        if response.is_empty() || response == "null" {
            return Ok(());
        }
        *context = serde_json::from_str(&response).map_err(|error| {
            format!("Invalid lifecycle context returned by JavaScript: {error}")
        })?;
        Ok(())
    }

    fn dispatch_chunk(
        &self,
        context: &ish_data_plane::interceptors::LifecycleContext,
        chunk: &str,
    ) -> std::result::Result<(), String> {
        let request = json!({"event":"model_chunk", "context":context, "chunk":chunk}).to_string();
        match self
            .callback
            .call(request, ThreadsafeFunctionCallMode::NonBlocking)
        {
            Status::Ok => Ok(()),
            status => Err(format!(
                "JavaScript lifecycle chunk callback failed: {status:?}"
            )),
        }
    }
}

static CANCELLATION_TOKENS: OnceLock<Mutex<HashMap<u64, CancellationToken>>> = OnceLock::new();
static NEXT_CANCELLATION_TOKEN: AtomicU64 = AtomicU64::new(1);

fn cancellation_tokens() -> &'static Mutex<HashMap<u64, CancellationToken>> {
    CANCELLATION_TOKENS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cancellation_token_id(token: &BigInt) -> Result<u64> {
    let (negative, id, lossless) = token.get_u64();
    if negative || !lossless || id == 0 {
        return Err(Error::from_reason("Invalid cancellation token"));
    }
    Ok(id)
}

fn lookup_cancellation_token(token: &BigInt) -> Result<CancellationToken> {
    let id = cancellation_token_id(token)?;
    cancellation_tokens()
        .lock()
        .map_err(|_| Error::from_reason("Cancellation token registry is unavailable"))?
        .get(&id)
        .cloned()
        .ok_or_else(|| Error::from_reason("Unknown or released cancellation token"))
}

/// Synchronous policy callback used only while a `current_thread` runtime is
/// being driven on the originating Node thread. The N-API function remains
/// live for the complete synchronous call and is never invoked by a worker.
struct SynchronousPolicyCallback(*const c_void);

// SAFETY: this adapter is constructed inside a synchronous N-API method. The
// complete run is driven on that same Node thread, and the engine invokes the
// access check synchronously without retaining or dispatching it to a worker.
unsafe impl Send for SynchronousPolicyCallback {}
unsafe impl Sync for SynchronousPolicyCallback {}

impl ish_core::permissions::DataPlaneAccessControl for SynchronousPolicyCallback {
    fn check_access(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload_length: usize,
    ) -> std::result::Result<bool, String> {
        let request = json!({
            "action": "authorize",
            "calling_agent": calling_agent,
            "source_tool": source_tool,
            "target_tool": target_tool,
            "payload_length": payload_length,
        });
        Ok(self.invoke_decision(request)?.allowed)
    }

    fn sanitize_payload(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload: &str,
    ) -> std::result::Result<Option<String>, String> {
        let decision = self.invoke_decision(json!({
            "action": "sanitize",
            "calling_agent": calling_agent,
            "source_tool": source_tool,
            "target_tool": target_tool,
            "payload": payload,
        }))?;
        if !decision.allowed {
            return Err(decision
                .reason
                .unwrap_or_else(|| "Custom policy denied sanitization".to_string()));
        }
        Ok(decision.sanitized_payload)
    }
}

impl SynchronousPolicyCallback {
    fn invoke_decision(
        &self,
        request: Value,
    ) -> std::result::Result<ish_core::permissions::PolicyCallbackDecision, String> {
        let action = match request.get("action").and_then(Value::as_str) {
            Some("sanitize") => ish_core::permissions::PolicyCallbackAction::Sanitize,
            _ => ish_core::permissions::PolicyCallbackAction::Authorize,
        };
        let request = request.to_string();
        let callback = unsafe { &*(self.0 as *const Function<(&str,), String>) };
        let result = callback
            .call((request.as_str(),))
            .map_err(|error| format!("JavaScript policy callback failed: {error}"))?;
        let result: Value = serde_json::from_str(&result).map_err(|error| {
            format!("JavaScript policy callback returned invalid JSON: {error}")
        })?;
        ish_core::permissions::normalize_policy_callback_result(action, &result)
    }
}

#[napi]
pub fn create_cancellation_token() -> Result<BigInt> {
    let id = NEXT_CANCELLATION_TOKEN.fetch_add(1, Ordering::Relaxed);
    if id == 0 || id == u64::MAX {
        return Err(Error::from_reason(
            "Cancellation token identifier space exhausted",
        ));
    }
    cancellation_tokens()
        .lock()
        .map_err(|_| Error::from_reason("Cancellation token registry is unavailable"))?
        .insert(id, CancellationToken::new());
    Ok(BigInt::from(id))
}

#[napi]
pub fn cancel_cancellation_token(token: BigInt) -> Result<()> {
    lookup_cancellation_token(&token)?.cancel();
    Ok(())
}

#[napi]
pub fn free_cancellation_token(token: BigInt) -> Result<()> {
    let id = cancellation_token_id(&token)?;
    cancellation_tokens()
        .lock()
        .map_err(|_| Error::from_reason("Cancellation token registry is unavailable"))?
        .remove(&id)
        .ok_or_else(|| Error::from_reason("Unknown or already released cancellation token"))?;
    Ok(())
}

/// Invoke a language-neutral Rust operation in the same linked runtime and
/// handle registry used by `Agent`.
#[napi]
pub fn invoke_json(operation: String, payload_json: String) -> String {
    ish_core::ffi::ish_invoke_json(&operation, &payload_json)
}

#[napi(js_name = "invokeJsonWithStorageCallback")]
pub fn invoke_json_with_storage_callback(
    operation: String,
    payload_json: String,
    storage_handle: String,
    sync_callback: Function<'_, String, String>,
) -> String {
    let callback = unsafe {
        std::mem::transmute::<&Function<'_, String, String>, &Function<'static, String, String>>(
            &sync_callback,
        )
    } as *const Function<'static, String, String>;
    SYNC_STORAGE_CALLBACK.with(|slot| *slot.borrow_mut() = Some((callback, storage_handle)));
    let response = ish_core::ffi::ish_invoke_json(&operation, &payload_json);
    SYNC_STORAGE_CALLBACK.with(|slot| *slot.borrow_mut() = None);
    response
}

/// Register host JavaScript storage under the shared Rust persistence handle
/// registry. The synchronous callback is used only on the originating JS
/// thread; async agent execution uses the ThreadsafeFunction callback.
#[napi(js_name = "createStorageConnector")]
pub fn create_storage_connector(
    options_json: String,
    async_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
) -> Result<String> {
    let options: Value = serde_json::from_str(&options_json).map_err(|error| {
        Error::from_reason(format!("Invalid storage connector options: {error}"))
    })?;
    if options.get("workflow_adapter").and_then(Value::as_bool) == Some(true) {
        let handle = format!(
            "workflow_store_node_{}",
            NEXT_CONNECTOR_HANDLE.fetch_add(1, Ordering::Relaxed)
        );
        let callback = JsStorageConnector {
            async_callback: Arc::new(async_callback),
            owner_thread: std::thread::current().id(),
            handle: handle.clone(),
        };
        let store = ish_workflows::step_store::CallbackStepStore(move |method: &str, arguments| {
            callback.invoke(json!({"op":"workflow_adapter","method":method,"arguments":arguments}))
        });
        ish_core::ffi::global_registry()
            .workflow_stores
            .insert(handle.clone(), Arc::new(store));
        return Ok(handle);
    }
    let mode = match options
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("DiskSync")
    {
        "Memory" => WalMode::Memory,
        "Tiered" => WalMode::Tiered,
        "DiskSync" => WalMode::DiskSync,
        other => {
            return Err(Error::from_reason(format!(
                "unsupported persistence mode '{other}'"
            )))
        }
    };
    let policy = match options
        .get("overflow_policy")
        .and_then(Value::as_str)
        .unwrap_or("Reject")
    {
        "Reject" => OverflowPolicy::Reject,
        "ForceFlush" => OverflowPolicy::ForceFlush,
        "Block" => OverflowPolicy::Block,
        other => {
            return Err(Error::from_reason(format!(
                "unsupported overflow policy '{other}'"
            )))
        }
    };
    let capacity = options
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(1024) as usize;
    let handle = format!(
        "wal_node_connector_{}",
        NEXT_CONNECTOR_HANDLE.fetch_add(1, Ordering::Relaxed)
    );
    let connector: SharedStorageConnector = Arc::new(JsStorageConnector {
        async_callback: Arc::new(async_callback),
        owner_thread: std::thread::current().id(),
        handle: handle.clone(),
    });
    let logger = SqliteWalLogger::from_connector(connector, mode, capacity, policy);
    ish_core::ffi::global_registry()
        .persistence
        .insert(handle.clone(), logger);
    Ok(handle)
}

#[napi]
pub fn abi_version() -> u32 {
    ish_core::ffi::c_api::ish_ffi_abi_version()
}

struct JsTool {
    name: String,
    description: String,
    schema: Value,
    callback: Option<Arc<JsAsyncCallback>>,
    read_only: bool,
    return_direct: bool,
    exposed_to_model: bool,
    requires_approval: bool,
    approved_arguments: Arc<Mutex<Vec<Value>>>,
    secret_inputs: Vec<String>,
    raw_handles: bool,
    parallel_safe: Option<bool>,
    mutates: Option<bool>,
    unfoldable: bool,
    unfold_strategy: Option<String>,
    skill_gate: Option<(ish_core::skills::SkillCatalog, String)>,
}

#[async_trait]
impl ToolBackend for JsTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    async fn call(&self, arguments: Value) -> ToolResult<String> {
        let callback = self.callback.as_ref().ok_or_else(|| {
            "JavaScript callbacks are not available in synchronous agent execution".to_string()
        })?;
        let request = json!({"name": self.name, "arguments": arguments}).to_string();
        let promise = callback
            .call_async_catch(request)
            .await
            .map_err(|error| format!("JavaScript tool callback failed: {error}"))?;
        promise
            .await
            .map_err(|error| format!("JavaScript tool callback rejected: {error}"))
    }

    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn return_direct(&self) -> bool {
        self.return_direct
    }

    fn exposed_to_model(&self) -> bool {
        self.exposed_to_model
    }

    fn available_to_model(&self) -> bool {
        self.skill_gate.as_ref().is_none_or(|(catalog, name)| {
            catalog.active_skills().iter().any(|active| active == name)
        })
    }

    fn requires_approval(&self) -> ToolResult<bool> {
        Ok(self.requires_approval)
    }

    fn approval_granted(&self) -> bool {
        false
    }

    fn approval_granted_for(&self, arguments: &Value) -> bool {
        let Ok(mut approved) = self.approved_arguments.lock() else {
            return false;
        };
        if let Some(index) = approved.iter().position(|value| value == arguments) {
            approved.remove(index);
            true
        } else {
            false
        }
    }

    fn secret_input_paths(&self) -> Vec<String> {
        self.secret_inputs.clone()
    }

    fn raw_handles(&self) -> bool {
        self.raw_handles
    }

    fn parallel_safe(&self) -> bool {
        self.parallel_safe.unwrap_or(self.read_only)
    }

    fn mutates(&self) -> bool {
        self.mutates.unwrap_or(!self.read_only)
    }

    fn is_unfoldable(&self) -> bool {
        self.unfoldable
    }

    fn unfold_strategy(&self) -> Option<String> {
        self.unfold_strategy.clone()
    }

    fn cancellation_interrupts_in_flight(&self) -> bool {
        false
    }
}

fn string_field<'a>(value: &'a Value, field: &str, fallback: &'a str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or(fallback)
}

fn make_tools(
    request: &Value,
    callback: Option<Arc<JsAsyncCallback>>,
) -> ToolResult<Vec<Arc<dyn ToolBackend>>> {
    let Some(specs) = request.get("tools").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let registry = ish_core::ffi::global_registry();
    let skill_catalog_handle = request
        .get("skill_catalog_handle")
        .and_then(Value::as_str)
        .or_else(|| {
            specs
                .iter()
                .find(|tool| {
                    tool.get("operation").and_then(Value::as_str) == Some("skills.activate")
                })?
                .pointer("/base_payload/handle")
                .and_then(Value::as_str)
        })
        .or_else(|| {
            specs
                .iter()
                .find(|tool| tool.get("requires_skill").and_then(Value::as_str).is_some())?
                .get("skill_catalog_handle")
                .and_then(Value::as_str)
        });
    let skill_catalog = skill_catalog_handle
        .map(|handle| {
            registry
                .skills
                .get(handle)
                .map(|catalog| catalog.clone())
                .ok_or_else(|| format!("Invalid skill catalog handle: {handle}"))
        })
        .transpose()?;
    let mut tools: Vec<Arc<dyn ToolBackend>> = Vec::with_capacity(specs.len());
    for spec in specs {
        let name = spec.get("name").and_then(Value::as_str).unwrap_or("");
        let skill_gate = spec
            .get("requires_skill")
            .and_then(Value::as_str)
            .map(|skill_name| {
                let catalog = skill_catalog
                    .as_ref()
                    .ok_or_else(|| format!("Tool '{name}' requires a skill catalog"))?;
                if catalog.get(skill_name).is_none() {
                    return Err(format!(
                        "Tool '{name}' references unknown skill '{skill_name}'"
                    ));
                }
                Ok((catalog.clone(), skill_name.to_owned()))
            })
            .transpose()?;
        if spec
            .get("operation")
            .and_then(Value::as_str)
            .is_some_and(|operation| !operation.is_empty())
        {
            let approved_actions = request
                .get("approved_actions")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            tools.push(
                ish_core::ffi::json_operation_tool_with_skill_gate(
                    spec,
                    approved_actions,
                    skill_gate,
                )
                .map_err(|error| format!("Invalid Rust operation tool: {error}"))?,
            );
            continue;
        }
        let name = spec
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| "Each TypeScript tool needs a non-empty name".to_string())?;
        let callback = callback.as_ref().ok_or_else(|| {
            format!("Host callback tool '{name}' cannot run through the synchronous Rust API")
        })?;
        let schema = spec
            .get("parameters")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"type":"object","properties":{}}));
        let approved_arguments = request
            .get("approved_actions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|action| action.get("name").and_then(Value::as_str) == Some(name))
            .filter_map(|action| action.get("arguments").cloned())
            .collect();
        tools.push(Arc::new(JsTool {
            name: name.to_owned(),
            description: string_field(spec, "description", "").to_owned(),
            schema,
            callback: Some(callback.clone()),
            read_only: spec
                .get("read_only")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            return_direct: spec
                .get("return_direct")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            exposed_to_model: spec
                .get("exposed_to_model")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            requires_approval: spec
                .get("requires_approval")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            approved_arguments: Arc::new(Mutex::new(approved_arguments)),
            secret_inputs: spec
                .get("secret_inputs")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            raw_handles: spec
                .get("raw_handles")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            parallel_safe: spec.get("parallel_safe").and_then(Value::as_bool),
            mutates: spec.get("mutates").and_then(Value::as_bool),
            unfoldable: spec
                .get("unfoldable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            unfold_strategy: spec
                .get("unfold_strategy")
                .and_then(Value::as_str)
                .map(str::to_owned),
            skill_gate,
        }));
    }
    Ok(tools)
}

struct PreparedRun {
    runner: CoreRunner,
    trace_id: String,
    system_prompt: Option<String>,
    user_prompt: String,
    history: Option<Vec<ChatMessage>>,
    session_id: Option<String>,
    parent_context: Option<ish_data_plane::interceptors::TraceContext>,
    checkpoint: Option<RunnerCheckpointOptions>,
}

fn prepare_run(
    request_json: &str,
    tool_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    policy_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    lifecycle_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    access_control: Option<Arc<dyn ish_core::permissions::DataPlaneAccessControl>>,
) -> Result<PreparedRun> {
    prepare_run_with_model(
        request_json,
        tool_callback,
        policy_callback,
        lifecycle_callback,
        access_control,
        None,
    )
}

fn prepare_run_with_model(
    request_json: &str,
    tool_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    policy_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    lifecycle_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    access_control: Option<Arc<dyn ish_core::permissions::DataPlaneAccessControl>>,
    model_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
) -> Result<PreparedRun> {
    let request: Value = serde_json::from_str(request_json)
        .map_err(|error| Error::from_reason(format!("Invalid agent request JSON: {error}")))?;
    let request = ish_core::ffi::normalize_agent_request(&request).map_err(Error::from_reason)?;
    let checkpoint =
        ish_core::ffi::runner_checkpoint_options(&request).map_err(Error::from_reason)?;
    let parent_context =
        ish_core::ffi::parse_agent_trace_context(&request).map_err(Error::from_reason)?;
    let model_config = request.get("model").cloned().unwrap_or(Value::Null);
    let model = if let Some(callback) = model_callback {
        Arc::new(ish_models::HostModelBackend::with_options(
            Arc::new(JsHostModel {
                callback: Arc::new(callback),
            }),
            model_config,
        )) as Arc<dyn ish_models::ModelBackend>
    } else {
        ish_models::model_backend_from_config(
            &model_config,
            request.get("timeout").and_then(Value::as_f64),
        )
        .map_err(Error::from_reason)?
    };
    let mut tools =
        make_tools(&request, tool_callback.map(Arc::new)).map_err(Error::from_reason)?;
    let config = RunnerConfig::from_json(&request.to_string());
    let mut config = config;
    if let Some(callback) = policy_callback {
        config.async_data_plane_access_control = Some(Arc::new(JsAsyncPolicy {
            callback: Arc::new(callback),
        }));
    }
    if let Some(callback) = lifecycle_callback {
        config.lifecycle_observer = Some(Arc::new(JsLifecycleObserver {
            callback: Arc::new(callback),
        }));
    }
    config.data_plane_access_control = access_control;
    ish_core::ffi::configure_agent_handles(&request, ish_core::ffi::global_registry(), &mut config)
        .map_err(Error::from_reason)?;
    if let Some(definitions) = request.get("subagents") {
        let max_depth = request
            .get("max_depth")
            .and_then(Value::as_i64)
            .unwrap_or(3);
        let pass_by_reference = request
            .get("pass_by_reference")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let dispatch = ish_core::engine::subagents::build_dispatch_tool(
            definitions,
            &model,
            &tools,
            &config,
            0,
            Vec::new(),
            max_depth,
            pass_by_reference,
            0,
        )
        .map_err(Error::from_reason)?;
        if let Some(dispatch) = dispatch {
            if tools.iter().any(|tool| tool.name() == "task") {
                return Err(Error::from_reason(
                    "agent.run cannot mix native subagents with a host tool named 'task'",
                ));
            }
            tools.push(dispatch);
        }
    }
    let max_turns = config.max_turns;
    let artifact_barrier = config.artifact_barrier.clone().unwrap_or_default();
    let runner = CoreRunner::with_config(model, tools, max_turns, artifact_barrier, config);

    let trace_id = request
        .get("trace_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("tr_{}", uuid::Uuid::new_v4().simple()));
    let system_prompt = Some(ish_core::ffi::prepare_agent_system_prompt(&request));
    let user_prompt = request
        .get("user_prompt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let history: Option<Vec<ChatMessage>> = request
        .get("history")
        .or_else(|| request.get("existing_history"))
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| Error::from_reason(format!("Invalid existing_history: {error}")))?;
    let session_id = request
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned);

    Ok(PreparedRun {
        runner,
        trace_id,
        system_prompt,
        user_prompt,
        history,
        session_id,
        parent_context,
        checkpoint,
    })
}

async fn execute_run(
    prepared: PreparedRun,
    cancellation: CancellationToken,
    event_callback: Option<ThreadsafeFunction<String, (), String, Status, false>>,
) -> Result<String> {
    let result = if let Some(callback) = event_callback {
        let mut forward_event = |event: ish_data_plane::types::StreamEvent| {
            if let Ok(json) = serde_json::to_string(&event) {
                let _ = callback.call(json, ThreadsafeFunctionCallMode::NonBlocking);
            }
        };
        prepared
            .runner
            .run_with_history_events_typed(
                prepared.trace_id,
                prepared.system_prompt,
                prepared.user_prompt,
                prepared.history,
                prepared.session_id,
                Some(&mut forward_event),
                Some(cancellation),
                prepared.checkpoint,
                prepared.parent_context,
            )
            .await
    } else {
        prepared
            .runner
            .run_with_history_events_typed(
                prepared.trace_id,
                prepared.system_prompt,
                prepared.user_prompt,
                prepared.history,
                prepared.session_id,
                None,
                Some(cancellation),
                prepared.checkpoint,
                prepared.parent_context,
            )
            .await
    }
    .map_err(|error| Error::from_reason(error.to_string()))?;
    serde_json::to_string(&result)
        .map_err(|error| Error::from_reason(format!("Could not serialize agent result: {error}")))
}

/// Run an agent with JavaScript tool callbacks. The callback receives a JSON
/// object containing `name` and `arguments`, and may return a string or Promise.
#[napi]
pub fn run_agent_json(
    env: Env,
    request_json: String,
    tool_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
    signal: Option<AbortSignal>,
) -> Result<AsyncBlock<String>> {
    let prepared = prepare_run(&request_json, Some(tool_callback), None, None, None)?;
    let cancellation = CancellationToken::new();
    if let Some(signal) = signal {
        let on_abort = cancellation.clone();
        signal.on_abort(move || on_abort.cancel());
    }
    AsyncBlockBuilder::new(execute_run(prepared, cancellation, None)).build(&env)
}

/// Run an agent and deliver Rust stream events to JavaScript while it runs.
#[napi]
pub fn stream_agent_json(
    env: Env,
    request_json: String,
    tool_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
    event_callback: ThreadsafeFunction<String, (), String, Status, false>,
    signal: Option<AbortSignal>,
) -> Result<AsyncBlock<String>> {
    let prepared = prepare_run(&request_json, Some(tool_callback), None, None, None)?;
    let cancellation = CancellationToken::new();
    if let Some(signal) = signal {
        let on_abort = cancellation.clone();
        signal.on_abort(move || on_abort.cancel());
    }
    AsyncBlockBuilder::new(execute_run(prepared, cancellation, Some(event_callback))).build(&env)
}

struct JsGraphStepHandler {
    callback: JsAsyncCallback,
}
#[async_trait]
impl GraphStepHandler for JsGraphStepHandler {
    async fn execute(&self, handler: &str, input: Value) -> ToolResult<Value> {
        let request = json!({"name":handler,"arguments":input}).to_string();
        let promise = self
            .callback
            .call_async_catch(request)
            .await
            .map_err(|error| error.to_string())?;
        let response = promise.await.map_err(|error| error.to_string())?;
        serde_json::from_str(&response)
            .map_err(|error| format!("workflow step callback returned invalid JSON: {error}"))
    }
}

struct JsDurableStepHandler {
    callback: JsAsyncCallback,
    step_name: String,
}
#[async_trait]
impl StepFn for JsDurableStepHandler {
    async fn execute(&self, input: Value) -> ToolResult<Value> {
        let request = json!({"name":self.step_name,"arguments":input}).to_string();
        let promise = self
            .callback
            .call_async_catch(request)
            .await
            .map_err(|error| error.to_string())?;
        let response = promise.await.map_err(|error| error.to_string())?;
        serde_json::from_str(&response)
            .map_err(|error| format!("workflow step callback returned invalid JSON: {error}"))
    }
}

/// Run one durable host callback step with Rust-owned replay, approval,
/// retries, backoff, timing, and persistence transitions.
#[napi(js_name = "runWorkflowCallbackStepJson")]
pub fn run_workflow_callback_step_json(
    env: Env,
    request_json: String,
    callback: JsAsyncCallback,
    signal: Option<AbortSignal>,
) -> Result<AsyncBlock<String>> {
    let request: Value = serde_json::from_str(&request_json).map_err(|error| {
        Error::from_reason(format!("Invalid workflow callback-step request: {error}"))
    })?;
    let field = |name: &str| {
        request
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| Error::from_reason(format!("{name} is required")))
    };
    let handle = field("handle")?;
    let workflow_id = field("workflow_id")?;
    let step_name = field("step_name")?;
    let step_key = field("step_key")?;
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    let requires_approval = request
        .get("requires_approval")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let retries = request
        .get("retries")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(20) as usize;
    let backoff_seconds = request
        .get("backoff_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.5);
    let backoff_factor = request
        .get("backoff_factor")
        .and_then(Value::as_f64)
        .unwrap_or(2.0);
    let registry = ish_core::ffi::global_registry();
    let store: Arc<dyn DurableStepStore> =
        if let Some(store) = registry.workflow_stores.get(&handle) {
            store.clone()
        } else {
            Arc::new(
                registry
                    .persistence
                    .get(&handle)
                    .ok_or_else(|| Error::from_reason("Invalid persistence handle"))?
                    .clone(),
            )
        };
    let handler = JsDurableStepHandler {
        callback,
        step_name: step_name.clone(),
    };
    let cancellation = CancellationToken::new();
    if let Some(signal) = signal {
        let on_abort = cancellation.clone();
        signal.on_abort(move || on_abort.cancel());
    }
    let future = async move {
        let outcome = ish_workflows::run_durable_step_with_store_cancelable(
            store.as_ref(),
            &workflow_id,
            &step_name,
            &step_key,
            input,
            requires_approval,
            retries,
            backoff_seconds,
            backoff_factor,
            &handler,
            Some(cancellation),
        )
        .await
        .map_err(Error::from_reason)?;
        serde_json::to_string(&outcome).map_err(|error| Error::from_reason(error.to_string()))
    };
    AsyncBlockBuilder::new(future).build(&env)
}

struct JsTransactionalSideEffectCallback {
    callback: JsAsyncCallback,
}

unsafe extern "C" fn js_transactional_side_effect_callback(
    name: *const c_char,
    input: *const c_char,
    result: *mut *const c_char,
    user_data: *mut c_void,
) -> i32 {
    if name.is_null() || input.is_null() || result.is_null() || user_data.is_null() {
        return 1;
    }
    let response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let name = CStr::from_ptr(name)
            .to_str()
            .map_err(|error| format!("invalid side-effect callback name: {error}"))?;
        let arguments: Value = serde_json::from_str(
            CStr::from_ptr(input)
                .to_str()
                .map_err(|error| format!("invalid side-effect callback input: {error}"))?,
        )
        .map_err(|error| format!("invalid side-effect callback JSON: {error}"))?;
        let request = json!({"name": name, "arguments": arguments}).to_string();
        let bridge = &*(user_data as *const JsTransactionalSideEffectCallback);
        futures::executor::block_on(async {
            let promise = bridge
                .callback
                .call_async_catch(request)
                .await
                .map_err(|error| format!("JavaScript side-effect callback failed: {error}"))?;
            promise
                .await
                .map_err(|error| format!("JavaScript side-effect callback rejected: {error}"))
        })
    }));
    let (response, status) = match response {
        Ok(Ok(response)) => (response, 0),
        Ok(Err(error)) => (error, 1),
        Err(_) => ("JavaScript side-effect callback panicked".into(), 1),
    };
    match CString::new(response) {
        Ok(response) => {
            *result = response.into_raw();
            status
        }
        Err(_) => 1,
    }
}

unsafe extern "C" fn js_transactional_side_effect_result_release(
    result: *const c_char,
    _user_data: *mut c_void,
) {
    if !result.is_null() {
        drop(CString::from_raw(result as *mut c_char));
    }
}

/// Run the Rust-owned transactional side-effect lifecycle with an async JS callback.
#[napi(js_name = "runTransactionalSideEffectJson")]
pub fn run_transactional_side_effect_json(
    env: Env,
    request_json: String,
    callback: JsAsyncCallback,
) -> Result<AsyncBlock<String>> {
    let future = async move {
        let response = tokio::task::spawn_blocking(move || {
            std::thread::spawn(move || {
                let request = CString::new(request_json).map_err(|error| error.to_string())?;
                let callback_state = Box::new(JsTransactionalSideEffectCallback { callback });
                let user_data =
                    (&*callback_state as *const JsTransactionalSideEffectCallback) as *mut c_void;
                let response = unsafe {
                    ish_core::ffi::ish_ffi_transactional_side_effect_run(
                        request.as_ptr(),
                        Some(js_transactional_side_effect_callback),
                        Some(js_transactional_side_effect_result_release),
                        user_data,
                    )
                };
                if response.is_null() {
                    return Err("Rust returned no transactional side-effect response".to_string());
                }
                let response_text = unsafe { CStr::from_ptr(response) }
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|error| error.to_string());
                unsafe { ish_core::ffi::ish_ffi_free(response) };
                response_text
            })
            .join()
            .map_err(|_| "transactional side-effect bridge thread panicked".to_string())?
        })
        .await
        .map_err(|error| {
            Error::from_reason(format!(
                "transactional side-effect bridge task failed: {error}"
            ))
        })?
        .map_err(Error::from_reason)?;
        Ok(response)
    };
    AsyncBlockBuilder::new(future).build(&env)
}

/// Run a Rust-owned declarative workflow graph with async JavaScript step callbacks.
#[napi(js_name = "runWorkflowGraphJson")]
pub fn run_workflow_graph_json(
    env: Env,
    graph_json: String,
    workflow_id: String,
    initial_state_json: String,
    persistence_handle: String,
    callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
) -> Result<AsyncBlock<String>> {
    let graph: WorkflowGraph = serde_json::from_str(&graph_json)
        .map_err(|error| Error::from_reason(format!("Invalid workflow graph: {error}")))?;
    let initial_state: Value = serde_json::from_str(&initial_state_json)
        .map_err(|error| Error::from_reason(format!("Invalid workflow initial state: {error}")))?;
    let logger = ish_core::ffi::global_registry()
        .persistence
        .get(&persistence_handle)
        .ok_or_else(|| Error::from_reason("Invalid persistence handle"))?;
    let handler = JsGraphStepHandler { callback };
    let future = async move {
        let outcome = graph
            .run(&logger, &workflow_id, initial_state, &handler)
            .await
            .map_err(Error::from_reason)?;
        serde_json::to_string(&outcome).map_err(|error| Error::from_reason(error.to_string()))
    };
    AsyncBlockBuilder::new(future).build(&env)
}

#[napi]
pub fn run_agent_json_with_lifecycle(
    env: Env,
    request_json: String,
    tool_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
    lifecycle_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
    signal: Option<AbortSignal>,
) -> Result<AsyncBlock<String>> {
    let prepared = prepare_run(
        &request_json,
        Some(tool_callback),
        None,
        Some(lifecycle_callback),
        None,
    )?;
    let cancellation = CancellationToken::new();
    if let Some(signal) = signal {
        let on_abort = cancellation.clone();
        signal.on_abort(move || on_abort.cancel());
    }
    AsyncBlockBuilder::new(execute_run(prepared, cancellation, None)).build(&env)
}

#[napi]
pub fn stream_agent_json_with_lifecycle(
    env: Env,
    request_json: String,
    tool_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
    event_callback: ThreadsafeFunction<String, (), String, Status, false>,
    lifecycle_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
    signal: Option<AbortSignal>,
) -> Result<AsyncBlock<String>> {
    let prepared = prepare_run(
        &request_json,
        Some(tool_callback),
        None,
        Some(lifecycle_callback),
        None,
    )?;
    let cancellation = CancellationToken::new();
    if let Some(signal) = signal {
        let on_abort = cancellation.clone();
        signal.on_abort(move || on_abort.cancel());
    }
    AsyncBlockBuilder::new(execute_run(prepared, cancellation, Some(event_callback))).build(&env)
}

#[napi]
pub fn run_agent_json_with_callbacks(
    env: Env,
    request_json: String,
    tool_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
    policy_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    lifecycle_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    signal: Option<AbortSignal>,
) -> Result<AsyncBlock<String>> {
    let prepared = prepare_run(
        &request_json,
        Some(tool_callback),
        policy_callback,
        lifecycle_callback,
        None,
    )?;
    let cancellation = CancellationToken::new();
    if let Some(signal) = signal {
        let on_abort = cancellation.clone();
        signal.on_abort(move || on_abort.cancel());
    }
    AsyncBlockBuilder::new(execute_run(prepared, cancellation, None)).build(&env)
}

/// Run with a host-language model callback. The callback receives a JSON
/// HostModelRequest and returns a JSON ModelResponse; Rust retains ownership of
/// the agent loop, validation, tools, usage accounting, and lifecycle.
#[napi]
pub fn run_agent_json_with_model_callback(
    env: Env,
    request_json: String,
    model_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
    tool_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    policy_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    lifecycle_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    signal: Option<AbortSignal>,
) -> Result<AsyncBlock<String>> {
    let prepared = prepare_run_with_model(
        &request_json,
        tool_callback,
        policy_callback,
        lifecycle_callback,
        None,
        Some(model_callback),
    )?;
    let cancellation = CancellationToken::new();
    if let Some(signal) = signal {
        let on_abort = cancellation.clone();
        signal.on_abort(move || on_abort.cancel());
    }
    AsyncBlockBuilder::new(execute_run(prepared, cancellation, None)).build(&env)
}

#[napi]
#[allow(clippy::too_many_arguments)] // N-API exposes each host callback as a separate parameter.
pub fn stream_agent_json_with_model_callback(
    env: Env,
    request_json: String,
    model_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
    tool_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    event_callback: ThreadsafeFunction<String, (), String, Status, false>,
    policy_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    lifecycle_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    signal: Option<AbortSignal>,
) -> Result<AsyncBlock<String>> {
    let prepared = prepare_run_with_model(
        &request_json,
        tool_callback,
        policy_callback,
        lifecycle_callback,
        None,
        Some(model_callback),
    )?;
    let cancellation = CancellationToken::new();
    if let Some(signal) = signal {
        let on_abort = cancellation.clone();
        signal.on_abort(move || on_abort.cancel());
    }
    AsyncBlockBuilder::new(execute_run(prepared, cancellation, Some(event_callback))).build(&env)
}

#[napi]
pub fn stream_agent_json_with_callbacks(
    env: Env,
    request_json: String,
    tool_callback: ThreadsafeFunction<String, Promise<String>, String, Status, false>,
    event_callback: ThreadsafeFunction<String, (), String, Status, false>,
    policy_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    lifecycle_callback: Option<ThreadsafeFunction<String, Promise<String>, String, Status, false>>,
    signal: Option<AbortSignal>,
) -> Result<AsyncBlock<String>> {
    let prepared = prepare_run(
        &request_json,
        Some(tool_callback),
        policy_callback,
        lifecycle_callback,
        None,
    )?;
    let cancellation = CancellationToken::new();
    if let Some(signal) = signal {
        let on_abort = cancellation.clone();
        signal.on_abort(move || on_abort.cancel());
    }
    AsyncBlockBuilder::new(execute_run(prepared, cancellation, Some(event_callback))).build(&env)
}

/// Synchronous Rust-operation agent stream for low-level TypeScript callers.
/// Events are delivered in order on the originating Node thread before return.
#[napi]
pub fn stream_agent_sync_json(
    request_json: String,
    event_callback: Function<(&str,), ()>,
) -> Result<String> {
    stream_agent_sync_inner(request_json, event_callback, None, None)
}

#[napi]
pub fn stream_agent_sync_cancelable_json(
    request_json: String,
    event_callback: Function<(&str,), ()>,
    cancellation_token: BigInt,
) -> Result<String> {
    let cancellation = lookup_cancellation_token(&cancellation_token)?;
    stream_agent_sync_inner(request_json, event_callback, Some(cancellation), None)
}

#[napi]
pub fn run_agent_sync_with_policy_json(
    request_json: String,
    policy_callback: Function<(&str,), String>,
) -> Result<String> {
    let access_control: Arc<dyn ish_core::permissions::DataPlaneAccessControl> =
        Arc::new(SynchronousPolicyCallback(
            &policy_callback as *const Function<(&str,), String> as *const c_void,
        ));
    let prepared = prepare_run(&request_json, None, None, None, Some(access_control))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Error::from_reason(format!("Could not start Rust runtime: {error}")))?;
    runtime.block_on(execute_run(prepared, CancellationToken::new(), None))
}

#[napi]
pub fn stream_agent_sync_with_policy_json(
    request_json: String,
    event_callback: Function<(&str,), ()>,
    policy_callback: Function<(&str,), String>,
) -> Result<String> {
    let access_control: Arc<dyn ish_core::permissions::DataPlaneAccessControl> =
        Arc::new(SynchronousPolicyCallback(
            &policy_callback as *const Function<(&str,), String> as *const c_void,
        ));
    stream_agent_sync_inner(request_json, event_callback, None, Some(access_control))
}

#[napi]
pub fn stream_agent_sync_cancelable_with_policy_json(
    request_json: String,
    event_callback: Function<(&str,), ()>,
    policy_callback: Function<(&str,), String>,
    cancellation_token: BigInt,
) -> Result<String> {
    let cancellation = lookup_cancellation_token(&cancellation_token)?;
    let access_control: Arc<dyn ish_core::permissions::DataPlaneAccessControl> =
        Arc::new(SynchronousPolicyCallback(
            &policy_callback as *const Function<(&str,), String> as *const c_void,
        ));
    stream_agent_sync_inner(
        request_json,
        event_callback,
        Some(cancellation),
        Some(access_control),
    )
}

fn stream_agent_sync_inner(
    request_json: String,
    event_callback: Function<(&str,), ()>,
    cancellation: Option<CancellationToken>,
    access_control: Option<Arc<dyn ish_core::permissions::DataPlaneAccessControl>>,
) -> Result<String> {
    let prepared = prepare_run(&request_json, None, None, None, access_control)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Error::from_reason(format!("Could not start Rust runtime: {error}")))?;
    let mut serialized_events = Vec::new();
    let mut forward_event = |event: ish_data_plane::types::StreamEvent| {
        serialized_events.push(serde_json::to_string(&event).map_err(|error| error.to_string()));
    };
    let result = runtime
        .block_on(prepared.runner.run_with_history_events_typed(
            prepared.trace_id,
            prepared.system_prompt,
            prepared.user_prompt,
            prepared.history,
            None,
            Some(&mut forward_event),
            cancellation,
            None,
            None,
        ))
        .map_err(|error| Error::from_reason(error.to_string()))?;
    for event_json in serialized_events {
        let event_json = event_json.map_err(Error::from_reason)?;
        event_callback.call((event_json.as_str(),))?;
    }
    serde_json::to_string(&result)
        .map_err(|error| Error::from_reason(format!("Could not serialize agent result: {error}")))
}
