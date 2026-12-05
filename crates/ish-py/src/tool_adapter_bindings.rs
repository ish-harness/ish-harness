use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

static NEXT_TOOL_INVOCATION_ID: AtomicU64 = AtomicU64::new(1);

// 7. Python Tool Adapter
pub(crate) struct PyToolAdapter {
    name: String,
    description: String,
    py_tool: Py<PyAny>,
    shared_err: Arc<Mutex<Option<PyErr>>>,
    callback_loop: Option<(Py<PyAny>, u64)>,
    callback_context: Py<PyAny>,
    allow_event_loop_sync: bool,
    pending_invocations: Arc<Mutex<HashMap<String, PendingPyInvocation>>>,
}

struct PendingPyInvocation {
    state: Py<PyAny>,
    callback_context: Py<PyAny>,
}

impl PendingPyInvocation {
    fn clone_refs(&self, py: Python<'_>) -> (Py<PyAny>, Py<PyAny>) {
        (
            self.state.clone_ref(py),
            self.callback_context.clone_ref(py),
        )
    }
}

pub(crate) fn capture_running_python_loop(py: Python<'_>) -> Option<(Py<PyAny>, u64)> {
    let asyncio = py.import("asyncio").ok()?;
    let event_loop = asyncio.call_method0("get_running_loop").ok()?;
    if !event_loop
        .call_method0("is_running")
        .and_then(|value| value.extract::<bool>())
        .unwrap_or(false)
    {
        return None;
    }
    let thread_id = py
        .import("threading")
        .ok()?
        .call_method0("get_ident")
        .ok()?
        .extract::<u64>()
        .ok()?;
    Some((event_loop.unbind(), thread_id))
}

pub(crate) fn copy_python_callback_context(
    py: Python<'_>,
    base_context: &Bound<'_, PyAny>,
    callback_loop: Option<&(Py<PyAny>, u64)>,
) -> Result<Py<PyAny>, String> {
    let context = base_context
        .call_method0("copy")
        .map_err(|error| error.to_string())?;

    if let Some((event_loop, _)) = callback_loop {
        if let Ok(runner_module) = py.import("ish.primitives.runner") {
            if let Ok(loop_var) = runner_module.getattr("_current_callback_loop") {
                let current_loop = context
                    .call_method1("get", (&loop_var,))
                    .map_err(|error| error.to_string())?;
                if current_loop.is_none() {
                    let set_loop = loop_var.getattr("set").map_err(|error| error.to_string())?;
                    context
                        .call_method1("run", (set_loop, event_loop))
                        .map_err(|error| error.to_string())?;
                }
            }
        }
    }

    Ok(context.unbind())
}

impl PyToolAdapter {
    /// Capture the currently running Python loop, when present, for async
    /// callbacks. Direct NativeRunner users should construct the runner while
    /// its owning loop is running; later calls from a different/stopped loop
    /// fail promptly instead of dispatching onto a stale loop.
    pub fn new(
        name: String,
        description: String,
        tool: Py<PyAny>,
        shared_err: Arc<Mutex<Option<PyErr>>>,
        allow_event_loop_sync: bool,
    ) -> Self {
        let callback_loop = Python::attach(capture_running_python_loop);
        let callback_context = Python::attach(|py| {
            py.import("contextvars")
                .and_then(|contextvars| contextvars.call_method0("copy_context"))
                .map(|context| context.unbind())
                .unwrap_or_else(|_| {
                    py.import("contextvars")
                        .and_then(|contextvars| contextvars.getattr("Context"))
                        .and_then(|context_type| context_type.call0())
                        .map(Bound::unbind)
                        .expect("contextvars.Context is available in supported Python")
                })
        });
        Self {
            name,
            description,
            py_tool: tool,
            shared_err,
            callback_loop,
            callback_context,
            allow_event_loop_sync,
            pending_invocations: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

fn invoke_awaitable_on_loop(
    py: Python<'_>,
    awaitable: &Bound<'_, PyAny>,
    event_loop: &Bound<'_, PyAny>,
) -> Result<String, String> {
    let bridge = PyModule::from_code(
        py,
        c"async def await_value(value):\n    return await value\n",
        c"<ish-async-bridge>",
        c"_ish_async_bridge",
    )
    .map_err(|error| error.to_string())?;
    let coroutine = bridge
        .getattr("await_value")
        .and_then(|factory| factory.call1((awaitable,)))
        .map_err(|error| error.to_string())?;
    let asyncio = py.import("asyncio").map_err(|error| error.to_string())?;
    let future =
        match asyncio.call_method1("run_coroutine_threadsafe", (coroutine.clone(), event_loop)) {
            Ok(future) => future,
            Err(error) => {
                let _ = coroutine.call_method0("close");
                return Err(error.to_string());
            }
        };
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let callback = PyCFunction::new_closure(
        py,
        None,
        None,
        move |args: &Bound<'_, PyTuple>, _kwargs: Option<&Bound<'_, PyDict>>| -> PyResult<()> {
            let completed = args.get_item(0)?;
            let result = completed
                .call_method0("result")
                .map_err(|error| error.to_string())
                .and_then(|value| value.extract::<String>().map_err(|error| error.to_string()));
            let _ = sender.send(result);
            Ok(())
        },
    )
    .map_err(|error| error.to_string())?;
    future
        .call_method1("add_done_callback", (callback,))
        .map_err(|error| error.to_string())?;

    enum BridgeWait {
        Completed(Result<String, String>),
        TimedOut,
        Disconnected,
    }

    let receiver = Arc::new(Mutex::new(receiver));
    loop {
        let receiver = Arc::clone(&receiver);
        let outcome = py.detach(move || {
            let Ok(receiver) = receiver.lock() else {
                return BridgeWait::Disconnected;
            };
            match receiver.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(result) => BridgeWait::Completed(result),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => BridgeWait::TimedOut,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => BridgeWait::Disconnected,
            }
        });
        match outcome {
            BridgeWait::Completed(result) => return result,
            BridgeWait::Disconnected => {
                return Err("Python async callback result was not delivered".to_string());
            }
            BridgeWait::TimedOut => {
                let loop_running = event_loop
                    .call_method0("is_running")
                    .and_then(|value| value.extract::<bool>())
                    .unwrap_or(false);
                if !loop_running {
                    let _ = future.call_method0("cancel");
                    return Err(
                        "Async Python callback event loop stopped before the callback completed"
                            .to_string(),
                    );
                }
            }
        }
    }
}

fn invoke_python_tool(
    tool: Py<PyAny>,
    shared_err: Arc<Mutex<Option<PyErr>>>,
    callback_exception: Arc<AtomicBool>,
    arguments: serde_json::Value,
    callback_loop: Option<(Py<PyAny>, u64)>,
    callback_context: Option<Py<PyAny>>,
    allow_event_loop_sync: bool,
) -> Result<String, String> {
    Python::attach(|py| -> Result<String, String> {
        let py_args = pythonize(py, &arguments).map_err(|error| error.to_string())?;
        let tool_bound = tool.bind(py);
        let callback_context = callback_context.as_ref().map(|context| context.bind(py));
        let res = if let Ok(dict) = py_args.cast::<PyDict>() {
            if tool_bound.is_callable() {
                if let Some(context) = callback_context.as_ref() {
                    context.call_method("run", (tool_bound,), Some(dict))
                } else {
                    tool_bound.call((), Some(dict))
                }
            } else if tool_bound.hasattr("func").unwrap_or(false) {
                let func = tool_bound
                    .getattr("func")
                    .map_err(|error| error.to_string())?;
                if let Some(context) = callback_context.as_ref() {
                    context.call_method("run", (&func,), Some(dict))
                } else {
                    func.call((), Some(dict))
                }
            } else {
                if let Some(context) = callback_context.as_ref() {
                    context.call_method1("run", (tool_bound, dict))
                } else {
                    tool_bound.call1((dict,))
                }
            }
        } else {
            if let Some(context) = callback_context.as_ref() {
                context.call_method1("run", (tool_bound, py_args))
            } else {
                tool_bound.call1((py_args,))
            }
        };
        let bound_res = match res {
            Ok(result) => result,
            Err(error) => {
                let error_type = error.get_type(py);
                let type_name = error_type.name().map_err(|value| value.to_string())?;
                callback_exception.store(true, Ordering::Release);
                if let Ok(mut lock) = shared_err.lock() {
                    *lock = Some(error.clone_ref(py));
                }
                if type_name == "ApprovalRequired" {
                    return Err(format!("ApprovalRequired::{error}"));
                }
                return Err(format!("FatalPythonError::{type_name}::{error}"));
            }
        };
        if bound_res.hasattr("__await__").unwrap_or(false) {
            if allow_event_loop_sync {
                if bound_res.hasattr("close").unwrap_or(false) {
                    let _ = bound_res.call_method0("close");
                }
                return Err(
                    "A synchronous Python tool returned an awaitable on the event-loop sync fast path; declare it async so it can be scheduled safely".to_string(),
                );
            }
            if let Some((event_loop, loop_thread_id)) = callback_loop {
                let event_loop = event_loop.bind(py);
                let is_running = event_loop
                    .call_method0("is_running")
                    .and_then(|value| value.extract::<bool>())
                    .unwrap_or(false);
                if !is_running {
                    if bound_res.hasattr("close").unwrap_or(false) {
                        let _ = bound_res.call_method0("close");
                    }
                    return Err(
                        "Async Python callback was created while an event loop was running, but that loop has stopped".to_string(),
                    );
                }
                let current_thread_id = py
                    .import("threading")
                    .and_then(|threading| threading.call_method0("get_ident"))
                    .and_then(|value| value.extract::<u64>())
                    .map_err(|error| error.to_string())?;
                if current_thread_id == loop_thread_id {
                    if bound_res.hasattr("close").unwrap_or(false) {
                        let _ = bound_res.call_method0("close");
                    }
                    return Err(
                        "Cannot synchronously wait for an async Python callback on its event-loop thread; run NativeRunner.run_sync with `asyncio.to_thread`".to_string(),
                    );
                }
                invoke_awaitable_on_loop(py, &bound_res, event_loop)
            } else {
                let asyncio = py.import("asyncio").map_err(|error| error.to_string())?;
                asyncio
                    .call_method1("run", (bound_res,))
                    .map_err(|error| error.to_string())?
                    .extract::<String>()
                    .map_err(|error| error.to_string())
            }
        } else {
            bound_res
                .extract::<String>()
                .map_err(|error| error.to_string())
        }
    })
}

pub(crate) async fn invoke_python_tool_blocking<F>(invoke: F) -> Result<String, String>
where
    F: FnOnce() -> Result<String, String> + Send + 'static,
{
    tokio::task::spawn_blocking(invoke)
        .await
        .map_err(|error| format!("ToolExecutionTaskError: {error}"))?
}

fn finish_python_tool_output(
    tool: Py<PyAny>,
    shared_err: Arc<Mutex<Option<PyErr>>>,
    callback_context: Option<Py<PyAny>>,
    publish: bool,
) -> Result<(), String> {
    Python::attach(|py| {
        let bound = tool.bind(py);
        if !bound.hasattr("finish_tool_output").unwrap_or(false) {
            return Ok(());
        }
        let method = bound
            .getattr("finish_tool_output")
            .map_err(|error| error.to_string())?;
        let context = callback_context.as_ref().map(|context| context.bind(py));
        let result = if let Some(context) = context {
            context.call_method1("run", (method, publish))
        } else {
            method.call1((publish,))
        };
        match result {
            Ok(_) => Ok(()),
            Err(error) => {
                let type_name = error
                    .get_type(py)
                    .name()
                    .and_then(|value| value.extract::<String>())
                    .unwrap_or_else(|_| "Exception".to_string());
                if let Ok(mut lock) = shared_err.lock() {
                    *lock = Some(error.clone_ref(py));
                }
                Err(format!("FatalPythonError::{type_name}::{error}"))
            }
        }
    })
}

async fn invoke_py_tool_adapter(
    adapter: &PyToolAdapter,
    arguments: serde_json::Value,
    callback_exception: Arc<AtomicBool>,
) -> Result<String, String> {
    let tool = Python::attach(|py| adapter.py_tool.clone_ref(py));
    let shared_err = adapter.shared_err.clone();
    let callback_loop = Python::attach(|py| {
        adapter
            .callback_loop
            .as_ref()
            .map(|(event_loop, thread_id)| (event_loop.clone_ref(py), *thread_id))
    });
    let callback_context = Python::attach(|py| {
        copy_python_callback_context(
            py,
            adapter.callback_context.bind(py),
            adapter.callback_loop.as_ref(),
        )
        .ok()
    });
    let allow_event_loop_sync = adapter.allow_event_loop_sync;
    invoke_python_tool_blocking(move || {
        invoke_python_tool(
            tool,
            shared_err,
            callback_exception,
            arguments,
            callback_loop,
            callback_context,
            allow_event_loop_sync,
        )
    })
    .await
}

fn prepare_python_tool_invocation(
    tool: Py<PyAny>,
    arguments: serde_json::Value,
    callback_context: Py<PyAny>,
    shared_err: Arc<Mutex<Option<PyErr>>>,
) -> Result<Py<PyAny>, String> {
    Python::attach(|py| {
        let method = tool
            .bind(py)
            .getattr("_ish_prepare_invocation")
            .map_err(|error| error.to_string())?;
        let args = pythonize(py, &arguments).map_err(|error| error.to_string())?;
        let result = callback_context
            .bind(py)
            .call_method1("run", (method, args));
        match result {
            Ok(state) => Ok(state.unbind()),
            Err(error) => {
                let type_name = error
                    .get_type(py)
                    .name()
                    .and_then(|value| value.extract::<String>())
                    .unwrap_or_else(|_| "Exception".to_string());
                if let Ok(mut lock) = shared_err.lock() {
                    *lock = Some(error.clone_ref(py));
                }
                if type_name == "ApprovalRequired" {
                    Err(format!("ApprovalRequired::{error}"))
                } else {
                    Err(format!("FatalPythonError::{type_name}::{error}"))
                }
            }
        }
    })
}

fn run_python_tool_state_method(
    tool: Py<PyAny>,
    state: Py<PyAny>,
    callback_context: Py<PyAny>,
    shared_err: Arc<Mutex<Option<PyErr>>>,
    method_name: &'static str,
    returns_string: bool,
    output: Option<String>,
) -> Result<Option<String>, String> {
    Python::attach(|py| {
        let method = tool
            .bind(py)
            .getattr(method_name)
            .map_err(|error| error.to_string())?;
        let state = state.bind(py);
        let result = if let Some(output) = output {
            callback_context
                .bind(py)
                .call_method1("run", (method, state, output))
        } else {
            callback_context
                .bind(py)
                .call_method1("run", (method, state))
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                let type_name = error
                    .get_type(py)
                    .name()
                    .and_then(|value| value.extract::<String>())
                    .unwrap_or_else(|_| "Exception".to_string());
                if let Ok(mut lock) = shared_err.lock() {
                    *lock = Some(error.clone_ref(py));
                }
                if type_name == "ApprovalRequired" {
                    return Err(format!("ApprovalRequired::{error}"));
                }
                return Err(format!("FatalPythonError::{type_name}::{error}"));
            }
        };
        if returns_string {
            result
                .extract::<String>()
                .map(Some)
                .map_err(|error| error.to_string())
        } else {
            Ok(None)
        }
    })
}

#[async_trait]
impl ToolBackend for PyToolAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn exposed_to_model(&self) -> bool {
        Python::attach(|py| {
            self.py_tool
                .bind(py)
                .getattr("exposed_to_model")
                .and_then(|v| v.extract())
                .unwrap_or(true)
        })
    }

    fn available_to_model(&self) -> bool {
        Python::attach(|py| {
            self.py_tool
                .bind(py)
                .call_method0("available_to_model")
                .and_then(|value| value.extract())
                .unwrap_or(true)
        })
    }

    fn raw_handles(&self) -> bool {
        Python::attach(|py| {
            self.py_tool
                .bind(py)
                .getattr("raw_handles")
                .and_then(|v| v.extract())
                .unwrap_or(false)
        })
    }

    fn handle_resolution_mode(&self) -> ToolHandleResolutionMode {
        // Only tools that explicitly request raw host references need Python
        // to preserve opaque markers. Ordinary tools use Rust's portable
        // resolver for ObjectTable and BlobTable handles.
        if self.raw_handles() {
            ToolHandleResolutionMode::HostAdapter
        } else {
            ToolHandleResolutionMode::Core
        }
    }

    fn uses_staged_invocation(&self) -> bool {
        Python::attach(|py| {
            self.py_tool
                .bind(py)
                .call_method0("_ish_uses_staged_invocation")
                .and_then(|value| value.extract())
                .unwrap_or(false)
        })
    }

    async fn prepare_invocation(
        &self,
        arguments: serde_json::Value,
    ) -> Result<ish_core::runner::PreparedToolInvocation, ToolCallError> {
        let tool = Python::attach(|py| self.py_tool.clone_ref(py));
        let callback_context = Python::attach(|py| {
            copy_python_callback_context(
                py,
                self.callback_context.bind(py),
                self.callback_loop.as_ref(),
            )
        })
        .map_err(ToolCallError::Recoverable)?;
        let prepare_context = Python::attach(|py| callback_context.clone_ref(py));
        let prepare_arguments = arguments.clone();
        let shared_err = self.shared_err.clone();
        let state = tokio::task::spawn_blocking(move || {
            prepare_python_tool_invocation(tool, prepare_arguments, prepare_context, shared_err)
        })
        .await
        .map_err(|error| ToolCallError::Fatal(format!("ToolPreparationTaskError: {error}")))?
        .map_err(ToolCallError::from_legacy)?;

        let token = format!(
            "ish-inv-{}",
            NEXT_TOOL_INVOCATION_ID.fetch_add(1, AtomicOrdering::Relaxed)
        );
        self.pending_invocations
            .lock()
            .map_err(|_| ToolCallError::Fatal("Tool invocation registry poisoned".into()))?
            .insert(
                token.clone(),
                PendingPyInvocation {
                    state,
                    callback_context,
                },
            );
        Ok(ish_core::runner::PreparedToolInvocation {
            arguments,
            adapter_token: Some(token),
        })
    }

    async fn before_invocation(
        &self,
        invocation: &ish_core::runner::PreparedToolInvocation,
    ) -> Result<(), ToolCallError> {
        let token = invocation.adapter_token.as_deref().ok_or_else(|| {
            ToolCallError::Fatal("Staged Python invocation is missing its adapter token".into())
        })?;
        let refs = Python::attach(|py| {
            self.pending_invocations
                .lock()
                .ok()
                .and_then(|pending| pending.get(token).map(|entry| entry.clone_refs(py)))
        })
        .ok_or_else(|| ToolCallError::Fatal("Python invocation token is missing".into()))?;
        let tool = Python::attach(|py| self.py_tool.clone_ref(py));
        let shared_err = self.shared_err.clone();
        tokio::task::spawn_blocking(move || {
            run_python_tool_state_method(
                tool,
                refs.0,
                refs.1,
                shared_err,
                "_ish_before_invocation",
                false,
                None,
            )
        })
        .await
        .map_err(|error| ToolCallError::Fatal(format!("ToolBeforeHookTaskError: {error}")))?
        .map(|_| ())
        .map_err(ToolCallError::from_legacy)
    }

    async fn normalize_invocation(
        &self,
        invocation: &ish_core::runner::PreparedToolInvocation,
    ) -> Result<(), ToolCallError> {
        let token = invocation.adapter_token.as_deref().ok_or_else(|| {
            ToolCallError::Fatal("Staged Python invocation is missing its adapter token".into())
        })?;
        let refs = Python::attach(|py| {
            self.pending_invocations
                .lock()
                .ok()
                .and_then(|pending| pending.get(token).map(|entry| entry.clone_refs(py)))
        })
        .ok_or_else(|| ToolCallError::Fatal("Python invocation token is missing".into()))?;
        let tool = Python::attach(|py| self.py_tool.clone_ref(py));
        let shared_err = self.shared_err.clone();
        tokio::task::spawn_blocking(move || {
            run_python_tool_state_method(
                tool,
                refs.0,
                refs.1,
                shared_err,
                "_ish_normalize_invocation",
                false,
                None,
            )
        })
        .await
        .map_err(|error| ToolCallError::Fatal(format!("ToolNormalizationTaskError: {error}")))?
        .map(|_| ())
        .map_err(ToolCallError::from_legacy)
    }

    async fn invoke_prepared(
        &self,
        invocation: &ish_core::runner::PreparedToolInvocation,
    ) -> Result<String, ToolCallError> {
        let token = invocation.adapter_token.clone().ok_or_else(|| {
            ToolCallError::Fatal("Staged Python invocation is missing its adapter token".into())
        })?;
        let refs = Python::attach(|py| {
            self.pending_invocations
                .lock()
                .ok()
                .and_then(|pending| pending.get(&token).map(|entry| entry.clone_refs(py)))
        })
        .ok_or_else(|| ToolCallError::Fatal("Python invocation token is missing".into()))?;
        let tool = Python::attach(|py| self.py_tool.clone_ref(py));
        let shared_err = self.shared_err.clone();
        tokio::task::spawn_blocking(move || {
            run_python_tool_state_method(
                tool,
                refs.0,
                refs.1,
                shared_err,
                "_ish_invoke_prepared",
                true,
                None,
            )
        })
        .await
        .map_err(|error| ToolCallError::Fatal(format!("ToolInvocationTaskError: {error}")))?
        .map_err(ToolCallError::from_legacy)?
        .ok_or_else(|| ToolCallError::Fatal("Prepared Python tool returned no output".into()))
    }

    async fn after_invocation(
        &self,
        invocation: &ish_core::runner::PreparedToolInvocation,
        output: String,
    ) -> Result<String, ToolCallError> {
        let token = invocation.adapter_token.clone().ok_or_else(|| {
            ToolCallError::Fatal("Staged Python invocation is missing its adapter token".into())
        })?;
        let refs = Python::attach(|py| {
            self.pending_invocations
                .lock()
                .ok()
                .and_then(|pending| pending.get(&token).map(|entry| entry.clone_refs(py)))
        })
        .ok_or_else(|| ToolCallError::Fatal("Python invocation token is missing".into()))?;
        let tool = Python::attach(|py| self.py_tool.clone_ref(py));
        let shared_err = self.shared_err.clone();
        let invocations = Arc::clone(&self.pending_invocations);
        let (result, execution_error) = tokio::task::spawn_blocking(move || {
            let state_for_error = Python::attach(|py| refs.0.clone_ref(py));
            let result = run_python_tool_state_method(
                tool,
                refs.0,
                refs.1,
                shared_err,
                "_ish_after_invocation",
                true,
                Some(output),
            );
            let execution_error = Python::attach(|py| {
                state_for_error
                    .bind(py)
                    .cast::<PyDict>()
                    .ok()
                    .and_then(|state| state.get_item("execution_error").ok().flatten())
                    .and_then(|value| value.extract::<String>().ok())
            });
            let completed = invocations
                .lock()
                .ok()
                .and_then(|mut pending| pending.remove(&token));
            drop(completed);
            (result, execution_error)
        })
        .await
        .map_err(|error| ToolCallError::Fatal(format!("ToolAfterHookTaskError: {error}")))?;
        let output = result.map_err(ToolCallError::from_legacy)?.ok_or_else(|| {
            ToolCallError::Fatal("Prepared Python tool returned no output".into())
        })?;
        match execution_error {
            Some(error) => Err(ToolCallError::RecoverableObservation(error)),
            None => Ok(output),
        }
    }

    async fn discard_invocation(&self, invocation: &ish_core::runner::PreparedToolInvocation) {
        let Some(token) = invocation.adapter_token.as_deref() else {
            return;
        };
        let discarded = self
            .pending_invocations
            .lock()
            .ok()
            .and_then(|mut pending| pending.remove(token));
        drop(discarded);
    }

    fn read_only(&self) -> bool {
        Python::attach(|py| {
            let tool = self.py_tool.bind(py);
            if let Ok(read_only) = tool.getattr("read_only") {
                if let Ok(value) = read_only.extract::<bool>() {
                    return value;
                }
            }
            tool.getattr("mutates")
                .and_then(|value| value.extract::<bool>())
                .map(|mutates| !mutates)
                .unwrap_or(false)
        })
    }

    fn mutates(&self) -> bool {
        Python::attach(|py| {
            let tool = self.py_tool.bind(py);
            if let Ok(mutates) = tool.getattr("mutates") {
                if let Ok(b) = mutates.extract::<bool>() {
                    return b;
                }
            }
            if let Ok(read_only) = tool.getattr("read_only") {
                if let Ok(b) = read_only.extract::<bool>() {
                    return !b;
                }
            }
            true
        })
    }

    fn parallel_safe(&self) -> bool {
        Python::attach(|py| {
            self.py_tool
                .bind(py)
                .getattr("parallel_safe")
                .and_then(|value| value.extract())
                .unwrap_or(false)
        })
    }

    fn cancellation_interrupts_in_flight(&self) -> bool {
        self.read_only() && !self.uses_staged_invocation()
    }

    fn return_direct(&self) -> bool {
        Python::attach(|py| {
            self.py_tool
                .bind(py)
                .getattr("return_direct")
                .and_then(|value| value.extract())
                .unwrap_or(false)
        })
    }

    fn requires_approval(&self) -> Result<bool, String> {
        Python::attach(|py| {
            let bound = self.py_tool.bind(py);
            // Minimal host tool implementations need not implement approval APIs.
            if !bound.hasattr("is_approval_required").unwrap_or(false) {
                return Ok(bound
                    .getattr("requires_approval")
                    .and_then(|value| value.extract::<bool>())
                    .unwrap_or(false));
            }
            bound
                .call_method0("is_approval_required")
                .and_then(|v| v.extract())
                .map_err(|err| {
                    let type_name = err
                        .get_type(py)
                        .name()
                        .and_then(|name| name.extract::<String>())
                        .unwrap_or_else(|_| "Exception".to_string());
                    if let Ok(mut lock) = self.shared_err.lock() {
                        *lock = Some(err.clone_ref(py));
                    }
                    format!("FatalPythonError::{type_name}::{err}")
                })
        })
    }

    fn approval_granted(&self) -> bool {
        Python::attach(|py| {
            self.py_tool
                .bind(py)
                .getattr("approval_granted")
                .and_then(|v| v.extract())
                .unwrap_or(false)
        })
    }

    fn approval_granted_for(&self, arguments: &serde_json::Value) -> bool {
        Python::attach(|py| {
            let bound = self.py_tool.bind(py);
            if !bound.hasattr("approval_granted_for").unwrap_or(false) {
                return false;
            }
            let Ok(argument_value) = pythonize::pythonize(py, arguments) else {
                return false;
            };
            bound
                .call_method1("approval_granted_for", (argument_value,))
                .and_then(|value| value.extract())
                .unwrap_or(false)
        })
    }

    fn openai_schema_json(&self) -> Option<serde_json::Value> {
        Python::attach(|py| {
            let bound = self.py_tool.bind(py);
            bound
                .call_method0("to_openai_tool")
                .ok()
                .and_then(|v| depythonize(&v).ok())
        })
    }

    fn accepts_secret_at_path(&self, path: &str) -> bool {
        Python::attach(|py| {
            let bound = self.py_tool.bind(py);
            let mut paths = Vec::new();
            for attr in &["secret_input_paths", "secret_inputs", "x_ish_secret_inputs"] {
                if let Ok(val) = bound.getattr(*attr) {
                    paths.extend(extract_secret_paths(&val));
                }
            }
            if let Ok(func) = bound.getattr("func") {
                for attr in &["secret_input_paths", "secret_inputs", "x_ish_secret_inputs"] {
                    if let Ok(val) = func.getattr(*attr) {
                        paths.extend(extract_secret_paths(&val));
                    }
                }
            }
            let schema = bound
                .call_method0("to_openai_tool")
                .ok()
                .and_then(|value| depythonize::<serde_json::Value>(&value).ok());
            ish_core::runner::accepts_secret_at_path(&paths, schema.as_ref(), path)
        })
    }

    fn is_unfoldable(&self) -> bool {
        Python::attach(|py| {
            let bound = self.py_tool.bind(py);
            for attr in &["unfoldable", "x_ish_unfoldable"] {
                if let Ok(val) = bound.getattr(*attr) {
                    if let Ok(b) = val.extract::<bool>() {
                        return b;
                    }
                }
            }
            if let Ok(func) = bound.getattr("func") {
                for attr in &["unfoldable", "x_ish_unfoldable"] {
                    if let Ok(val) = func.getattr(*attr) {
                        if let Ok(b) = val.extract::<bool>() {
                            return b;
                        }
                    }
                }
            }
            if let Ok(schema_meth) = bound.getattr("to_openai_tool") {
                if let Ok(schema) = schema_meth.call0() {
                    if let Ok(dict) = depythonize::<serde_json::Value>(&schema) {
                        if dict
                            .get("function")
                            .and_then(|f| f.get("parameters"))
                            .and_then(|p| p.get("x-ish-unfoldable"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        {
                            return true;
                        }
                        if let Some(props) = dict
                            .get("function")
                            .and_then(|f| f.get("parameters"))
                            .and_then(|p| p.get("properties"))
                            .and_then(|pr| pr.as_object())
                        {
                            for (_k, v) in props {
                                if v.get("x-ish-unfoldable")
                                    .and_then(|b| b.as_bool())
                                    .unwrap_or(false)
                                {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
            false
        })
    }

    fn unfold_strategy(&self) -> Option<String> {
        Python::attach(|py| {
            let bound = self.py_tool.bind(py);
            for attr in &["unfold_strategy", "x_ish_unfold_strategy"] {
                if let Ok(val) = bound.getattr(*attr) {
                    if let Ok(s) = val.extract::<String>() {
                        return Some(s);
                    }
                }
            }
            if let Ok(func) = bound.getattr("func") {
                for attr in &["unfold_strategy", "x_ish_unfold_strategy"] {
                    if let Ok(val) = func.getattr(*attr) {
                        if let Ok(s) = val.extract::<String>() {
                            return Some(s);
                        }
                    }
                }
            }
            None
        })
    }

    async fn call(&self, arguments: serde_json::Value) -> Result<String, String> {
        invoke_py_tool_adapter(self, arguments, Arc::new(AtomicBool::new(false))).await
    }

    async fn call_classified(&self, arguments: serde_json::Value) -> Result<String, ToolCallError> {
        let callback_exception = Arc::new(AtomicBool::new(false));
        match invoke_py_tool_adapter(self, arguments, Arc::clone(&callback_exception)).await {
            Ok(result) => Ok(result),
            Err(error) => {
                if callback_exception.load(Ordering::Acquire) {
                    Err(ToolCallError::Fatal(error))
                } else {
                    Err(ToolCallError::from_legacy(error))
                }
            }
        }
    }

    async fn finish_tool_output(&self, publish: bool) -> Result<(), String> {
        let tool = Python::attach(|py| self.py_tool.clone_ref(py));
        let shared_err = self.shared_err.clone();
        let callback_context = Python::attach(|py| {
            copy_python_callback_context(
                py,
                self.callback_context.bind(py),
                self.callback_loop.as_ref(),
            )
            .ok()
        });
        tokio::task::spawn_blocking(move || {
            finish_python_tool_output(tool, shared_err, callback_context, publish)
        })
        .await
        .map_err(|error| format!("ToolOutputFinalizeTaskError: {error}"))?
    }
}

#[cfg(test)]
mod staged_invocation_tests {
    use super::{PyToolAdapter, ToolCallError};
    use ish_core::runner::ToolBackend;
    use pyo3::prelude::*;
    use pyo3::types::PyModule;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn invocation_tokens_isolate_state_and_release_references() {
        Python::initialize();
        let tool = Python::attach(|py| {
            PyModule::from_code(
                py,
                c"class Tool:\n    def _ish_uses_staged_invocation(self): return True\n    def _ish_prepare_invocation(self, arguments): return {'arguments': arguments}\n    def _ish_normalize_invocation(self, state): state['normalized'] = True\n    def _ish_before_invocation(self, state):\n        assert state['normalized']\n        state['before'] = True\n    def _ish_invoke_prepared(self, state):\n        assert state['before']\n        return state['arguments']['id']\n    def _ish_after_invocation(self, state, output):\n        state['after'] = True\n        return output + '-after'\n",
                c"<staged-invocation-test>",
                c"staged_invocation_test",
            )
            .unwrap()
            .getattr("Tool")
            .unwrap()
            .call0()
            .unwrap()
            .unbind()
        });
        let adapter = PyToolAdapter::new(
            "token_test".into(),
            "token state test".into(),
            tool,
            Arc::new(Mutex::new(None)),
            false,
        );

        let first = adapter
            .prepare_invocation(serde_json::json!({"id": "first"}))
            .await
            .unwrap();
        let second = adapter
            .prepare_invocation(serde_json::json!({"id": "second"}))
            .await
            .unwrap();
        assert_eq!(adapter.pending_invocations.lock().unwrap().len(), 2);

        adapter.normalize_invocation(&second).await.unwrap();
        adapter.before_invocation(&second).await.unwrap();
        adapter.normalize_invocation(&first).await.unwrap();
        adapter.before_invocation(&first).await.unwrap();
        assert_eq!(adapter.invoke_prepared(&second).await.unwrap(), "second");
        assert_eq!(adapter.pending_invocations.lock().unwrap().len(), 2);
        assert_eq!(
            adapter
                .after_invocation(&second, "second".into())
                .await
                .unwrap(),
            "second-after"
        );
        assert_eq!(adapter.invoke_prepared(&first).await.unwrap(), "first");
        assert_eq!(
            adapter
                .after_invocation(&first, "first".into())
                .await
                .unwrap(),
            "first-after"
        );
        assert!(adapter.pending_invocations.lock().unwrap().is_empty());

        let abandoned = adapter
            .prepare_invocation(serde_json::json!({"id": "abandoned"}))
            .await
            .unwrap();
        assert_eq!(adapter.pending_invocations.lock().unwrap().len(), 1);
        adapter.discard_invocation(&abandoned).await;
        assert!(adapter.pending_invocations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn staged_python_callback_error_remains_visible_and_is_recoverable() {
        Python::initialize();
        let tool = Python::attach(|py| {
            PyModule::from_code(
                py,
                c"class Tool:\n    def _ish_uses_staged_invocation(self): return True\n    def _ish_prepare_invocation(self, arguments): return {}\n    def _ish_normalize_invocation(self, state): pass\n    def _ish_before_invocation(self, state): pass\n    def _ish_invoke_prepared(self, state):\n        state['execution_error'] = 'Tool Execution Error: ValueError: bad input'\n        return state['execution_error']\n    def _ish_after_invocation(self, state, output):\n        state['after_output'] = output\n        return output\n",
                c"<staged-callback-error-test>",
                c"staged_callback_error_test",
            )
            .unwrap()
            .getattr("Tool")
            .unwrap()
            .call0()
            .unwrap()
            .unbind()
        });
        let adapter = PyToolAdapter::new(
            "callback_error".into(),
            "callback error classification test".into(),
            tool,
            Arc::new(Mutex::new(None)),
            false,
        );

        let invocation = adapter
            .prepare_invocation(serde_json::json!({}))
            .await
            .unwrap();
        adapter.normalize_invocation(&invocation).await.unwrap();
        adapter.before_invocation(&invocation).await.unwrap();
        let output = adapter.invoke_prepared(&invocation).await.unwrap();
        assert_eq!(output, "Tool Execution Error: ValueError: bad input");
        assert_eq!(
            adapter.after_invocation(&invocation, output).await,
            Err(ToolCallError::RecoverableObservation(
                "Tool Execution Error: ValueError: bad input".into()
            ))
        );
        assert!(adapter.pending_invocations.lock().unwrap().is_empty());
    }
}
