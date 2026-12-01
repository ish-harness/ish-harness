use super::*;

type PyModelResultTuple = (
    Option<String>,
    Vec<CoreToolCall>,
    u64,
    u64,
    u64,
    u64,
    u64,
    Option<String>,
    Option<String>,
    Option<f64>,
    Option<CostRateProvenance>,
);

async fn finish_stream_with_pending_chunks<T>(
    joined: Result<Result<T, String>, tokio::task::JoinError>,
    chunk_rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    on_chunk: &mut (dyn FnMut(String) + Send),
) -> Result<T, String> {
    let result = match joined {
        Ok(result) => result,
        Err(error) => Err(format!("Python model stream task failed: {error}")),
    };
    while let Ok(chunk) = chunk_rx.try_recv() {
        on_chunk(chunk);
    }
    result
}

#[cfg(test)]
mod stream_chunk_tests {
    use super::finish_stream_with_pending_chunks;

    #[tokio::test]
    async fn completed_model_task_does_not_drop_buffered_chunks() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send("last chunk".to_string()).unwrap();

        let task = tokio::spawn(async { Ok::<_, String>("model result".to_string()) });
        let joined = task.await;
        let mut chunks = Vec::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            finish_stream_with_pending_chunks(joined, &mut receiver, &mut |chunk| {
                chunks.push(chunk)
            }),
        )
        .await
        .expect("completion must not wait for callback channel closure");

        assert_eq!(result.as_deref(), Ok("model result"));
        assert_eq!(chunks, ["last chunk"]);
        drop(sender);
    }
}

// 8. Python Model Adapter
pub(super) struct PyModelObserver {
    pub(super) model: Py<PyAny>,
    pub(super) shared_err: Arc<Mutex<Option<PyErr>>>,
}

impl PyModelObserver {
    fn call(&self, method: &str, payload: &serde_json::Value) -> Result<(), String> {
        Python::attach(|py| {
            let value = pythonize(py, payload).map_err(|e| e.to_string())?;
            match self.model.bind(py).call_method1(method, (value,)) {
                Ok(_) => Ok(()),
                Err(err) => {
                    let kind = err
                        .get_type(py)
                        .name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| "Exception".to_string());
                    if let Ok(mut lock) = self.shared_err.lock() {
                        *lock = Some(err.clone_ref(py));
                    }
                    Err(format!("FatalPythonError::{kind}::{err}"))
                }
            }
        })
    }
}

impl ish_core::models::ModelObserver for PyModelObserver {
    fn before_generate(&self, history: &[CoreChatMessage]) -> Result<(), String> {
        let value = serde_json::to_value(history).map_err(|e| e.to_string())?;
        self.call("_before_native_model", &value)
    }

    fn after_generate(&self, response: &ModelResponse) -> Result<(), String> {
        self.call(
            "_after_native_model",
            &serde_json::json!({
                "content": response.content,
                "tool_calls": response.tool_calls,
                "prompt_tokens": response.prompt_tokens,
                "completion_tokens": response.completion_tokens,
                "provider": response.provider,
                "model": response.model,
                "estimated_cost_usd": response.estimated_cost_usd,
            }),
        )
    }

    fn before_generate_call(
        &self,
        call_id: u64,
        history: &[CoreChatMessage],
    ) -> Result<(), String> {
        self.call(
            "_before_native_model",
            &serde_json::json!({ "call_id": call_id, "messages": history }),
        )
    }

    fn after_generate_call(&self, call_id: u64, response: &ModelResponse) -> Result<(), String> {
        self.call(
            "_after_native_model",
            &serde_json::json!({
                "call_id": call_id,
                "content": response.content,
                "tool_calls": response.tool_calls,
                "prompt_tokens": response.prompt_tokens,
                "completion_tokens": response.completion_tokens,
                "provider": response.provider,
                "model": response.model,
                "estimated_cost_usd": response.estimated_cost_usd,
                "cost_rate_provenance": response.cost_rate_provenance,
                "latency_ms": response.latency_ms,
            }),
        )
    }

    fn error_generate_call(
        &self,
        call_id: u64,
        error: &ish_core::models::ModelError,
    ) -> Result<(), String> {
        self.call(
            "_on_native_model_error",
            &serde_json::json!({
                "call_id": call_id,
                "error": error.to_string(),
                "error_type": format!("{error:?}").split('(').next().unwrap_or("ModelError"),
            }),
        )
    }
}

pub struct PyModelAdapter {
    py_model: Py<PyAny>,
    shared_err: Arc<Mutex<Option<PyErr>>>,
    chunk_callback: Option<Py<PyAny>>,
    callback_loop: Option<(Py<PyAny>, u64)>,
    callback_context: Py<PyAny>,
    host_model_options: serde_json::Value,
}

impl PyModelAdapter {
    /// Capture the current loop so async host-model methods can run on the
    /// loop that owns their clients and synchronization primitives.
    pub fn new(model: Py<PyAny>, shared_err: Arc<Mutex<Option<PyErr>>>) -> Self {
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
        let host_model_options = Python::attach(|py| {
            let bound = model.bind(py);
            let is_host_provider = bound
                .getattr("__ish_host_model_provider__")
                .and_then(|value| value.extract::<bool>())
                .unwrap_or(false);
            if is_host_provider {
                bound
                    .getattr("options")
                    .ok()
                    .and_then(|value| depythonize::<serde_json::Value>(&value).ok())
                    .filter(serde_json::Value::is_object)
                    .unwrap_or_else(|| serde_json::json!({}))
            } else {
                serde_json::json!({})
            }
        });
        Self {
            py_model: model,
            shared_err,
            chunk_callback: None,
            callback_loop,
            callback_context,
            host_model_options,
        }
    }
}

impl PyModelAdapter {
    async fn generate_internal(
        &self,
        history: &[CoreChatMessage],
        tools: &[serde_json::Value],
        output_schema: Option<&serde_json::Value>,
    ) -> Result<ModelResponse, String> {
        let history_vec = history.to_vec();
        let history_json = serde_json::to_value(&history_vec).map_err(|e| e.to_string())?;
        let tools_json = serde_json::Value::Array(tools.to_vec());

        let result = Python::attach(|py| -> Result<PyModelResultTuple, String> {
            let py_history = pythonize(py, &history_json).map_err(|e| e.to_string())?;
            let ish_types = py
                .import("ish.primitives.types")
                .map_err(|e| e.to_string())?;
            let chat_msg_cls = ish_types
                .getattr("ChatMessage")
                .map_err(|e| e.to_string())?;
            let py_msgs = PyList::empty(py);
            if let Ok(list) = py_history.cast::<PyList>() {
                for item in list.iter() {
                    if let Ok(dict) = item.cast::<PyDict>() {
                        if let Ok(msg) = chat_msg_cls.call((), Some(dict)) {
                            let _ = py_msgs.append(msg);
                        } else {
                            let _ = py_msgs.append(item);
                        }
                    } else {
                        let _ = py_msgs.append(item);
                    }
                }
            }
            let model_bound = self.py_model.bind(py);
            let callback_context = copy_python_callback_context(
                py,
                self.callback_context.bind(py),
                self.callback_loop.as_ref(),
            )
            .map_err(|error| format!("Could not capture Python model callback context: {error}"))?;
            let callback_context = callback_context.bind(py);
            let runner_module = py
                .import("ish.primitives.runner")
                .map_err(|e| e.to_string())?;
            let awaitable_bridge = runner_module
                .getattr("_run_python_awaitable")
                .map_err(|e| e.to_string())?;
            let py_tools = pythonize(py, &tools_json).map_err(|e| e.to_string())?;
            let call_kwargs = PyDict::new(py);
            call_kwargs
                .set_item("tools", py_tools.clone())
                .map_err(|e| e.to_string())?;
            if let Some(callback) = self.chunk_callback.as_ref() {
                call_kwargs
                    .set_item("on_chunk", callback.bind(py))
                    .map_err(|e| e.to_string())?;
            }

            let is_host_provider = model_bound
                .getattr("__ish_host_model_provider__")
                .and_then(|value| value.extract::<bool>())
                .unwrap_or(false);
            let resp = if is_host_provider {
                let integrations = py
                    .import("ish.integrations.models")
                    .map_err(|error| error.to_string())?;
                let request_type = integrations
                    .getattr("HostModelRequest")
                    .map_err(|error| error.to_string())?;
                let request_kwargs = PyDict::new(py);
                request_kwargs
                    .set_item("messages", py_msgs.clone())
                    .and_then(|_| request_kwargs.set_item("tools", py_tools.clone()))
                    .map_err(|error| error.to_string())?;
                let schema = match output_schema {
                    Some(schema) => pythonize(py, schema).map_err(|error| error.to_string())?,
                    None => py.None().into_bound(py),
                };
                request_kwargs
                    .set_item("output_schema", schema)
                    .map_err(|error| error.to_string())?;
                request_kwargs
                    .set_item(
                        "options",
                        pythonize(py, &self.host_model_options)
                            .map_err(|error| error.to_string())?,
                    )
                    .map_err(|error| error.to_string())?;
                let request = request_type
                    .call((), Some(&request_kwargs))
                    .map_err(|error| format!("Could not construct HostModelRequest: {error}"))?;
                let generate = model_bound.getattr("generate").map_err(|error| {
                    format!("Could not get host model generate method: {error}")
                })?;
                let generated = match callback_context.call_method1("run", (generate, request)) {
                    Ok(generated) => generated,
                    Err(error) => {
                        if let Ok(mut lock) = self.shared_err.lock() {
                            *lock = Some(error.clone_ref(py));
                        }
                        return Err(format!("Host model generate call failed: {error}"));
                    }
                };
                if generated.hasattr("__await__").unwrap_or(false) {
                    match callback_context.call_method1("run", (awaitable_bridge, generated)) {
                        Ok(response) => response,
                        Err(error) => {
                            if let Ok(mut lock) = self.shared_err.lock() {
                                *lock = Some(error.clone_ref(py));
                            }
                            return Err(format!("Host model await failed: {error}"));
                        }
                    }
                } else {
                    generated
                }
            } else if model_bound.hasattr("_generate_sync").unwrap_or(false) {
                match callback_context.call_method(
                    "run",
                    (
                        model_bound
                            .getattr("_generate_sync")
                            .map_err(|e| e.to_string())?,
                        py_msgs.clone(),
                    ),
                    Some(&call_kwargs),
                ) {
                    Ok(r) => r,
                    Err(err) => {
                        // Preserve compatibility with lightweight host models
                        // whose synchronous interface only accepts messages.
                        let is_unsupported_tools_kwarg = err
                            .to_string()
                            .contains("unexpected keyword argument 'tools'");
                        if is_unsupported_tools_kwarg {
                            if let Ok(r) = callback_context.call_method1(
                                "run",
                                (
                                    model_bound
                                        .getattr("_generate_sync")
                                        .map_err(|e| e.to_string())?,
                                    py_msgs.clone(),
                                ),
                            ) {
                                r
                            } else {
                                let err_type = err.get_type(py);
                                let type_name = err_type.name().map_err(|e| e.to_string())?;
                                if let Ok(mut lock) = self.shared_err.lock() {
                                    *lock = Some(err.clone_ref(py));
                                }
                                return Err(format!("FatalPythonError::{type_name}::{err}"));
                            }
                        } else {
                            let err_type = err.get_type(py);
                            let type_name = err_type.name().map_err(|e| e.to_string())?;
                            if let Ok(mut lock) = self.shared_err.lock() {
                                *lock = Some(err.clone_ref(py));
                            }
                            return Err(format!("FatalPythonError::{type_name}::{err}"));
                        }
                    }
                }
            } else if model_bound.hasattr("generate").unwrap_or(false) {
                let gen_res = match callback_context.call_method(
                    "run",
                    (
                        model_bound.getattr("generate").map_err(|e| e.to_string())?,
                        py_msgs.clone(),
                    ),
                    Some(&call_kwargs),
                ) {
                    Ok(r) => r,
                    Err(err) => {
                        let err_type = err.get_type(py);
                        let type_name = err_type.name().map_err(|e| e.to_string())?;
                        if let Ok(mut lock) = self.shared_err.lock() {
                            *lock = Some(err.clone_ref(py));
                        }
                        return Err(format!("FatalPythonError::{type_name}::{err}"));
                    }
                };
                if gen_res.hasattr("__await__").unwrap_or(false) {
                    match callback_context.call_method1("run", (awaitable_bridge, gen_res)) {
                        Ok(r) => r,
                        Err(err) => {
                            let err_type = err.get_type(py);
                            let type_name = err_type.name().map_err(|e| e.to_string())?;
                            if let Ok(mut lock) = self.shared_err.lock() {
                                *lock = Some(err.clone_ref(py));
                            }
                            return Err(format!("FatalPythonError::{type_name}::{err}"));
                        }
                    }
                } else {
                    gen_res
                }
            } else if model_bound.is_callable() {
                match callback_context.call_method1("run", (model_bound.clone(), py_msgs.clone())) {
                    Ok(r) => r,
                    Err(err) => {
                        let err_type = err.get_type(py);
                        let type_name = err_type.name().map_err(|e| e.to_string())?;
                        if let Ok(mut lock) = self.shared_err.lock() {
                            *lock = Some(err.clone_ref(py));
                        }
                        return Err(format!("FatalPythonError::{type_name}::{err}"));
                    }
                }
            } else {
                return Err("Model object is not callable and has no generate method".to_string());
            };

            let content: Option<String> = resp.getattr("content").and_then(|c| c.extract()).ok();
            if is_host_provider {
                if let (Some(callback), Some(content)) =
                    (self.chunk_callback.as_ref(), content.as_ref())
                {
                    callback
                        .bind(py)
                        .call1((content,))
                        .map_err(|error| error.to_string())?;
                }
            }
            let mut calls: Vec<CoreToolCall> = Vec::new();
            if let Ok(tc_attr) = resp.getattr("tool_calls") {
                if let Ok(tc_list) = tc_attr.cast::<PyList>() {
                    for item in tc_list.iter() {
                        let id: String = item
                            .getattr("id")
                            .and_then(|v| v.extract())
                            .unwrap_or_else(|_| "tc_0".to_string());
                        let name: String = item
                            .getattr("name")
                            .and_then(|v| v.extract())
                            .unwrap_or_default();
                        let args_val: serde_json::Value =
                            if let Ok(args) = item.getattr("arguments") {
                                depythonize(&args)
                                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new()))
                            } else {
                                serde_json::Value::Object(serde_json::Map::new())
                            };
                        calls.push(CoreToolCall {
                            id,
                            name,
                            arguments: args_val,
                        });
                    }
                }
            }
            let p_tok: u64 = resp
                .getattr("prompt_tokens")
                .and_then(|v| v.extract())
                .unwrap_or(0);
            let cached_prompt_tokens: u64 = resp
                .getattr("cached_prompt_tokens")
                .and_then(|v| v.extract())
                .unwrap_or(0);
            let cache_write_tokens: u64 = resp
                .getattr("cache_write_tokens")
                .and_then(|v| v.extract())
                .unwrap_or(0);
            let c_tok: u64 = resp
                .getattr("completion_tokens")
                .and_then(|v| v.extract())
                .unwrap_or(0);
            let reasoning_tokens: u64 = resp
                .getattr("reasoning_tokens")
                .and_then(|v| v.extract())
                .unwrap_or(0);
            let provider: Option<String> = resp
                .getattr("provider")
                .and_then(|v| v.extract())
                .ok()
                .filter(|value: &String| !value.is_empty());
            let model: Option<String> = resp
                .getattr("model")
                .and_then(|v| v.extract())
                .ok()
                .filter(|value: &String| !value.is_empty());
            let estimated_cost_usd: Option<f64> = resp
                .getattr("estimated_cost_usd")
                .and_then(|v| v.extract())
                .ok()
                .filter(|value: &f64| value.is_finite() && *value >= 0.0);
            let cost_rate_provenance: Option<CostRateProvenance> = resp
                .getattr("cost_rate_provenance")
                .ok()
                .filter(|value| !value.is_none())
                .and_then(|value| depythonize(&value).ok());
            Ok((
                content,
                calls,
                p_tok,
                cached_prompt_tokens,
                cache_write_tokens,
                c_tok,
                reasoning_tokens,
                provider,
                model,
                estimated_cost_usd,
                cost_rate_provenance,
            ))
        })?;

        let (
            content,
            tool_calls,
            prompt_tokens,
            cached_prompt_tokens,
            cache_write_tokens,
            completion_tokens,
            reasoning_tokens,
            provider,
            model,
            estimated_cost_usd,
            cost_rate_provenance,
        ) = result;
        Ok(ModelResponse {
            content,
            tool_calls,
            prompt_tokens,
            cached_prompt_tokens,
            cache_write_tokens,
            completion_tokens,
            reasoning_tokens,
            total_tokens: prompt_tokens + completion_tokens,
            latency_ms: 0.0,
            provider,
            model,
            estimated_cost_usd,
            cost_rate_provenance,
        })
    }
}

#[async_trait]
impl ModelBackend for PyModelAdapter {
    async fn generate(&self, history: &[CoreChatMessage]) -> Result<ModelResponse, String> {
        self.generate_with_tools(history, &[]).await
    }

    async fn generate_with_tools(
        &self,
        history: &[CoreChatMessage],
        tools: &[serde_json::Value],
    ) -> Result<ModelResponse, String> {
        self.generate_internal(history, tools, None).await
    }

    async fn generate_with_tools_and_schema(
        &self,
        history: &[CoreChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
    ) -> Result<ModelResponse, String> {
        self.generate_internal(history, tools, schema).await
    }

    async fn generate_stream_with_tools(
        &self,
        history: &[CoreChatMessage],
        tools: &[serde_json::Value],
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        self.generate_stream_with_tools_and_schema(history, tools, None, on_chunk)
            .await
    }

    async fn generate_stream_with_tools_and_schema(
        &self,
        history: &[CoreChatMessage],
        tools: &[serde_json::Value],
        schema: Option<&serde_json::Value>,
        on_chunk: &mut (dyn FnMut(String) + Send),
    ) -> Result<ModelResponse, String> {
        let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let callback = Python::attach(|py| {
            PyCFunction::new_closure(
                py,
                None,
                None,
                move |args: &Bound<'_, PyTuple>,
                      _kwargs: Option<&Bound<'_, PyDict>>|
                      -> PyResult<()> {
                    let chunk = args.get_item(0)?.extract::<String>()?;
                    let _ = chunk_tx.send(chunk);
                    Ok(())
                },
            )
            .map(|function| function.into_any().unbind())
            .map_err(|error| error.to_string())
        })?;
        let model = Python::attach(|py| self.py_model.clone_ref(py));
        let adapter = PyModelAdapter {
            py_model: model,
            shared_err: self.shared_err.clone(),
            chunk_callback: Some(callback),
            callback_loop: self.callback_loop.as_ref().map(|(event_loop, thread_id)| {
                Python::attach(|py| (event_loop.clone_ref(py), *thread_id))
            }),
            callback_context: Python::attach(|py| self.callback_context.clone_ref(py)),
            host_model_options: self.host_model_options.clone(),
        };
        let history = history.to_vec();
        let tools = tools.to_vec();
        let schema = schema.cloned();
        // This adapter only invokes synchronous Python model methods (and runs
        // returned awaitables with asyncio.run). It does not need a Tokio
        // runtime, so avoid creating/entering one on the blocking-pool thread.
        let mut task = tokio::task::spawn_blocking(move || {
            futures::executor::block_on(adapter.generate_internal(
                &history,
                &tools,
                schema.as_ref(),
            ))
        });
        let mut chunks_closed = false;
        loop {
            tokio::select! {
                chunk = chunk_rx.recv(), if !chunks_closed => {
                    match chunk {
                        Some(chunk) => on_chunk(chunk),
                        None => chunks_closed = true,
                    }
                }
                result = &mut task => {
                    return finish_stream_with_pending_chunks(result, &mut chunk_rx, on_chunk).await;
                }
            }
        }
    }
}

#[pyclass(name = "NativeProviderModel")]
#[derive(Clone)]
pub struct PyProviderModel {
    inner: Arc<CoreProviderModel>,
}

#[pymethods]
impl PyProviderModel {
    #[new]
    #[pyo3(signature = (provider, model, base_url, api_key, temperature=None, timeout=120.0, retry_attempts=3, prompt_cost_per_million_tokens=None, completion_cost_per_million_tokens=None, max_output_tokens=None, cost_rate_provenance_json=None, cached_prompt_cost_per_million_tokens=None, cache_write_cost_per_million_tokens=None, extra_headers_json=None, extra_body_json=None, stream_options_include_usage=None, anthropic_prompt_caching=false, reasoning_effort=None, store=false))]
    pub fn new(
        provider: String,
        model: String,
        base_url: String,
        api_key: String,
        temperature: Option<f64>,
        timeout: f64,
        retry_attempts: i64,
        prompt_cost_per_million_tokens: Option<f64>,
        completion_cost_per_million_tokens: Option<f64>,
        max_output_tokens: Option<i64>,
        cost_rate_provenance_json: Option<String>,
        cached_prompt_cost_per_million_tokens: Option<f64>,
        cache_write_cost_per_million_tokens: Option<f64>,
        extra_headers_json: Option<String>,
        extra_body_json: Option<String>,
        stream_options_include_usage: Option<bool>,
        anthropic_prompt_caching: bool,
        reasoning_effort: Option<String>,
        store: bool,
    ) -> PyResult<Self> {
        let temperature = temperature.unwrap_or(0.7);
        if !temperature.is_finite() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "temperature must be finite",
            ));
        }
        let provenance = cost_rate_provenance_json
            .map(|value| serde_json::from_str::<CostRateProvenance>(&value))
            .transpose()
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let extra_headers = extra_headers_json
            .map(|value| serde_json::from_str::<serde_json::Value>(&value))
            .transpose()
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let extra_body = extra_body_json
            .map(|value| serde_json::from_str::<serde_json::Value>(&value))
            .transpose()
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        Ok(Self {
            inner: Arc::new(
                CoreProviderModel::new(provider, model, base_url, api_key, temperature)
                    .with_reasoning_effort(reasoning_effort)
                    .with_timeout_seconds(timeout)
                    .with_retry_attempts(if retry_attempts < 0 {
                        3
                    } else {
                        retry_attempts.min(10) as u32
                    })
                    .with_max_output_tokens_i64(max_output_tokens)
                    .with_cost_rates(
                        prompt_cost_per_million_tokens,
                        completion_cost_per_million_tokens,
                    )
                    .with_cache_cost_rates(
                        cached_prompt_cost_per_million_tokens,
                        cache_write_cost_per_million_tokens,
                    )
                    .with_cost_rate_provenance(provenance)
                    .with_gateway_options(
                        extra_headers.as_ref(),
                        extra_body.as_ref(),
                        stream_options_include_usage,
                    )
                    .with_store(store)
                    .with_anthropic_prompt_caching(anthropic_prompt_caching),
            ),
        })
    }

    pub fn generate_json<'py>(
        &self,
        py: Python<'py>,
        messages_json: String,
        tools_json: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let model = self.inner.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let messages: Vec<CoreChatMessage> = serde_json::from_str(&messages_json)
                .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
            let tools: Vec<serde_json::Value> = serde_json::from_str(&tools_json)
                .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
            let response = model
                .generate_with_tools(&messages, &tools)
                .await
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            serde_json::to_string(&response)
                .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
        })
    }
}
