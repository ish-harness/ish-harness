use super::*;
use async_trait::async_trait;

/// Standard C-ABI entry point for P/Invoke (C#), JNA/JNI/Panama (Java), Koffi/FFI (TypeScript/Node), cgo (Go).
#[no_mangle]
pub extern "C" fn ish_ffi_abi_version() -> u32 {
    0x0001_0063
}

struct CStorageConnector {
    callback: IshStorageCallback,
    release_result: IshStorageResultFreeCallback,
    on_close: IshStorageCloseCallback,
    user_data: usize,
}

struct CWorkflowStepHandler {
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
    step_name: Option<String>,
}

#[async_trait]
impl crate::workflows::StepHandler for CWorkflowStepHandler {
    async fn execute(
        &self,
        handler: &str,
        input: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let handler = handler.to_owned();
        let input = input.to_string();
        super::run_on_host_callback_thread("ish-workflow-callback", move || {
            (|| {
                let handler = CString::new(handler).map_err(|error| error.to_string())?;
                let input = CString::new(input).map_err(|error| error.to_string())?;
                let mut result = std::ptr::null();
                let status = unsafe {
                    callback(
                        handler.as_ptr(),
                        input.as_ptr(),
                        &mut result,
                        user_data as *mut c_void,
                    )
                };
                if result.is_null() {
                    return Err(format!(
                        "workflow step callback returned no result (status {status})"
                    ));
                }
                let text = unsafe { CStr::from_ptr(result) }
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|error| {
                        format!("workflow step callback returned invalid UTF-8: {error}")
                    });
                unsafe { release(result, user_data as *mut c_void) };
                let text = text?;
                if status != 0 {
                    return Err(text);
                }
                serde_json::from_str(&text).map_err(|error| {
                    format!("workflow step callback returned invalid JSON: {error}")
                })
            })()
        })
        .await?
    }
}

#[async_trait]
impl crate::workflows::StepFn for CWorkflowStepHandler {
    async fn execute(&self, input: serde_json::Value) -> Result<serde_json::Value, String> {
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let step_name = self
            .step_name
            .clone()
            .ok_or_else(|| "workflow callback step name is missing".to_string())?;
        super::run_on_host_callback_thread("ish-workflow-callback", move || {
            (|| {
                let name = CString::new(step_name).map_err(|error| error.to_string())?;
                let input = CString::new(input.to_string()).map_err(|error| error.to_string())?;
                let mut result = std::ptr::null();
                let status = unsafe {
                    callback(
                        name.as_ptr(),
                        input.as_ptr(),
                        &mut result,
                        user_data as *mut c_void,
                    )
                };
                if result.is_null() {
                    return Err(format!(
                        "workflow step callback returned no result (status {status})"
                    ));
                }
                let text = unsafe { CStr::from_ptr(result) }
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|error| {
                        format!("workflow step callback returned invalid UTF-8: {error}")
                    });
                unsafe { release(result, user_data as *mut c_void) };
                let text = text?;
                if status != 0 {
                    return Err(text);
                }
                serde_json::from_str(&text).map_err(|error| {
                    format!("workflow step callback returned invalid JSON: {error}")
                })
            })()
        })
        .await?
    }
}

/// Run a declarative workflow graph using host callbacks for named steps.
/// Callback results must be JSON values. Callbacks run on native callback
/// threads and may be invoked concurrently.
///
/// # Safety
/// All input pointers must reference valid NUL-terminated strings, and the
/// callback pointers and user data must remain valid for the duration of the
/// call. Callbacks must not unwind across the C boundary.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_workflow_graph_run(
    request_json: *const c_char,
    callback: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        if request_json.is_null() {
            return Err("request_json is required".into());
        }
        let request_text = CStr::from_ptr(request_json)
            .to_str()
            .map_err(|error| format!("request_json is invalid UTF-8: {error}"))?;
        let request: serde_json::Value = serde_json::from_str(request_text)
            .map_err(|error| format!("Invalid workflow graph request: {error}"))?;
        let graph_json = request
            .get("graph")
            .cloned()
            .ok_or("graph is required")?
            .to_string();
        let workflow_id = request
            .get("workflow_id")
            .and_then(serde_json::Value::as_str)
            .ok_or("workflow_id is required")?
            .to_owned();
        let initial_state = request
            .get("initial_state")
            .cloned()
            .ok_or("initial_state is required")?;
        let persistence_handle = request
            .get("handle")
            .and_then(serde_json::Value::as_str)
            .ok_or("handle is required")?;
        let callback = callback.ok_or("workflow step callback is required")?;
        let release = release_result.ok_or("workflow step result-free callback is required")?;
        super::ensure_outside_tokio_runtime()?;
        let registry = super::global_registry();
        let logger = registry
            .persistence
            .get(persistence_handle)
            .ok_or("Invalid persistence handle")?
            .clone();
        let handlers = CWorkflowStepHandler {
            callback,
            release,
            user_data: user_data as usize,
            step_name: None,
        };
        // Keep Tokio's synchronous runtime entry off cgo/Go-managed threads.
        // Go callbacks can disturb Tokio's thread-local EnterGuard when the
        // workflow runtime is entered directly on the foreign caller thread.
        let outcome = std::thread::Builder::new()
            .name("ish-workflow-graph-run".into())
            .spawn(move || {
                super::shared_ffi_runtime().block_on(crate::workflows::Workflow::run_spec_json(
                    &logger,
                    &workflow_id,
                    initial_state,
                    &graph_json,
                    &handlers,
                ))
            })
            .map_err(|error| format!("failed to start workflow graph thread: {error}"))?
            .join()
            .map_err(|_| "workflow graph thread panicked".to_string())??;
        serde_json::to_value(outcome).map_err(|error| error.to_string())
    }));
    let envelope = match result {
        Ok(Ok(data)) => json!({"ok":true,"data":data}),
        Ok(Err(error)) => json!({"ok":false,"error":error}),
        Err(_) => json!({"ok":false,"error":"Rust core panicked while running workflow graph"}),
    };
    CString::new(envelope.to_string())
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"CString null byte"}"#).unwrap())
        .into_raw()
}

/// Run one durable host-callback step with Rust-owned replay, approval,
/// retry/backoff, elapsed-time measurement, and terminal persistence policy.
/// The callback receives `(step_name, input_json)` and must return a JSON
/// value through the paired release callback.
///
/// # Safety
/// The request string and callback pointers must remain valid for the duration
/// of the call. The callbacks must be thread-safe and must not unwind across
/// the C boundary.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_workflow_callback_step_run(
    request_json: *const c_char,
    callback: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        if request_json.is_null() {
            return Err("request_json is required".into());
        }
        let request_text = CStr::from_ptr(request_json)
            .to_str()
            .map_err(|error| format!("request_json is invalid UTF-8: {error}"))?;
        let request: serde_json::Value = serde_json::from_str(request_text)
            .map_err(|error| format!("Invalid workflow callback-step request: {error}"))?;
        let get_str = |name: &str| {
            request
                .get(name)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| format!("{name} is required"))
        };
        let handle = get_str("handle")?.to_owned();
        let workflow_id = get_str("workflow_id")?.to_owned();
        let step_name = get_str("step_name")?.to_owned();
        let step_key = get_str("step_key")?.to_owned();
        let callback = callback.ok_or("workflow step callback is required")?;
        let release = release_result.ok_or("workflow step result-free callback is required")?;
        let input = request
            .get("input")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let retries = request
            .get("retries")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            .min(20) as usize;
        let backoff_seconds = request
            .get("backoff_seconds")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.5);
        let backoff_factor = request
            .get("backoff_factor")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(2.0);
        let requires_approval = request
            .get("requires_approval")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let registry = super::global_registry();
        let store: std::sync::Arc<dyn crate::workflows::DurableStepStore> =
            if let Some(store) = registry.workflow_stores.get(&handle) {
                store.clone()
            } else {
                std::sync::Arc::new(
                    registry
                        .persistence
                        .get(&handle)
                        .ok_or("Invalid persistence handle")?
                        .clone(),
                )
            };
        let handler = CWorkflowStepHandler {
            callback,
            release,
            user_data: user_data as usize,
            step_name: Some(step_name.clone()),
        };
        super::ensure_outside_tokio_runtime()?;
        let cancellation = token.as_ref().map(|token| token.token.clone());
        // Keep Tokio's synchronous runtime entry off foreign host threads.
        // Go callbacks on Windows can migrate runtime state around cgo calls;
        // letting Tokio's EnterGuard live on that caller thread can terminate
        // the process when several workflow steps are in flight together.
        let outcome = std::thread::Builder::new()
            .name("ish-workflow-step-run".into())
            .spawn(move || {
                super::shared_ffi_runtime().block_on(
                    crate::workflows::run_durable_step_with_store_cancelable(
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
                        cancellation,
                    ),
                )
            })
            .map_err(|error| format!("failed to start workflow step thread: {error}"))?
            .join()
            .map_err(|_| "workflow step thread panicked".to_string())??;
        serde_json::to_value(outcome).map_err(|error| error.to_string())
    }));
    let envelope = match result {
        Ok(Ok(data)) => json!({"ok":true,"data":data}),
        Ok(Err(error)) => json!({"ok":false,"error":error}),
        Err(_) => {
            json!({"ok":false,"error":"Rust core panicked while running workflow callback step"})
        }
    };
    CString::new(envelope.to_string())
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"CString null byte"}"#).unwrap())
        .into_raw()
}

/// Execute a transactional side effect through Rust-owned intent preparation,
/// idempotency/replay, status reconciliation, and completion transitions.
/// The host callback is invoked as `(tool_name, arguments_json)`; for a status
/// query `tool_name` is `__ish_status_lookup` and the input is a JSON object
/// containing `idempotency_key`. A status callback returns JSON `null` for a
/// confirmed miss or a JSON value for a found result.
///
/// # Safety
/// All pointers must remain valid for the duration of the call. Host callbacks
/// must not unwind across the C boundary.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_transactional_side_effect_run(
    request_json: *const c_char,
    callback: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        if request_json.is_null() {
            return Err("request_json is required".into());
        }
        let request_text = CStr::from_ptr(request_json)
            .to_str()
            .map_err(|error| format!("request_json is invalid UTF-8: {error}"))?;
        let request: serde_json::Value = serde_json::from_str(request_text)
            .map_err(|error| format!("Invalid transactional side-effect request: {error}"))?;
        let get_str = |name: &str| {
            request
                .get(name)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| format!("{name} is required"))
        };
        let handle = get_str("handle")?;
        let callback = callback.ok_or("side-effect callback is required")?;
        let release = release_result.ok_or("side-effect result-free callback is required")?;
        let tier = match get_str("capability_tier")? {
            "StableIdempotency" | "stable_idempotency" => crate::CapabilityTier::StableIdempotency,
            "StatusLookup" | "status_lookup" => crate::CapabilityTier::StatusLookup,
            "Neither" | "neither" => crate::CapabilityTier::Neither,
            other => return Err(format!("unknown side-effect capability tier '{other}'")),
        };
        let arguments = request
            .get("arguments")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let arguments_json = serde_json::to_string(&arguments)
            .map_err(|error| format!("Could not serialize side-effect arguments: {error}"))?;
        let intent = crate::SideEffectIntent::pending(
            get_str("intent_id")?,
            get_str("step_id")?,
            get_str("idempotency_key")?,
            get_str("tool_name")?,
            arguments_json,
            tier,
        );
        let logger = super::global_registry()
            .persistence
            .get(handle)
            .ok_or("Invalid persistence handle")?
            .clone();
        let user_data = user_data as usize;
        super::ensure_outside_tokio_runtime()?;
        // This operation is synchronous at the C ABI boundary. Keep both the
        // persistence transition and its host callback off Tokio entirely:
        // Go's Windows callback runtime can disturb Tokio's thread-local
        // EnterGuard when entered from a Tokio blocking worker.
        let output = std::thread::Builder::new()
            .name("ish-side-effect-run".into())
            .spawn(move || {
                let invoke = |name: &str, input: &str| -> Result<String, String> {
                    let name = CString::new(name).map_err(|error| error.to_string())?;
                    let input = CString::new(input).map_err(|error| error.to_string())?;
                    let mut output = std::ptr::null();
                    let status = unsafe {
                        callback(
                            name.as_ptr(),
                            input.as_ptr(),
                            &mut output,
                            user_data as *mut c_void,
                        )
                    };
                    if output.is_null() {
                        return Err(format!(
                            "side-effect callback returned no result (status {status})"
                        ));
                    }
                    let copied = unsafe { CStr::from_ptr(output) }
                        .to_str()
                        .map(str::to_owned)
                        .map_err(|error| {
                            format!("side-effect callback returned invalid UTF-8: {error}")
                        });
                    unsafe { release(output, user_data as *mut c_void) };
                    let copied = copied?;
                    if status != 0 {
                        return Err(copied);
                    }
                    Ok(copied)
                };
                let mut intent = intent;
                let tool_name = intent.tool_name.clone();
                logger
                    .execute_transactional_side_effect(
                        &mut intent,
                        |arguments_json| {
                            let raw = invoke(&tool_name, arguments_json)?;
                            let value: serde_json::Value =
                                serde_json::from_str(&raw).map_err(|error| {
                                    format!("side-effect callback returned invalid JSON: {error}")
                                })?;
                            serde_json::to_string(&value).map_err(|error| error.to_string())
                        },
                        Some(|key: &str| {
                            let input = serde_json::json!({"idempotency_key": key}).to_string();
                            let raw = invoke("__ish_status_lookup", &input)?;
                            let value: serde_json::Value =
                                serde_json::from_str(&raw).map_err(|error| {
                                    format!("status lookup callback returned invalid JSON: {error}")
                                })?;
                            if value.is_null() {
                                Ok(None)
                            } else {
                                serde_json::to_string(&value)
                                    .map(Some)
                                    .map_err(|error| error.to_string())
                            }
                        }),
                    )
                    .map_err(|error| error.to_string())
            })
            .map_err(|error| format!("failed to start side-effect runner thread: {error}"))?
            .join()
            .map_err(|_| "side-effect runner thread panicked".to_string())??;
        serde_json::from_str(&output)
            .map_err(|error| format!("Invalid side-effect result: {error}"))
    }));
    let envelope = match result {
        Ok(Ok(data)) => json!({"ok": true, "data": data}),
        Ok(Err(error)) => json!({"ok": false, "error": error}),
        Err(_) => {
            json!({"ok": false, "error": "Rust core panicked while running transactional side effect"})
        }
    };
    CString::new(envelope.to_string())
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"CString null byte"}"#).unwrap())
        .into_raw()
}

impl Drop for CStorageConnector {
    fn drop(&mut self) {
        // The last connector Arc can be released by a Tokio worker after an
        // async workflow finishes. Keep host callbacks off runtime threads:
        // Go's callback runtime can otherwise disturb Tokio's thread-local
        // context on Windows.
        let callback = self.on_close;
        let user_data = self.user_data;
        match std::thread::Builder::new()
            .name("ish-storage-close-callback".into())
            .spawn(move || unsafe { callback(user_data as *mut c_void) })
        {
            Ok(thread) => {
                let _ = thread.join();
            }
            Err(_) => unsafe { callback(user_data as *mut c_void) },
        }
    }
}

impl CStorageConnector {
    fn call(&self, request: serde_json::Value) -> Result<serde_json::Value, String> {
        let callback = self.callback;
        let release_result = self.release_result;
        let user_data = self.user_data;
        std::thread::Builder::new()
            .name("ish-storage-callback".into())
            .spawn(move || {
                let request =
                    CString::new(request.to_string()).map_err(|error| error.to_string())?;
                let mut response: *const c_char = std::ptr::null();
                let status =
                    unsafe { callback(request.as_ptr(), &mut response, user_data as *mut c_void) };
                let parsed = if response.is_null() {
                    Err(format!(
                        "storage callback returned no JSON response (status {status})"
                    ))
                } else {
                    let text = unsafe { CStr::from_ptr(response) }
                        .to_str()
                        .map(str::to_owned)
                        .map_err(|error| {
                            format!("storage callback returned invalid UTF-8: {error}")
                        });
                    unsafe { release_result(response, user_data as *mut c_void) };
                    text.and_then(|text| {
                        serde_json::from_str::<serde_json::Value>(&text).map_err(|error| {
                            format!("storage callback returned invalid JSON: {error}")
                        })
                    })
                };
                if status != 0 {
                    return Err(parsed
                        .ok()
                        .and_then(|value| {
                            value
                                .get("error")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| {
                            format!("storage callback failed with status {status}")
                        }));
                }
                parsed
            })
            .map_err(|error| format!("failed to start storage callback thread: {error}"))?
            .join()
            .map_err(|_| "storage callback thread panicked".to_string())?
    }
}

impl StorageConnector for CStorageConnector {
    fn get(&self, collection: &str, key: &str) -> Result<Option<serde_json::Value>, String> {
        let response = self.call(json!({"op":"get","collection":collection,"key":key}))?;
        if response.is_null() {
            Ok(None)
        } else {
            Ok(Some(response))
        }
    }
    fn put(&self, collection: &str, key: &str, record: serde_json::Value) -> Result<(), String> {
        self.call(json!({"op":"put","collection":collection,"key":key,"record":record}))
            .map(|_| ())
    }
    fn put_if(
        &self,
        collection: &str,
        key: &str,
        record: serde_json::Value,
        expected_revision: Option<u64>,
    ) -> Result<bool, String> {
        let response=self.call(json!({"op":"put_if","collection":collection,"key":key,"record":record,"expected_revision":expected_revision}))?;
        response
            .as_bool()
            .ok_or_else(|| "storage put_if callback response must be a boolean".into())
    }
    fn query(
        &self,
        collection: &str,
        filters: &std::collections::BTreeMap<String, serde_json::Value>,
        order_by: Option<&str>,
        descending: bool,
        limit: Option<usize>,
    ) -> Result<Vec<serde_json::Value>, String> {
        let response=self.call(json!({"op":"query","collection":collection,"filters":filters,"order_by":order_by,"descending":descending,"limit":limit}))?;
        response
            .as_array()
            .cloned()
            .ok_or_else(|| "storage query callback response must be an array".into())
    }
    fn delete(&self, collection: &str, key: &str) -> Result<bool, String> {
        let response = self.call(json!({"op":"delete","collection":collection,"key":key}))?;
        response
            .as_bool()
            .ok_or_else(|| "storage delete callback response must be a boolean".into())
    }
}

/// Register host-language storage as a persistence handle. Requests contain
/// an op, collection, and operation-specific fields. Responses are raw JSON:
/// get returns a record or null, put any JSON value, put_if and delete
/// booleans, and query an array. Nonzero callback status returns an error.
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. The
/// callback pointers and `user_data` must remain valid until the registered
/// persistence handle is closed and its final reference is dropped.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_persistence_open_connector(
    options_json: *const c_char,
    callback: Option<IshStorageCallback>,
    release_result: Option<IshStorageResultFreeCallback>,
    on_close: Option<IshStorageCloseCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let callback = callback.ok_or("storage callback is required")?;
        let release_result = release_result.ok_or("storage result-free callback is required")?;
        let on_close = on_close.ok_or("storage close callback is required")?;
        let options = if options_json.is_null() {
            json!({})
        } else {
            let text = CStr::from_ptr(options_json)
                .to_str()
                .map_err(|error| format!("options_json is invalid UTF-8: {error}"))?;
            serde_json::from_str::<serde_json::Value>(text)
                .map_err(|error| format!("options_json is invalid JSON: {error}"))?
        };
        if options
            .get("workflow_adapter")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            let callback = Arc::new(CStorageConnector {
                callback,
                release_result,
                on_close,
                user_data: user_data as usize,
            });
            let store =
                crate::workflows::step_store::CallbackStepStore(move |method: &str, arguments| {
                    callback.call(
                        json!({"op":"workflow_adapter","method":method,"arguments":arguments}),
                    )
                });
            let id = super::next_handle("workflow_store");
            super::global_registry()
                .workflow_stores
                .insert(id.clone(), Arc::new(store));
            return Ok(json!({"handle":id}));
        }
        let capacity = match options.get("capacity") {
            None | Some(serde_json::Value::Null) => 1024,
            Some(value) => usize::try_from(
                value
                    .as_u64()
                    .ok_or("capacity must be a non-negative integer")?,
            )
            .map_err(|_| "capacity is out of range")?,
        };
        let mode = match options
            .get("mode")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("DiskSync")
        {
            "Memory" => crate::persistence::WalMode::Memory,
            "Tiered" => crate::persistence::WalMode::Tiered,
            "DiskSync" => crate::persistence::WalMode::DiskSync,
            other => return Err(format!("unsupported persistence mode '{other}'")),
        };
        let policy = match options
            .get("overflow_policy")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Reject")
        {
            "Reject" => crate::persistence::OverflowPolicy::Reject,
            "ForceFlush" => crate::persistence::OverflowPolicy::ForceFlush,
            "Block" => crate::persistence::OverflowPolicy::Block,
            other => return Err(format!("unsupported overflow policy '{other}'")),
        };
        let connector: SharedStorageConnector = Arc::new(CStorageConnector {
            callback,
            release_result,
            on_close,
            user_data: user_data as usize,
        });
        let logger =
            crate::persistence::SqliteWalLogger::from_connector(connector, mode, capacity, policy);
        let id = super::next_handle("wal");
        super::global_registry()
            .persistence
            .insert(id.clone(), logger);
        Ok(json!({"handle":id}))
    }));
    let envelope = match result {
        Ok(Ok(data)) => json!({"ok":true,"data":data}),
        Ok(Err(error)) => json!({"ok":false,"error":error}),
        Err(_) => {
            json!({"ok":false,"error":"Rust core panicked while registering storage connector"})
        }
    };
    CString::new(envelope.to_string())
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"CString null byte"}"#).unwrap())
        .into_raw()
}

/// Allocate a cancellation token that can be shared between threads.
#[no_mangle]
pub extern "C" fn ish_ffi_cancellation_token_new() -> *mut IshCancellationToken {
    Box::into_raw(Box::new(IshCancellationToken {
        token: CancellationToken::new(),
    }))
}

/// Request cancellation of an active cancelable stream. Null is ignored.
///
/// # Safety
/// `token` must be null or point to a live token allocated by
/// `ish_ffi_cancellation_token_new`. The token must not be freed concurrently.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_cancellation_token_cancel(token: *const IshCancellationToken) {
    if let Some(token) = token.as_ref() {
        // Cancellation wakes registered tasks. A custom Rust waker can panic
        // while being notified, and an unwind must never cross this C ABI.
        let _ = catch_unwind(AssertUnwindSafe(|| token.token.cancel()));
    }
}

/// Release a token after all calls using it have returned. Null is ignored.
///
/// # Safety
/// `token` must be null or a live pointer returned by
/// `ish_ffi_cancellation_token_new`. It may be freed only once, after every
/// stream call using it and every concurrent cancellation call has returned.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_cancellation_token_free(token: *mut IshCancellationToken) {
    if !token.is_null() {
        drop(Box::from_raw(token));
    }
}

/// Drives a Rust-owned agent run and invokes `on_event` for each serialized
/// `StreamEvent`. The callback must copy the event string before returning.
///
/// # Safety
/// `payload_ptr` must be null or point to a valid NUL-terminated UTF-8 string.
/// If `on_event` is non-null, its function pointer and `user_data` must remain
/// valid for the duration of this call.
#[no_mangle]
unsafe fn ffi_agent_run_with_callbacks(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    user_data: *mut c_void,
    cancellation: Option<CancellationToken>,
    host_tool_callbacks: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
) -> *mut c_char {
    ffi_agent_run_with_decision_callbacks(
        payload_ptr,
        on_event,
        on_policy,
        None,
        user_data,
        cancellation,
        host_tool_callbacks,
    )
}

unsafe fn ffi_agent_run_with_decision_callbacks(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<(IshPolicyDecisionCallback, IshPolicyDecisionFreeCallback)>,
    user_data: *mut c_void,
    cancellation: Option<CancellationToken>,
    host_tool_callbacks: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
) -> *mut c_char {
    ffi_agent_run_with_lifecycle_callbacks(
        payload_ptr,
        on_event,
        on_policy,
        on_policy_decision,
        user_data,
        cancellation,
        host_tool_callbacks,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)] // This internal dispatcher preserves the C callback ABI families.
unsafe fn ffi_agent_run_with_lifecycle_callbacks(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<(IshPolicyDecisionCallback, IshPolicyDecisionFreeCallback)>,
    user_data: *mut c_void,
    cancellation: Option<CancellationToken>,
    host_tool_callbacks: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
    lifecycle_callbacks: Option<(IshLifecycleCallback, IshLifecycleResultFreeCallback)>,
    model_callbacks: Option<(IshModelCallCallback, IshModelResultFreeCallback)>,
) -> *mut c_char {
    let response = catch_unwind(AssertUnwindSafe(|| -> Result<Value, String> {
        let payload = if payload_ptr.is_null() {
            "{}"
        } else {
            CStr::from_ptr(payload_ptr)
                .to_str()
                .map_err(|error| format!("Invalid UTF-8 payload: {error}"))?
        };
        let args = serde_json::from_str::<Value>(payload)
            .map_err(|error| format!("Invalid JSON payload: {error}"))?;
        let context = user_data as usize;
        super::ensure_outside_tokio_runtime()?;
        // Keep Tokio's synchronous runtime entry off cgo/Go-managed threads.
        // Go callbacks on Windows can disturb Tokio's thread-local EnterGuard
        // when the shared runtime is entered directly on the foreign caller.
        std::thread::Builder::new()
            .name("ish-agent-run".into())
            .spawn(move || {
                let mut emit = move |event: crate::types::StreamEvent| {
                    if let Some(callback) = on_event {
                        if let Ok(serialized) = serde_json::to_string(&event) {
                            if let Ok(serialized) = CString::new(serialized) {
                                let _ = super::run_on_host_callback_thread_sync(
                                    "ish-stream-event-callback",
                                    move || unsafe {
                                        callback(serialized.as_ptr(), context as *mut c_void)
                                    },
                                );
                            }
                        }
                    }
                };
                let access_control = on_policy_decision
                    .map(|(callback, release)| {
                        Arc::new(CJsonDataPlaneAccessControl {
                            callback,
                            release,
                            user_data: context,
                        })
                            as Arc<dyn crate::permissions::DataPlaneAccessControl>
                    })
                    .or_else(|| {
                        on_policy.map(|callback| {
                            Arc::new(CDataPlaneAccessControl {
                                callback,
                                user_data: context,
                            })
                                as Arc<dyn crate::permissions::DataPlaneAccessControl>
                        })
                    });
                let stream_callback: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)> =
                    if on_event.is_some() {
                        Some(&mut emit)
                    } else {
                        None
                    };
                run_agent(
                    &args,
                    global_registry(),
                    stream_callback,
                    access_control,
                    cancellation,
                    host_tool_callbacks,
                    lifecycle_callbacks.map(|(callback, release)| (callback, release, context)),
                    model_callbacks.map(|(callback, release)| (callback, release, context)),
                )
            })
            .map_err(|error| format!("failed to start agent run thread: {error}"))?
            .join()
            .map_err(|_| "agent run thread panicked".to_string())?
    }))
    .unwrap_or_else(|_| Err("Rust core panicked while running the agent".into()));
    let envelope = match response {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(error) => error_envelope(error),
    };
    CString::new(envelope.to_string())
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"CString null byte"}"#).unwrap())
        .into_raw()
}

#[allow(clippy::too_many_arguments)] // The v2 dispatcher adapts the stable C callback family.
unsafe fn ffi_agent_run_callbacks_v2(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    on_model: Option<IshModelCallCallback>,
    release_model_result: Option<IshModelResultFreeCallback>,
    user_data: *mut c_void,
    token: Option<CancellationToken>,
    require_stream: bool,
) -> *mut c_char {
    if require_stream && on_event.is_none() {
        return ffi_error("on_event callback is required for streaming".into());
    }
    if on_policy_decision.is_some() != release_policy_result.is_some()
        || on_tool.is_some() != release_tool_result.is_some()
        || on_lifecycle.is_some() != release_lifecycle_result.is_some()
        || on_model.is_some() != release_model_result.is_some()
    {
        return ffi_error(
            "callback and matching release callback must be provided together".into(),
        );
    }
    if on_policy.is_some() && on_policy_decision.is_some() {
        return ffi_error("provide either on_policy or on_policy_decision, not both".into());
    }
    ffi_agent_run_with_lifecycle_callbacks(
        payload_ptr,
        on_event,
        on_policy,
        on_policy_decision.zip(release_policy_result),
        user_data,
        token,
        on_tool
            .zip(release_tool_result)
            .map(|(callback, release)| (callback, release, user_data as usize)),
        on_lifecycle.zip(release_lifecycle_result),
        on_model.zip(release_model_result),
    )
}

/// Full agent callback entry point. Any callback family may be null; callback
/// and matching release pairs must be provided together. All callbacks share
/// `user_data` and must be thread-safe for the duration of the run.
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match and callbacks must not unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_callbacks_v2(
    payload_ptr: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    ffi_agent_run_callbacks_v2(
        payload_ptr,
        None,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        None,
        None,
        user_data,
        None,
        false,
    )
}

///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match. `token` must be live and not
/// freed until the call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_callbacks_v2_cancelable(
    payload_ptr: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_callbacks_v2(
        payload_ptr,
        None,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        None,
        None,
        user_data,
        Some(token.token.clone()),
        false,
    )
}

///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match and callbacks must not unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_callbacks_v2(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    ffi_agent_run_callbacks_v2(
        payload_ptr,
        on_event,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        None,
        None,
        user_data,
        None,
        true,
    )
}

///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match. `token` must be live and not
/// freed until the call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_callbacks_v2_cancelable(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_callbacks_v2(
        payload_ptr,
        on_event,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        None,
        None,
        user_data,
        Some(token.token.clone()),
        true,
    )
}

/// Callback API v3 adds a host model callback while preserving the v2
/// lifecycle, policy, tool, event, and cancellation contract.
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match and callbacks must not unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_callbacks_v3(
    payload_ptr: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    on_model: Option<IshModelCallCallback>,
    release_model_result: Option<IshModelResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    ffi_agent_run_callbacks_v2(
        payload_ptr,
        None,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        on_model,
        release_model_result,
        user_data,
        None,
        false,
    )
}

///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match and callbacks must not unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_callbacks_v3(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    on_model: Option<IshModelCallCallback>,
    release_model_result: Option<IshModelResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    ffi_agent_run_callbacks_v2(
        payload_ptr,
        on_event,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        on_model,
        release_model_result,
        user_data,
        None,
        true,
    )
}

///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match. `token` must be live and not
/// freed until the call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_callbacks_v3_cancelable(
    payload_ptr: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    on_model: Option<IshModelCallCallback>,
    release_model_result: Option<IshModelResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_callbacks_v2(
        payload_ptr,
        None,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        on_model,
        release_model_result,
        user_data,
        Some(token.token.clone()),
        false,
    )
}

///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match. `token` must be live and not
/// freed until the call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_callbacks_v3_cancelable(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    on_model: Option<IshModelCallCallback>,
    release_model_result: Option<IshModelResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_callbacks_v2(
        payload_ptr,
        on_event,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        on_model,
        release_model_result,
        user_data,
        Some(token.token.clone()),
        true,
    )
}

/// Drives a Rust-owned agent run and invokes `on_event` for each serialized
/// `StreamEvent`. The callback must copy the event string before returning.
///
/// # Safety
/// `payload_ptr` must be null or point to a valid NUL-terminated UTF-8 string.
/// `on_event` and `user_data` must remain valid for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    if on_event.is_none() {
        return ffi_error("on_event callback is required".into());
    }
    ffi_agent_run_with_callbacks(payload_ptr, on_event, None, user_data, None, None)
}

/// Cancelable version of `ish_ffi_agent_stream`. Keep the token alive until
/// this function returns; another thread may call token_cancel during the call.
///
/// # Safety
/// `payload_ptr` must be null or point to a valid NUL-terminated UTF-8 string.
/// `token` must point to a live token created by
/// `ish_ffi_cancellation_token_new` and remain live until this call returns.
/// A non-null callback and its `user_data` must remain valid for the duration
/// of the call. The token must not be freed concurrently.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_cancelable(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    if on_event.is_none() {
        return ffi_error("on_event callback is required".into());
    }
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_ptr,
        on_event,
        None,
        user_data,
        Some(token.token.clone()),
        None,
    )
}

/// Cancelable streaming agent run with host data-plane authorization.
/// Keep the token and callback state alive until this function returns.
///
/// # Safety
/// `payload_ptr` must be null or point to a valid NUL-terminated UTF-8 string.
/// `token` must point to a live token created by
/// `ish_ffi_cancellation_token_new` and remain live until this call returns.
/// Both callbacks and `user_data` must remain valid for the duration of the
/// call. The token must not be freed concurrently.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy_cancelable(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    if on_event.is_none() || on_policy.is_none() {
        return ffi_error("on_event and on_policy callbacks are required".into());
    }
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_ptr,
        on_event,
        on_policy,
        user_data,
        Some(token.token.clone()),
        None,
    )
}

/// Runs an agent while delegating data-plane authorization checks to a host
/// callback. The callback receives a borrowed JSON request and returns 1 to
/// allow, 0 to deny, and any other value to fail closed with an error.
///
/// # Safety
/// `payload_ptr` must be null or point to a valid NUL-terminated UTF-8 string.
/// `on_policy` must remain valid for the duration of this call. `user_data`
/// must remain valid and the callback must be safe for concurrent invocation.
/// Copy the request string if it must outlive the callback. Do not unwind or
/// re-enter ISH from the callback.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy(
    payload_ptr: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    if on_policy.is_none() {
        return ffi_error("on_policy callback is required".into());
    }
    ffi_agent_run_with_callbacks(payload_ptr, None, on_policy, user_data, None, None)
}

/// Run an agent with cooperative cancellation and without switching to stream
/// model requests. Keep the token alive until this function returns.
///
/// # Safety
/// `payload_ptr` must be null or point to a valid NUL-terminated UTF-8 string.
/// `token` must be a live cancellation token and must not be freed concurrently.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_cancelable(
    payload_ptr: *const c_char,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_ptr,
        None,
        None,
        std::ptr::null_mut(),
        Some(token.token.clone()),
        None,
    )
}

/// Run an agent with host authorization and cooperative cancellation.
///
/// # Safety
/// The token, callback, and user data must remain valid for this call. The
/// callback must be safe for concurrent invocation and must not unwind or
/// re-enter ISH.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy_cancelable(
    payload_ptr: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    if on_policy.is_none() {
        return ffi_error("on_policy callback is required".into());
    }
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_ptr,
        None,
        on_policy,
        user_data,
        Some(token.token.clone()),
        None,
    )
}

/// Drives a Rust-owned streaming agent run with host data-plane authorization.
/// Both callbacks receive borrowed JSON strings that are valid only during the
/// callback. The shared `user_data` pointer must remain valid for the call.
///
/// # Safety
/// The payload must be a valid NUL-terminated UTF-8 string when non-null. Both
/// callbacks and `user_data` must remain valid for the duration of the call;
/// the callbacks must be safe for concurrent invocation, must not unwind, and
/// must not re-enter ISH.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    if on_event.is_none() || on_policy.is_none() {
        return ffi_error("on_event and on_policy callbacks are required".into());
    }
    ffi_agent_run_with_callbacks(payload_ptr, on_event, on_policy, user_data, None, None)
}

/// Runs an agent with a host callback returning JSON policy decisions. The
/// callback may return bool or `{allowed, reason, sanitized_payload}`; Rust
/// validates the result and applies sanitizer replacements during reference
/// resolution. `release_result` must release the returned JSON string.
///
/// # Safety
/// Payload, callbacks, and user data must remain valid for the call. Callbacks
/// must be thread-safe, must not unwind, and must not re-enter ISH.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy_decision(
    payload_ptr: *const c_char,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_result: Option<IshPolicyDecisionFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (Some(on_policy), Some(release_result)) = (on_policy, release_result) else {
        return ffi_error("on_policy and release_result callbacks are required".into());
    };
    ffi_agent_run_with_decision_callbacks(
        payload_ptr,
        None,
        None,
        Some((on_policy, release_result)),
        user_data,
        None,
        None,
    )
}

#[no_mangle]
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call; the
/// cancellation token must be live and not freed until this call returns.
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy_decision_cancelable(
    payload_ptr: *const c_char,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_result: Option<IshPolicyDecisionFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (Some(on_policy), Some(release_result)) = (on_policy, release_result) else {
        return ffi_error("on_policy and release_result callbacks are required".into());
    };
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_with_decision_callbacks(
        payload_ptr,
        None,
        None,
        Some((on_policy, release_result)),
        user_data,
        Some(token.token.clone()),
        None,
    )
}

#[no_mangle]
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. The event,
/// policy, and release callbacks and `user_data` must remain valid and
/// thread-safe for the call and must not unwind across the C ABI.
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy_decision(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_result: Option<IshPolicyDecisionFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (Some(on_event), Some(on_policy), Some(release_result)) =
        (on_event, on_policy, release_result)
    else {
        return ffi_error("on_event, on_policy, and release_result callbacks are required".into());
    };
    ffi_agent_run_with_decision_callbacks(
        payload_ptr,
        Some(on_event),
        None,
        Some((on_policy, release_result)),
        user_data,
        None,
        None,
    )
}

#[no_mangle]
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call; the
/// cancellation token must be live and not freed until this call returns.
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy_decision_cancelable(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_result: Option<IshPolicyDecisionFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (Some(on_event), Some(on_policy), Some(release_result)) =
        (on_event, on_policy, release_result)
    else {
        return ffi_error("on_event, on_policy, and release_result callbacks are required".into());
    };
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_with_decision_callbacks(
        payload_ptr,
        Some(on_event),
        None,
        Some((on_policy, release_result)),
        user_data,
        Some(token.token.clone()),
        None,
    )
}

/// Runs an agent with both host policy decisions and host-language tools.
/// Rust owns request scheduling and invokes both callbacks through the same
/// runtime run. The callback state must remain valid and thread-safe until
/// return; callbacks must not unwind or re-enter ISH.
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy_decision_and_tools(
    payload_ptr: *const c_char,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (Some(on_policy), Some(release_policy_result), Some(on_tool), Some(release_tool_result)) = (
        on_policy,
        release_policy_result,
        on_tool,
        release_tool_result,
    ) else {
        return ffi_error(
            "policy and tool callbacks with their release callbacks are required".into(),
        );
    };
    ffi_agent_run_with_decision_callbacks(
        payload_ptr,
        None,
        None,
        Some((on_policy, release_policy_result)),
        user_data,
        None,
        Some((on_tool, release_tool_result, user_data as usize)),
    )
}

/// Cancelable form of `ish_ffi_agent_run_with_policy_decision_and_tools`.
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call; the
/// cancellation token must be live and not freed until this call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy_decision_and_tools_cancelable(
    payload_ptr: *const c_char,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (Some(on_policy), Some(release_policy_result), Some(on_tool), Some(release_tool_result)) = (
        on_policy,
        release_policy_result,
        on_tool,
        release_tool_result,
    ) else {
        return ffi_error(
            "policy and tool callbacks with their release callbacks are required".into(),
        );
    };
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_with_decision_callbacks(
        payload_ptr,
        None,
        None,
        Some((on_policy, release_policy_result)),
        user_data,
        Some(token.token.clone()),
        Some((on_tool, release_tool_result, user_data as usize)),
    )
}

/// Streaming form of `ish_ffi_agent_run_with_policy_decision_and_tools`.
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy_decision_and_tools(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (
        Some(on_event),
        Some(on_policy),
        Some(release_policy_result),
        Some(on_tool),
        Some(release_tool_result),
    ) = (
        on_event,
        on_policy,
        release_policy_result,
        on_tool,
        release_tool_result,
    )
    else {
        return ffi_error(
            "event, policy, and tool callbacks with release callbacks are required".into(),
        );
    };
    ffi_agent_run_with_decision_callbacks(
        payload_ptr,
        Some(on_event),
        None,
        Some((on_policy, release_policy_result)),
        user_data,
        None,
        Some((on_tool, release_tool_result, user_data as usize)),
    )
}

/// Cancelable streaming form of `ish_ffi_agent_stream_with_policy_decision_and_tools`.
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call; the
/// cancellation token must be live and not freed until this call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy_decision_and_tools_cancelable(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (
        Some(on_event),
        Some(on_policy),
        Some(release_policy_result),
        Some(on_tool),
        Some(release_tool_result),
    ) = (
        on_event,
        on_policy,
        release_policy_result,
        on_tool,
        release_tool_result,
    )
    else {
        return ffi_error(
            "event, policy, and tool callbacks with release callbacks are required".into(),
        );
    };
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_with_decision_callbacks(
        payload_ptr,
        Some(on_event),
        None,
        Some((on_policy, release_policy_result)),
        user_data,
        Some(token.token.clone()),
        Some((on_tool, release_tool_result, user_data as usize)),
    )
}

/// Run an agent with host-language tools. A tool definition without an
/// `operation` field is dispatched to `on_tool`; Rust owns scheduling, schema
/// presentation, approvals, guardrails, and the model loop. The callback
/// returns borrowed UTF-8 output and `release_result` frees it after copying.
/// Both callbacks must be thread-safe, must not unwind or re-enter ISH, and
/// their state must remain live until this function returns.
///
/// # Safety
/// All non-null pointers must remain valid for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_tools(
    payload_ptr: *const c_char,
    on_tool: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (Some(on_tool), Some(release_result)) = (on_tool, release_result) else {
        return ffi_error("on_tool and release_result callbacks are required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_ptr,
        None,
        None,
        user_data,
        None,
        Some((on_tool, release_result, user_data as usize)),
    )
}

/// Run an agent with host-language tools and cooperative cancellation.
///
/// # Safety
/// The token, callbacks, and callback state must remain valid and thread-safe
/// until this function returns. They must not unwind or re-enter ISH.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_tools_cancelable(
    payload_ptr: *const c_char,
    on_tool: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (Some(on_tool), Some(release_result)) = (on_tool, release_result) else {
        return ffi_error("on_tool and release_result callbacks are required".into());
    };
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_ptr,
        None,
        None,
        user_data,
        Some(token.token.clone()),
        Some((on_tool, release_result, user_data as usize)),
    )
}

/// Streaming form of `ish_ffi_agent_run_with_tools`.
///
/// # Safety
/// All callbacks and callback state must remain valid, thread-safe, and
/// non-reentrant until this function returns. Tool results are borrowed by
/// Rust only until `release_result` is called.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_tools(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (Some(on_event), Some(on_tool), Some(release_result)) = (on_event, on_tool, release_result)
    else {
        return ffi_error("on_event, on_tool, and release_result callbacks are required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_ptr,
        Some(on_event),
        None,
        user_data,
        None,
        Some((on_tool, release_result, user_data as usize)),
    )
}

/// Cancelable streaming form of `ish_ffi_agent_stream_with_tools`.
///
/// # Safety
/// The token, callbacks, and callback state must remain valid and thread-safe
/// until this function returns. The token must not be freed concurrently.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_tools_cancelable(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (Some(on_event), Some(on_tool), Some(release_result)) = (on_event, on_tool, release_result)
    else {
        return ffi_error("on_event, on_tool, and release_result callbacks are required".into());
    };
    let Some(token) = token.as_ref() else {
        return ffi_error("cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_ptr,
        Some(on_event),
        None,
        user_data,
        Some(token.token.clone()),
        Some((on_tool, release_result, user_data as usize)),
    )
}

/// Standard C-ABI entry point for JSON operations.
///
/// # Safety
/// Each non-null pointer must refer to a valid NUL-terminated byte string and
/// remain readable for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_call(
    op_ptr: *const c_char,
    payload_ptr: *const c_char,
) -> *mut c_char {
    let op = if op_ptr.is_null() {
        ""
    } else {
        match CStr::from_ptr(op_ptr).to_str() {
            Ok(value) => value,
            Err(error) => return ffi_error(format!("Operation is not valid UTF-8: {error}")),
        }
    };
    let payload = if payload_ptr.is_null() {
        "{}"
    } else {
        match CStr::from_ptr(payload_ptr).to_str() {
            Ok(value) => value,
            Err(error) => return ffi_error(format!("Payload is not valid UTF-8: {error}")),
        }
    };
    let response =
        catch_unwind(AssertUnwindSafe(|| ish_invoke_json(op, payload))).unwrap_or_else(|_| {
            error_envelope("Rust core panicked during operation".to_string()).to_string()
        });
    CString::new(response)
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"CString null byte"}"#).unwrap())
        .into_raw()
}

/// Frees a C string returned by an ish FFI function.
///
/// # Safety
/// `ptr` must be null or a pointer returned by an ish FFI function that has
/// not already been freed.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_free(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = CString::from_raw(ptr);
    }
}

fn ffi_error(error: String) -> *mut c_char {
    CString::new(error_envelope(error).to_string())
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"CString null byte"}"#).unwrap())
        .into_raw()
}

#[cfg(test)]
mod c_policy_callback_tests {
    use super::*;
    use crate::interceptors::LifecycleObserver;
    use crate::permissions::DataPlaneAccessControl;
    use crate::persistence::SqliteWalLogger;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct StorageCallbackState {
        rows: parking_lot::Mutex<std::collections::HashMap<String, Value>>,
        releases: AtomicUsize,
        closes: AtomicUsize,
        callback_thread: parking_lot::Mutex<Option<std::thread::ThreadId>>,
        close_thread: parking_lot::Mutex<Option<std::thread::ThreadId>>,
        close_in_tokio: AtomicBool,
    }

    unsafe extern "C" fn storage_callback(
        request: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        if request.is_null() || result.is_null() || user_data.is_null() {
            return -1;
        }
        let state = &*(user_data as *const StorageCallbackState);
        *state.callback_thread.lock() = Some(std::thread::current().id());
        let Ok(request) = CStr::from_ptr(request).to_str() else {
            return -1;
        };
        let Ok(request) = serde_json::from_str::<Value>(request) else {
            return -1;
        };
        let collection = request["collection"].as_str().unwrap_or_default();
        let key = request["key"].as_str().unwrap_or_default();
        let storage_key = format!("{collection}/{key}");
        let response = match request["op"].as_str() {
            Some("get") => state
                .rows
                .lock()
                .get(&storage_key)
                .cloned()
                .unwrap_or(Value::Null),
            Some("put") => {
                state
                    .rows
                    .lock()
                    .insert(storage_key, request["record"].clone());
                Value::Null
            }
            Some("put_if") => {
                let mut rows = state.rows.lock();
                match rows.entry(storage_key) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(request["record"].clone());
                        Value::Bool(true)
                    }
                    std::collections::hash_map::Entry::Occupied(_) => Value::Bool(false),
                }
            }
            Some("query") => Value::Array(Vec::new()),
            Some("delete") => Value::Bool(state.rows.lock().remove(&storage_key).is_some()),
            _ => return -1,
        };
        let Ok(encoded) = CString::new(response.to_string()) else {
            return -1;
        };
        *result = encoded.into_raw();
        0
    }

    unsafe extern "C" fn storage_result_free(result: *const c_char, user_data: *mut c_void) {
        if !result.is_null() {
            drop(CString::from_raw(result as *mut c_char));
            if !user_data.is_null() {
                let state = &*(user_data as *const StorageCallbackState);
                state.releases.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    unsafe extern "C" fn storage_close(user_data: *mut c_void) {
        if !user_data.is_null() {
            let state = &*(user_data as *const StorageCallbackState);
            *state.close_thread.lock() = Some(std::thread::current().id());
            state.close_in_tokio.store(
                tokio::runtime::Handle::try_current().is_ok(),
                Ordering::SeqCst,
            );
            state.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    unsafe extern "C" fn graph_step_callback(
        handler: *const c_char,
        _input: *const c_char,
        result: *mut *const c_char,
        _user_data: *mut c_void,
    ) -> i32 {
        if handler.is_null() || result.is_null() {
            return -1;
        }
        if CStr::from_ptr(handler).to_str().ok() != Some("echo") {
            return -1;
        }
        *result = CString::new(r#"{"answer":42}"#).unwrap().into_raw();
        0
    }

    unsafe extern "C" fn graph_step_result_free(result: *const c_char, _user_data: *mut c_void) {
        if !result.is_null() {
            drop(CString::from_raw(result as *mut c_char));
        }
    }

    struct SideEffectCallbackState {
        executions: AtomicUsize,
        status_result: parking_lot::Mutex<Option<String>>,
        status_error: std::sync::atomic::AtomicBool,
    }

    unsafe extern "C" fn side_effect_callback(
        name: *const c_char,
        input: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        if name.is_null() || input.is_null() || result.is_null() || user_data.is_null() {
            return 1;
        }
        let state = &*(user_data as *const SideEffectCallbackState);
        let Ok(name) = CStr::from_ptr(name).to_str() else {
            return 1;
        };
        let output = if name == "__ish_status_lookup" {
            if state.status_error.load(Ordering::SeqCst) {
                "provider unavailable".to_string()
            } else {
                state
                    .status_result
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "null".into())
            }
        } else {
            state.executions.fetch_add(1, Ordering::SeqCst);
            r#"{"executed":true}"#.into()
        };
        match CString::new(output) {
            Ok(output) => {
                *result = output.into_raw();
                if name == "__ish_status_lookup" && state.status_error.load(Ordering::SeqCst) {
                    1
                } else {
                    0
                }
            }
            Err(_) => 1,
        }
    }

    unsafe extern "C" fn side_effect_callback_release(
        result: *const c_char,
        _user_data: *mut c_void,
    ) {
        if !result.is_null() {
            drop(CString::from_raw(result as *mut c_char));
        }
    }

    fn ffi_call_json(operation: &str, payload: &Value) -> Value {
        let operation = CString::new(operation).unwrap();
        let payload = CString::new(payload.to_string()).unwrap();
        let response = unsafe { ish_ffi_call(operation.as_ptr(), payload.as_ptr()) };
        let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
        unsafe { ish_ffi_free(response) };
        serde_json::from_str(&text).unwrap()
    }

    fn run_side_effect(
        handle: &str,
        id: &str,
        key: &str,
        tier: &str,
        state: &SideEffectCallbackState,
    ) -> Value {
        let request = CString::new(
            json!({
                "handle": handle,
                "intent_id": id,
                "step_id": "step",
                "idempotency_key": key,
                "tool_name": "charge",
                "capability_tier": tier,
                "arguments": {"amount": 1}
            })
            .to_string(),
        )
        .unwrap();
        let response = unsafe {
            ish_ffi_transactional_side_effect_run(
                request.as_ptr(),
                Some(side_effect_callback),
                Some(side_effect_callback_release),
                state as *const SideEffectCallbackState as *mut c_void,
            )
        };
        let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
        unsafe { ish_ffi_free(response) };
        serde_json::from_str(&text).unwrap()
    }

    fn seed_committed_intent(handle: &str, id: &str, key: &str) {
        let logger = global_registry().persistence.get(handle).unwrap();
        let intent = crate::SideEffectIntent::pending(
            id,
            "step",
            key,
            "charge",
            r#"{"amount":1}"#,
            crate::CapabilityTier::StatusLookup,
        );
        logger.persist_intent(&intent).unwrap();
        logger
            .update_intent_status(id, crate::SideEffectStatus::CommittedIntent, None, None)
            .unwrap();
    }

    #[test]
    fn c_transactional_side_effect_runner_owns_replay_lookup_and_reconciliation() {
        let opened = ffi_call_json("persistence.create", &json!({"mode":"Memory"}));
        let handle = opened["data"]["handle"].as_str().unwrap();
        let state = SideEffectCallbackState {
            executions: AtomicUsize::new(0),
            status_result: parking_lot::Mutex::new(None),
            status_error: std::sync::atomic::AtomicBool::new(false),
        };

        let first = run_side_effect(
            handle,
            "ffi-stable",
            "ffi-stable-key",
            "StableIdempotency",
            &state,
        );
        assert_eq!(first["ok"], true, "{first}");
        let replay = run_side_effect(
            handle,
            "ffi-stable",
            "ffi-stable-key",
            "StableIdempotency",
            &state,
        );
        assert_eq!(replay["data"], json!({"executed":true}));
        assert_eq!(state.executions.load(Ordering::SeqCst), 1);

        seed_committed_intent(handle, "ffi-found", "ffi-found-key");
        *state.status_result.lock() = Some(r#"{"settled":true}"#.into());
        let found = run_side_effect(handle, "ffi-found", "ffi-found-key", "StatusLookup", &state);
        assert_eq!(found["data"], json!({"settled":true}));

        seed_committed_intent(handle, "ffi-miss", "ffi-miss-key");
        *state.status_result.lock() = None;
        let miss = run_side_effect(handle, "ffi-miss", "ffi-miss-key", "StatusLookup", &state);
        assert_eq!(miss["ok"], true, "{miss}");
        assert_eq!(state.executions.load(Ordering::SeqCst), 2);

        seed_committed_intent(handle, "ffi-manual", "ffi-manual-key");
        state.status_error.store(true, Ordering::SeqCst);
        let manual = run_side_effect(
            handle,
            "ffi-manual",
            "ffi-manual-key",
            "StatusLookup",
            &state,
        );
        assert_eq!(manual["ok"], false, "{manual}");
        assert!(
            manual["error"]
                .as_str()
                .unwrap()
                .contains("Manual reconciliation required"),
            "{manual}"
        );
        let logger = global_registry().persistence.get(handle).unwrap();
        assert_eq!(
            logger.get_intent("ffi-manual").unwrap().unwrap().status,
            crate::SideEffectStatus::ManualReconciliationRequired
        );
    }

    struct CallbackStepState(AtomicUsize);

    unsafe extern "C" fn retrying_step_callback(
        handler: *const c_char,
        _input: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        if handler.is_null() || result.is_null() || user_data.is_null() {
            return -1;
        }
        let state = &*(user_data as *const CallbackStepState);
        let attempt = state.0.fetch_add(1, Ordering::SeqCst);
        let output = if attempt == 0 {
            (1, "temporary host failure")
        } else {
            (0, r#"{"answer":42}"#)
        };
        *result = CString::new(output.1).unwrap().into_raw();
        output.0
    }

    #[test]
    fn c_workflow_graph_run_uses_rust_routing_and_host_step_callbacks() {
        let handle = "wal_graph_ffi_test";
        global_registry().persistence.insert(
            handle.into(),
            SqliteWalLogger::from_connector(
                Arc::new(crate::persistence::InMemoryStorageConnector::new()),
                crate::persistence::WalMode::Memory,
                16,
                crate::persistence::OverflowPolicy::Reject,
            ),
        );
        let request = CString::new(
            json!({
                "handle":handle,
                "workflow_id":"graph-test",
                "graph":{"entry":"first","max_steps":5,"nodes":[{"id":"first","handler":"echo"}],"edges":{"first":["END"]}},
                "initial_state":{}
            })
            .to_string(),
        )
        .unwrap();
        let response = unsafe {
            ish_ffi_workflow_graph_run(
                request.as_ptr(),
                Some(graph_step_callback),
                Some(graph_step_result_free),
                std::ptr::null_mut(),
            )
        };
        let text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        let envelope: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(envelope["ok"], true, "{text}");
        assert_eq!(envelope["data"]["status"], "completed");
        assert_eq!(envelope["data"]["state"]["answer"], 42);
        global_registry().persistence.remove(handle);
    }

    #[test]
    fn c_workflow_callback_step_run_owns_retry_and_replay() {
        let handle = "wal_callback_step_ffi_test";
        global_registry().persistence.insert(
            handle.into(),
            SqliteWalLogger::from_connector(
                Arc::new(crate::persistence::InMemoryStorageConnector::new()),
                crate::persistence::WalMode::Memory,
                16,
                crate::persistence::OverflowPolicy::Reject,
            ),
        );
        let state = CallbackStepState(AtomicUsize::new(0));
        let invoke = || {
            let request = CString::new(
                json!({
                    "handle":handle,
                    "workflow_id":"callback-step-test",
                    "step_name":"charge",
                    "step_key":"charge-1",
                    "input":{"amount":5},
                    "retries":1,
                    "backoff_seconds":0.0
                })
                .to_string(),
            )
            .unwrap();
            let response = unsafe {
                ish_ffi_workflow_callback_step_run(
                    request.as_ptr(),
                    Some(retrying_step_callback),
                    Some(graph_step_result_free),
                    &state as *const _ as *mut c_void,
                    std::ptr::null(),
                )
            };
            let text = unsafe { CStr::from_ptr(response) }
                .to_string_lossy()
                .into_owned();
            unsafe { ish_ffi_free(response) };
            serde_json::from_str::<Value>(&text).unwrap()
        };

        let first = invoke();
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(first["data"]["status"], "completed");
        assert_eq!(first["data"]["output"]["answer"], 42);
        assert_eq!(state.0.load(Ordering::SeqCst), 2);

        let replay = invoke();
        assert_eq!(replay["ok"], true, "{replay}");
        assert_eq!(replay["data"]["output"]["answer"], 42);
        assert_eq!(
            state.0.load(Ordering::SeqCst),
            2,
            "replay must skip callback"
        );
        global_registry().persistence.remove(handle);
    }

    #[test]
    fn c_storage_connector_registers_persists_and_closes_once() {
        let state = StorageCallbackState {
            rows: parking_lot::Mutex::new(std::collections::HashMap::new()),
            releases: AtomicUsize::new(0),
            closes: AtomicUsize::new(0),
            callback_thread: parking_lot::Mutex::new(None),
            close_thread: parking_lot::Mutex::new(None),
            close_in_tokio: AtomicBool::new(false),
        };
        let options = CString::new(r#"{"mode":"Memory","capacity":16}"#).unwrap();
        let opened = unsafe {
            ish_ffi_persistence_open_connector(
                options.as_ptr(),
                Some(storage_callback),
                Some(storage_result_free),
                Some(storage_close),
                &state as *const _ as *mut c_void,
            )
        };
        let opened_text = unsafe { CStr::from_ptr(opened) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(opened) };
        let envelope: Value = serde_json::from_str(&opened_text).unwrap();
        assert_eq!(envelope["ok"], true, "{opened_text}");
        let handle = envelope["data"]["handle"].as_str().unwrap();
        let request = CString::new(
            json!({"handle":handle,"trace_id":"connector-trace","agent_name":"agent","prompt":"hello","timestamp":1.0}).to_string(),
        )
        .unwrap();
        let response =
            unsafe { ish_ffi_call(c"persistence.trace.start".as_ptr(), request.as_ptr()) };
        let response_text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        assert!(response_text.contains("\"ok\":true"), "{response_text}");
        assert_eq!(state.rows.lock().len(), 1);
        assert_ne!(
            *state.callback_thread.lock(),
            Some(std::thread::current().id()),
            "storage host callbacks must run off the Rust caller thread"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            global_registry().persistence.remove(handle);
            assert!(tokio::runtime::Handle::try_current().is_ok());
        });
        assert_eq!(state.closes.load(Ordering::SeqCst), 1);
        assert_ne!(
            *state.close_thread.lock(),
            Some(std::thread::current().id()),
            "storage close callbacks must run off the Rust caller thread"
        );
        assert!(
            !state.close_in_tokio.load(Ordering::SeqCst),
            "storage close callbacks must run outside Tokio runtime threads"
        );
        assert!(state.releases.load(Ordering::SeqCst) > 0);
    }

    struct JsonPolicyTestData;

    struct LifecycleTestData(parking_lot::Mutex<Vec<String>>);

    unsafe extern "C" fn lifecycle_callback(
        request: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        if request.is_null() || result.is_null() || user_data.is_null() {
            return -1;
        }
        let data = &*(user_data as *const LifecycleTestData);
        let request: Value = match CStr::from_ptr(request)
            .to_str()
            .ok()
            .and_then(|text| serde_json::from_str(text).ok())
        {
            Some(value) => value,
            None => return -1,
        };
        data.0
            .lock()
            .push(request["event"].as_str().unwrap_or_default().to_string());
        let mut context = request["context"].clone();
        context["metadata"]["ffi_test"] = json!(true);
        match CString::new(context.to_string()) {
            Ok(context) => {
                *result = context.into_raw();
                0
            }
            Err(_) => -1,
        }
    }

    unsafe extern "C" fn lifecycle_result_free(context: *const c_char, _user_data: *mut c_void) {
        if !context.is_null() {
            drop(CString::from_raw(context as *mut c_char));
        }
    }

    #[tokio::test]
    async fn c_lifecycle_callback_round_trips_mutable_context() {
        let data = LifecycleTestData(parking_lot::Mutex::new(Vec::new()));
        let observer = CJsonLifecycleObserver {
            callback: lifecycle_callback,
            release: lifecycle_result_free,
            user_data: &data as *const _ as usize,
        };
        let mut context = crate::interceptors::LifecycleContext::new(
            "trace-ffi",
            crate::interceptors::LifecycleEntity::Model,
            "model",
            Some(json!({"prompt": "hello"})),
        );
        observer
            .dispatch(
                crate::interceptors::LifecycleEvent::BeforeModel,
                &mut context,
                None,
            )
            .await
            .expect("C callback should return a valid context");

        assert_eq!(context.metadata["ffi_test"], true);
        assert_eq!(*data.0.lock(), vec!["before_model"]);
    }

    unsafe extern "C" fn json_decision_callback(
        request: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        if request.is_null() || result.is_null() || user_data.is_null() {
            return -1;
        }
        let request: Value = match CStr::from_ptr(request)
            .to_str()
            .ok()
            .and_then(|s| serde_json::from_str(s).ok())
        {
            Some(value) => value,
            None => return -1,
        };
        let decision = if request["action"] == "sanitize" {
            json!({"allowed": true, "sanitized_payload": "[redacted]"})
        } else {
            json!({"allowed": true})
        };
        let Ok(encoded) = CString::new(decision.to_string()) else {
            return -1;
        };
        *result = encoded.into_raw();
        0
    }

    unsafe extern "C" fn json_decision_release(result: *const c_char, user_data: *mut c_void) {
        if !result.is_null() && !user_data.is_null() {
            drop(CString::from_raw(result as *mut c_char));
        }
    }

    #[test]
    fn json_policy_callback_supports_authorization_and_sanitization_decisions() {
        let data = JsonPolicyTestData;
        let policy = CJsonDataPlaneAccessControl {
            callback: json_decision_callback,
            release: json_decision_release,
            user_data: &data as *const _ as usize,
        };
        assert!(policy.check_access("agent", "vault", "export", 4).unwrap());
        assert_eq!(
            policy
                .sanitize_payload("agent", "vault", "export", "secret")
                .unwrap(),
            Some("[redacted]".to_string())
        );
    }

    #[test]
    fn generic_provider_config_treats_null_gateway_options_as_absent() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut content_length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = value.trim().parse::<usize>().unwrap();
                        }
                    }
                }
                let mut request_body = vec![0; content_length];
                reader.read_exact(&mut request_body).unwrap();
                let response = json!({
                    "id": "msg_test",
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Done."}],
                    "model": "fixture",
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 1, "output_tokens": 1}
                })
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.len(),
                    response
                )
                .unwrap();
            }
        });

        for include_null_options in [true, false] {
            let mut model = json!({
                "provider": "anthropic",
                "name": "fixture",
                "base_url": format!("http://{address}"),
                "api_key": "test-key"
            });
            if include_null_options {
                model["extra_headers"] = Value::Null;
                model["extra_body"] = Value::Null;
            }
            let args = json!({
                "model": model,
                "system_prompt": "stable system",
                "user_prompt": "hello"
            });
            let result = run_agent(&args, global_registry(), None, None, None, None, None, None)
                .expect("null or absent gateway options must not invalidate the model config");
            assert_eq!(result["content"], "Done.");
        }
        server.join().unwrap();
    }

    #[cfg(not(feature = "wasm"))]
    #[test]
    fn wasm_operation_reports_disabled_feature_at_api_boundary() {
        let response: Value = serde_json::from_str(&ish_invoke_json("sandbox.wasm.execute", "{}"))
            .expect("JSON response");
        assert_eq!(response["ok"], false);
        assert!(response["error"]
            .as_str()
            .unwrap()
            .contains("enable the `wasm` feature"));
    }

    #[test]
    fn ffi_runtime_is_reused_across_calls() {
        let first = shared_ffi_runtime() as *const tokio::runtime::Runtime;
        let second = shared_ffi_runtime() as *const tokio::runtime::Runtime;
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn ffi_sync_entrypoints_reject_nested_runtime_calls() {
        let error = ensure_outside_tokio_runtime().expect_err("runtime context must be rejected");
        assert!(error.contains("call them from a blocking thread"));
    }

    #[test]
    fn generic_checkpoint_fingerprint_ignores_resume_controls_and_rotated_credentials() {
        let first = json!({
            "checkpoint_run_id": "run-1",
            "resume_checkpoint": false,
            "model": {"name": "fixture", "api_key": "old-secret"}
        });
        let resumed = json!({
            "checkpoint_run_id": "run-1",
            "resume_checkpoint": true,
            "model": {"name": "fixture", "api_key": "new-secret"}
        });
        assert_eq!(
            default_checkpoint_execution_fingerprint(&first),
            default_checkpoint_execution_fingerprint(&resumed)
        );
        let gateway_old = json!({
            "model": {"provider":"openai_chat", "model":"fixture", "extra_headers": {
                "Authorization":"Bearer old-secret", "x-tenant":"tenant-a", "x-custom-auth":"old-value"
            }}
        });
        let gateway_rotated = json!({
            "model": {"provider":"openai_chat", "model":"fixture", "extra_headers": {
                "Authorization":"Bearer new-secret", "x-tenant":"tenant-a", "x-custom-auth":"new-value"
            }}
        });
        assert_eq!(
            default_checkpoint_execution_fingerprint(&gateway_old),
            default_checkpoint_execution_fingerprint(&gateway_rotated)
        );
        let changed_request = json!({
            "checkpoint_run_id": "run-1",
            "resume_checkpoint": true,
            "model": {"name": "other-model", "api_key": "new-secret"}
        });
        assert_ne!(
            default_checkpoint_execution_fingerprint(&first),
            default_checkpoint_execution_fingerprint(&changed_request)
        );
    }

    #[test]
    fn normalized_checkpoint_parser_is_shared_and_preserves_resume_identity() {
        let first = json!({
            "checkpoint_run_id": "run-1",
            "resume_checkpoint": false,
            "model": {"name": "fixture", "api_key": "secret"}
        });
        let resumed = json!({
            "checkpoint_run_id": "run-1",
            "resume_checkpoint": true,
            "model": {"name": "fixture", "api_key": "rotated-secret"}
        });
        let created = runner_checkpoint_options(&first).unwrap().unwrap();
        let continuation = runner_checkpoint_options(&resumed).unwrap().unwrap();
        assert_eq!(created.run_id, continuation.run_id);
        assert!(!created.resume);
        assert!(continuation.resume);
        assert_eq!(
            created.execution_fingerprint,
            continuation.execution_fingerprint
        );
        assert!(runner_checkpoint_options(&json!({"resume_checkpoint": true})).is_err());
    }

    #[test]
    fn agent_trace_context_parser_is_shared_with_native_adapters() {
        let request = json!({
            "trace_context": {
                "traceparent": "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                "tracestate": "vendor=value"
            }
        });
        let context = parse_agent_trace_context(&request).unwrap().unwrap();
        assert_eq!(
            context.traceparent.trace_id,
            "4bf92f3577b34da6a3ce929d0e0e4736"
        );
        assert_eq!(context.traceparent.parent_id, "00f067aa0ba902b7");
        assert_eq!(context.tracestate.as_deref(), Some("vendor=value"));
        assert!(parse_agent_trace_context(&json!({"trace_context": {}})).is_err());
    }

    #[test]
    fn generic_abi_runner_checkpoint_controls_use_registered_persistence() {
        let handle = format!("runner_checkpoint_{}", Uuid::new_v4());
        global_registry()
            .persistence
            .insert(handle.clone(), SqliteWalLogger::in_memory().unwrap());
        let get_payload = json!({"handle": handle.clone(), "run_id": "not-created"}).to_string();
        let get: Value =
            serde_json::from_str(&ish_invoke_json("runner.checkpoint.get", &get_payload)).unwrap();
        assert_eq!(get["ok"], true);
        assert!(get["data"]["checkpoint"].is_null());
        let reconcile_payload = json!({
            "handle": handle,
            "run_id": "not-created",
            "expected_revision": 1,
            "sequence": 0,
            "state": {"checkpoint_version": 1}
        })
        .to_string();
        let reconcile: Value = serde_json::from_str(&ish_invoke_json(
            "runner.checkpoint.reconcile",
            &reconcile_payload,
        ))
        .unwrap();
        assert_eq!(reconcile["ok"], false);
        global_registry().persistence.remove(&handle);
    }

    use std::io::{Read, Write};
    use std::net::TcpListener;
    #[test]
    fn c_cancellation_token_contains_panicking_waker() {
        use std::future::Future;
        use std::task::{Context, Poll, Wake, Waker};

        struct PanickingWaker;
        impl Wake for PanickingWaker {
            fn wake(self: Arc<Self>) {
                panic!("test waker panic");
            }

            fn wake_by_ref(self: &Arc<Self>) {
                panic!("test waker panic");
            }
        }

        let token = IshCancellationToken {
            token: CancellationToken::new(),
        };
        let mut cancelled = Box::pin(token.token.cancelled());
        let waker = Waker::from(Arc::new(PanickingWaker));
        let mut context = Context::from_waker(&waker);
        assert!(matches!(
            cancelled.as_mut().poll(&mut context),
            Poll::Pending
        ));

        // This crosses the public extern "C" entry point. The implementation
        // must contain the notification panic rather than unwind across FFI.
        let result = catch_unwind(AssertUnwindSafe(|| unsafe {
            ish_ffi_cancellation_token_cancel(&token)
        }));
        assert!(result.is_ok());
        assert!(token.token.is_cancelled());
    }

    #[test]
    fn generic_ffi_agent_run_hydrates_and_appends_native_session_history() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut byte = [0_u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                let headers = String::from_utf8_lossy(&request);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                let body_start = request.len();
                request.resize(body_start + content_length, 0);
                stream.read_exact(&mut request[body_start..]).unwrap();
                let body: Value = serde_json::from_slice(&request[body_start..]).unwrap();
                requests.push(body);

                let response = json!({
                    "choices": [{"message": {"role": "assistant", "content": "fixture reply"}}],
                    "usage": {"prompt_tokens": 2, "completion_tokens": 1}
                })
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.len(),
                    response
                )
                .unwrap();
            }
            requests
        });

        let registry = global_registry();
        let persistence_handle = format!("ffi_session_test_{}", Uuid::new_v4());
        registry.persistence.insert(
            persistence_handle.clone(),
            SqliteWalLogger::in_memory().unwrap(),
        );
        let session_id = format!("ffi-session-{}", Uuid::new_v4());
        let run = |prompt: &str, trace: &str| {
            let payload = json!({
                "agent_name": "ffi-session-test",
                "model": {
                    "provider": "openai_chat",
                    "name": "fixture-model",
                    "base_url": format!("http://{address}/v1"),
                    "api_key": "fixture",
                    "retry_attempts": 0
                },
                "persistence_handle": persistence_handle,
                "session_id": session_id,
                "trace_id": trace,
                "user_prompt": prompt
            });
            let response: Value =
                serde_json::from_str(&ish_invoke_json("agent.run", &payload.to_string())).unwrap();
            assert_eq!(response["ok"], true, "{response}");
            response["data"].clone()
        };

        let first = run("first prompt", "ffi-session-trace-1");
        let second = run("second prompt", "ffi-session-trace-2");
        let requests = server.join().unwrap();
        assert_eq!(first["content"], "fixture reply");
        assert_eq!(second["content"], "fixture reply");
        let second_messages = requests[1]["messages"].as_array().unwrap();
        assert!(second_messages
            .iter()
            .any(|message| { message["role"] == "user" && message["content"] == "first prompt" }));
        assert!(second_messages.iter().any(|message| {
            message["role"] == "assistant" && message["content"] == "fixture reply"
        }));
        assert!(second_messages
            .iter()
            .any(|message| { message["role"] == "user" && message["content"] == "second prompt" }));

        registry.persistence.remove(&persistence_handle);
    }

    #[test]
    fn cost_configuration_rejects_invalid_agent_model_and_cascade_rates() {
        for invalid in [
            json!({"prompt_cost_per_million_tokens": -1}),
            json!({"max_cost_usd": -0.01}),
            json!({"model": {"completion_cost_per_million_tokens": "unknown"}}),
            json!({"model": {"providers": [{"prompt_cost_per_million_tokens": -2}]}}),
            json!({"cost_rate_provenance": {"source": "", "revision": "r1", "expires_at_unix": 4102444800.0}}),
            json!({"model": {"providers": [{"cost_rate_provenance": {"source": "card", "revision": "", "expires_at_unix": 4102444800.0}}]}}),
        ] {
            let error = validate_cost_configuration(&invalid).unwrap_err();
            assert!(error.starts_with("CostConfigurationError:"), "{error}");
        }
        assert!(validate_cost_configuration(&json!({
            "prompt_cost_per_million_tokens": 0.0,
            "completion_cost_per_million_tokens": 12.5,
            "max_cost_usd": 0.25,
            "model": {"providers": [{"prompt_cost_per_million_tokens": 1.0}]}
        }))
        .is_ok());
        assert!(validate_cost_configuration(&json!({
            "prompt_cost_per_million_tokens": null,
            "completion_cost_per_million_tokens": null,
            "max_cost_usd": null,
            "model": {"prompt_cost_per_million_tokens": null}
        }))
        .is_ok());
    }

    struct CallbackData {
        policy_requests: ParkingMutex<Vec<String>>,
        stream_events: ParkingMutex<Vec<String>>,
    }

    unsafe extern "C" fn allow_and_record(request: *const c_char, user_data: *mut c_void) -> i32 {
        if request.is_null() || user_data.is_null() {
            return -1;
        }
        let data = &*(user_data as *const CallbackData);
        let request = CStr::from_ptr(request).to_string_lossy().into_owned();
        data.policy_requests.lock().push(request);
        1
    }

    unsafe extern "C" fn record_stream_event(event: *const c_char, user_data: *mut c_void) {
        if event.is_null() || user_data.is_null() {
            return;
        }
        let data = &*(user_data as *const CallbackData);
        let event = CStr::from_ptr(event).to_string_lossy().into_owned();
        data.stream_events.lock().push(event);
    }

    #[test]
    fn c_policy_callback_authorizes_before_native_handle_resolution() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local fixture");
        let address = listener.local_addr().unwrap();
        let request_count = Arc::new(AtomicUsize::new(0));
        let server_count = request_count.clone();
        let server = std::thread::spawn(move || {
            for request_index in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept model request");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 2048];
                let header_end = loop {
                    let read = stream.read(&mut buffer).expect("read model request");
                    assert!(read > 0, "model request closed before headers");
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while request.len() < header_end + content_length {
                    let read = stream.read(&mut buffer).expect("read request body");
                    assert!(read > 0, "model request closed before body");
                    request.extend_from_slice(&buffer[..read]);
                }
                server_count.fetch_add(1, Ordering::SeqCst);
                let stream_chunk = if request_index == 0 {
                    json!({
                        "choices": [{
                            "index": 0,
                            "delta": {"tool_calls": [{
                                "index": 0,
                                "id": "call_1",
                                "type": "function",
                                "function": {
                                    "name": "hash_data",
                                    "arguments": "{\"text\":\"$SOURCE_DATA:restricted\"}"
                                }
                            }]}
                        }]
                    })
                } else {
                    json!({"choices": [{"index": 0, "delta": {"content": "complete"}}]})
                };
                let body = format!("data: {}\n\ndata: [DONE]\n\n", stream_chunk);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .expect("write model response");
            }
        });

        let callback_data = CallbackData {
            policy_requests: ParkingMutex::new(Vec::new()),
            stream_events: ParkingMutex::new(Vec::new()),
        };
        let payload = json!({
            "agent_name": "c_binding_agent",
            "system_prompt": "Use the tool.",
            "user_prompt": "Hash restricted data.",
            "model": {
                "provider": "openai_chat",
                "name": "fixture",
                "base_url": format!("http://{address}/v1"),
                "api_key": "fixture"
            },
            "tools": [{
                "name": "hash_data",
                "operation": "crypto.sha256",
                "parameters": {"type": "object", "properties": {"text": {"type": "string"}}}
            }],
            "inherited_source_data": {"restricted": "sensitive"}
        })
        .to_string();
        let payload = CString::new(payload).unwrap();
        let response = unsafe {
            ish_ffi_agent_stream_with_policy(
                payload.as_ptr(),
                Some(record_stream_event),
                Some(allow_and_record),
                &callback_data as *const _ as *mut c_void,
            )
        };
        let response_text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        server.join().expect("model fixture thread");

        assert!(response_text.contains("\"ok\":true"), "{response_text}");
        assert!(
            response_text.contains("\"content\":\"complete\""),
            "{response_text}"
        );
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        let recorded = callback_data.policy_requests.lock();
        assert_eq!(recorded.len(), 1);
        let request: Value = serde_json::from_str(&recorded[0]).unwrap();
        assert_eq!(request["calling_agent"], "c_binding_agent");
        assert_eq!(request["source_tool"], "restricted");
        assert_eq!(request["target_tool"], "hash_data");
        let events = callback_data.stream_events.lock();
        assert!(events
            .iter()
            .any(|event| event.contains("\"event_type\":\"token\"")));
        assert!(events
            .iter()
            .any(|event| event.contains("\"event_type\":\"tool_start\"")));
        assert!(events
            .iter()
            .any(|event| event.contains("\"event_type\":\"tool_end\"")));
        assert!(events
            .iter()
            .any(|event| event.contains("\"event_type\":\"done\"")));
    }
}
