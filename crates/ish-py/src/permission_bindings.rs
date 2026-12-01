use ish_core::permissions::{
    check_network_domain, sanitize_data_plane, NativeDataPlanePolicy as CoreNativeDataPlanePolicy,
    PermissionRule as CorePermissionRule, PermissionsManager as CorePermissionsManager,
    RegisterAccessRule as CoreRegisterAccessRule, SecretMasker as CoreSecretMasker,
};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyModule, PyString, PyTuple};
use pythonize::pythonize;
use regex::Regex;
use std::sync::OnceLock;

use async_trait::async_trait;

/// Policy callback adapter for Python callbacks that may return an awaitable.
/// Rust owns policy invocation order; Python's event loop owns async callback work.
pub(crate) struct PyAsyncDataPlaneAccessControl {
    engine: Py<PyAny>,
    callback_loop: Option<(Py<PyAny>, u64)>,
    callback_context: Py<PyAny>,
}

impl PyAsyncDataPlaneAccessControl {
    pub(crate) fn new(py: Python<'_>, engine: Py<PyAny>) -> Self {
        let callback_loop = crate::capture_running_python_loop(py);
        let base_context = py
            .import("contextvars")
            .and_then(|contextvars| contextvars.call_method0("copy_context"))
            .expect("contextvars.Context is available in supported Python");
        let callback_context =
            crate::copy_python_callback_context(py, &base_context, callback_loop.as_ref())
                .expect("Python policy callback context can be copied");
        Self {
            engine,
            callback_loop,
            callback_context,
        }
    }

    fn evaluate(
        &self,
        request: serde_json::Value,
        action: ish_core::data_plane::PolicyCallbackAction,
    ) -> Result<ish_core::data_plane::PolicyCallbackDecision, String> {
        Python::attach(|py| {
            let request = pythonize(py, &request).map_err(|error| error.to_string())?;
            let context = self.callback_context.bind(py);
            let mut result = context
                .call_method1("run", (self.engine.bind(py), request))
                .map_err(|error| format!("Python policy callback failed: {error}"))?;

            if result.hasattr("__await__").unwrap_or(false) {
                result = if let Some((event_loop, loop_thread_id)) = &self.callback_loop {
                    let current_thread_id = py
                        .import("threading")
                        .and_then(|threading| threading.call_method0("get_ident"))
                        .and_then(|value| value.extract::<u64>())
                        .map_err(|error| error.to_string())?;
                    if current_thread_id == *loop_thread_id {
                        return Err("Cannot wait for an async Python policy callback on its event-loop thread; run the agent from a worker thread".into());
                    }
                    await_policy_result_on_loop(py, &result, event_loop.bind(py))?
                } else {
                    let bridge = policy_await_bridge(py)?;
                    let coroutine = bridge
                        .getattr("await_value")
                        .and_then(|factory| factory.call1((&result,)))
                        .map_err(|error| error.to_string())?;
                    py.import("asyncio")
                        .and_then(|asyncio| asyncio.call_method1("run", (coroutine,)))
                        .map_err(|error| format!("Python async policy callback failed: {error}"))?
                };
            }

            if result.hasattr("model_dump").unwrap_or(false) {
                result = result
                    .call_method0("model_dump")
                    .map_err(|error| error.to_string())?;
            }
            let encoded = py
                .import("json")
                .and_then(|module| module.getattr("dumps"))
                .and_then(|dumps| dumps.call1((result,)))
                .and_then(|encoded| encoded.extract::<String>())
                .map_err(|error| {
                    format!("Python policy result is not JSON serializable: {error}")
                })?;
            let callback_result: serde_json::Value =
                serde_json::from_str(&encoded).map_err(|error| error.to_string())?;
            ish_core::data_plane::normalize_policy_callback_result(action, &callback_result)
        })
    }
}

#[async_trait]
impl ish_core::permissions::AsyncDataPlaneAccessControl for PyAsyncDataPlaneAccessControl {
    async fn check_access(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload_length: usize,
    ) -> Result<bool, String> {
        let decision = self.evaluate(
            serde_json::json!({
                "action": "authorize",
                "calling_agent": calling_agent,
                "source_tool": source_tool,
                "target_tool": target_tool,
                "payload_length": payload_length,
            }),
            ish_core::data_plane::PolicyCallbackAction::Authorize,
        )?;
        Ok(decision.allowed)
    }

    async fn sanitize_payload(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload: &str,
    ) -> Result<Option<String>, String> {
        let decision = self.evaluate(
            serde_json::json!({
                "action": "sanitize",
                "calling_agent": calling_agent,
                "source_tool": source_tool,
                "target_tool": target_tool,
                "payload": payload,
            }),
            ish_core::data_plane::PolicyCallbackAction::Sanitize,
        )?;
        if !decision.allowed {
            return Err(decision
                .reason
                .unwrap_or_else(|| "Custom policy denied sanitization".into()));
        }
        Ok(decision.sanitized_payload)
    }
}

pub(crate) fn policy_await_bridge(py: Python<'_>) -> Result<Bound<'_, PyModule>, String> {
    PyModule::from_code(
        py,
        c"async def await_value(value):\n    return await value\n",
        c"<ish-policy-async-bridge>",
        c"_ish_policy_async_bridge",
    )
    .map_err(|error| error.to_string())
}

pub(crate) fn await_policy_result_on_loop<'py>(
    py: Python<'py>,
    awaitable: &Bound<'py, PyAny>,
    event_loop: &Bound<'py, PyAny>,
) -> Result<Bound<'py, PyAny>, String> {
    let bridge = policy_await_bridge(py)?;
    let coroutine = bridge
        .getattr("await_value")
        .and_then(|factory| factory.call1((awaitable,)))
        .map_err(|error| error.to_string())?;
    let asyncio = py.import("asyncio").map_err(|error| error.to_string())?;
    let future = asyncio
        .call_method1("run_coroutine_threadsafe", (coroutine.clone(), event_loop))
        .map_err(|error| {
            let _ = coroutine.call_method0("close");
            error.to_string()
        })?;
    loop {
        if crate::active_run_cancelled_on_current_thread() {
            let _ = future.call_method0("cancel");
            return Err("StreamCancelled: execution cancelled".into());
        }
        match future.call_method1("result", (0.1_f64,)) {
            Ok(result) => return Ok(result),
            Err(error) => {
                if future
                    .call_method0("done")
                    .and_then(|done| done.extract::<bool>())
                    .unwrap_or(false)
                {
                    return Err(format!("Python async policy callback failed: {error}"));
                }
                let running = event_loop
                    .call_method0("is_running")
                    .and_then(|value| value.extract::<bool>())
                    .unwrap_or(false);
                if !running {
                    let _ = future.call_method0("cancel");
                    return Err(
                        "Python policy callback event loop stopped before the callback completed"
                            .into(),
                    );
                }
            }
        }
    }
}

/// Python adapter for the shared Rust lifecycle observer. The callback runs
/// on Python's captured event loop when it returns an awaitable.
pub(crate) struct PyAsyncLifecycleObserver {
    callback: Py<PyAny>,
    callback_loop: Option<(Py<PyAny>, u64)>,
    callback_context: Py<PyAny>,
}

impl PyAsyncLifecycleObserver {
    pub(crate) fn new(py: Python<'_>, callback: Py<PyAny>) -> Self {
        let callback_loop = crate::capture_running_python_loop(py);
        let base_context = py
            .import("contextvars")
            .and_then(|contextvars| contextvars.call_method0("copy_context"))
            .expect("contextvars.Context is available in supported Python");
        let callback_context =
            crate::copy_python_callback_context(py, &base_context, callback_loop.as_ref())
                .expect("Python lifecycle callback context can be copied");
        Self {
            callback,
            callback_loop,
            callback_context,
        }
    }

    fn invoke(
        &self,
        request: serde_json::Value,
        wait_for_async: bool,
    ) -> Result<Option<serde_json::Value>, String> {
        Python::attach(|py| {
            let request = pythonize(py, &request).map_err(|error| error.to_string())?;
            let mut result = self
                .callback_context
                .bind(py)
                .call_method1("run", (self.callback.bind(py), request))
                .map_err(|error| format!("Python lifecycle callback failed: {error}"))?;
            if result.hasattr("__await__").unwrap_or(false) {
                if !wait_for_async {
                    if let Some((event_loop, _)) = &self.callback_loop {
                        let bridge = policy_await_bridge(py)?;
                        let coroutine = bridge
                            .getattr("await_value")
                            .and_then(|factory| factory.call1((&result,)))
                            .map_err(|error| error.to_string())?;
                        let asyncio = py.import("asyncio").map_err(|error| error.to_string())?;
                        self.callback_context
                            .bind(py)
                            .call_method1(
                                "run",
                                (
                                    asyncio
                                        .getattr("run_coroutine_threadsafe")
                                        .map_err(|e| e.to_string())?,
                                    coroutine,
                                    event_loop.bind(py),
                                ),
                            )
                            .map_err(|error| error.to_string())?;
                        return Ok(None);
                    }
                }
                result = if let Some((event_loop, loop_thread_id)) = &self.callback_loop {
                    let current_thread_id = py
                        .import("threading")
                        .and_then(|threading| threading.call_method0("get_ident"))
                        .and_then(|value| value.extract::<u64>())
                        .map_err(|error| error.to_string())?;
                    if current_thread_id == *loop_thread_id {
                        return Err("Cannot wait for an async Python lifecycle callback on its event-loop thread; run the agent from a worker thread".into());
                    }
                    await_policy_result_on_loop(py, &result, event_loop.bind(py))?
                } else {
                    let bridge = policy_await_bridge(py)?;
                    let coroutine = bridge
                        .getattr("await_value")
                        .and_then(|factory| factory.call1((&result,)))
                        .map_err(|error| error.to_string())?;
                    py.import("asyncio")
                        .and_then(|asyncio| asyncio.call_method1("run", (coroutine,)))
                        .map_err(|error| {
                            format!("Python async lifecycle callback failed: {error}")
                        })?
                };
            }
            if result.is_none() {
                return Ok(None);
            }
            if result.hasattr("model_dump").unwrap_or(false) {
                result = result
                    .call_method0("model_dump")
                    .map_err(|error| error.to_string())?;
            }
            let encoded = py
                .import("json")
                .and_then(|module| module.getattr("dumps"))
                .and_then(|dumps| dumps.call1((result,)))
                .and_then(|encoded| encoded.extract::<String>())
                .map_err(|error| {
                    format!("Python lifecycle context is not JSON serializable: {error}")
                })?;
            serde_json::from_str(&encoded)
                .map(Some)
                .map_err(|error| format!("Invalid Python lifecycle context: {error}"))
        })
    }
}

#[async_trait]
impl ish_core::interceptors::LifecycleObserver for PyAsyncLifecycleObserver {
    async fn dispatch(
        &self,
        event: ish_core::interceptors::LifecycleEvent,
        context: &mut ish_core::interceptors::LifecycleContext,
        chunk: Option<&str>,
    ) -> Result<(), String> {
        let request =
            serde_json::json!({"event": event.as_str(), "context": context, "chunk": chunk});
        if let Some(replacement) = self.invoke(request, true)? {
            *context = serde_json::from_value(replacement)
                .map_err(|error| format!("Invalid Python lifecycle context: {error}"))?;
        }
        Ok(())
    }

    fn dispatch_chunk(
        &self,
        context: &ish_core::interceptors::LifecycleContext,
        chunk: &str,
    ) -> Result<(), String> {
        let request =
            serde_json::json!({"event": "model_chunk", "context": context, "chunk": chunk});
        let _ = self.invoke(request, false)?;
        Ok(())
    }
}

pub(crate) fn extract_secret_paths(value: &Bound<'_, PyAny>) -> Vec<String> {
    value
        .extract::<Vec<String>>()
        .or_else(|_| value.extract::<String>().map(|path| vec![path]))
        .unwrap_or_default()
}

// NativePermissionsManager & security helpers
#[pyclass(name = "NativePermissionsManager")]
#[derive(Clone)]
pub struct PyPermissionsManager {
    inner: CorePermissionsManager,
}

#[pymethods]
impl PyPermissionsManager {
    #[new]
    pub fn new(rules: Vec<(Vec<String>, Vec<String>, String)>, default_mode: &str) -> Self {
        let core_rules = rules
            .into_iter()
            .map(|(paths, operations, mode)| CorePermissionRule {
                paths,
                operations,
                mode,
            })
            .collect();
        Self {
            inner: CorePermissionsManager::new(core_rules, default_mode),
        }
    }

    pub fn check(&self, operation: &str, target_path: &str) -> bool {
        self.inner.check(operation, target_path)
    }

    pub fn explain(&self, operation: &str, target_path: &str) -> PyResult<String> {
        serde_json::to_string(&self.inner.explain(operation, target_path))
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn check_file_tool(&self, tool_name: &str, target_path: &str) -> Option<bool> {
        self.inner.check_file_tool(tool_name, target_path)
    }

    pub fn explain_file_tool(
        &self,
        tool_name: &str,
        target_path: &str,
    ) -> PyResult<Option<String>> {
        self.inner
            .explain_file_tool(tool_name, target_path)
            .map(|decision| serde_json::to_string(&decision))
            .transpose()
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }
}

#[pyclass(name = "NativeDataPlanePolicy")]
#[derive(Clone)]
pub struct PyNativeDataPlanePolicy {
    pub inner: CoreNativeDataPlanePolicy,
}

#[pymethods]
impl PyNativeDataPlanePolicy {
    #[new]
    #[pyo3(signature = (rules, default_mode=None, mask_secrets=false, mask_pii=false, custom_patterns=None))]
    pub fn new(
        rules: &Bound<'_, PyList>,
        default_mode: Option<&str>,
        mask_secrets: bool,
        mask_pii: bool,
        custom_patterns: Option<Vec<(String, String)>>,
    ) -> PyResult<Self> {
        let mut core_rules = Vec::new();
        for item in rules.iter() {
            if let Ok(tup4) = item.extract::<(String, String, Option<String>, String)>() {
                core_rules.push(CoreRegisterAccessRule {
                    agent_pattern: tup4.0,
                    source_tool_pattern: tup4.1,
                    target_tool_pattern: tup4.2,
                    mode: tup4.3,
                });
            } else if let Ok(tup4_str) = item.extract::<(String, String, String, String)>() {
                core_rules.push(CoreRegisterAccessRule {
                    agent_pattern: tup4_str.0,
                    source_tool_pattern: tup4_str.1,
                    target_tool_pattern: Some(tup4_str.2),
                    mode: tup4_str.3,
                });
            } else if let Ok(tup3) = item.extract::<(String, String, String)>() {
                core_rules.push(CoreRegisterAccessRule {
                    agent_pattern: tup3.0,
                    source_tool_pattern: tup3.1,
                    target_tool_pattern: None,
                    mode: tup3.2,
                });
            }
        }
        Ok(Self {
            inner: CoreNativeDataPlanePolicy::with_sanitization(
                core_rules,
                default_mode.unwrap_or("allow"),
                mask_secrets,
                mask_pii,
                custom_patterns.unwrap_or_default(),
            ),
        })
    }

    pub fn sanitize(&self, payload: &str) -> String {
        self.inner.sanitize(payload)
    }

    #[getter]
    pub fn mask_secrets(&self) -> bool {
        self.inner.mask_secrets
    }

    #[getter]
    pub fn mask_pii(&self) -> bool {
        self.inner.mask_pii
    }

    pub fn check_access_with_target(
        &self,
        calling_agent: &str,
        target_tool: &str,
        source_tool: &str,
    ) -> bool {
        self.inner
            .check_access_with_target(calling_agent, target_tool, source_tool)
    }

    pub fn check_access(&self, calling_agent: &str, source_tool: &str) -> bool {
        self.inner.check_access(calling_agent, source_tool)
    }
}

#[pyclass(name = "NativeSecretMasker")]
#[derive(Clone)]
pub struct PySecretMasker {
    pub inner: CoreSecretMasker,
}

#[pymethods]
impl PySecretMasker {
    #[new]
    #[pyo3(signature = (known_secrets=None, session_id=None, tenant_id=None, default_ttl_secs=3600.0))]
    pub fn new(
        known_secrets: Option<Vec<String>>,
        session_id: Option<String>,
        tenant_id: Option<String>,
        default_ttl_secs: f64,
    ) -> Self {
        let mut masker = CoreSecretMasker::new(known_secrets.unwrap_or_default());
        if let Some(sid) = session_id {
            masker.session_id = sid;
        }
        if let Some(tid) = tenant_id {
            masker.tenant_id = tid;
        }
        masker.default_ttl_secs = default_ttl_secs;
        Self { inner: masker }
    }

    #[getter]
    pub fn session_id(&self) -> String {
        self.inner.session_id.clone()
    }

    #[getter]
    pub fn tenant_id(&self) -> String {
        self.inner.tenant_id.clone()
    }

    #[getter]
    pub fn default_ttl_secs(&self) -> f64 {
        self.inner.default_ttl_secs
    }

    pub fn has_token(&self, token: &str) -> bool {
        self.inner.has_token(token)
    }

    pub fn is_valid_token(&self, token: &str) -> bool {
        self.inner.is_valid_token(token)
    }

    pub fn revoke_token(&self, token: &str) -> bool {
        self.inner.revoke_token(token)
    }

    #[pyo3(signature = (secret, provenance="system"))]
    pub fn register(&self, secret: &str, provenance: &str) -> String {
        self.inner.register_with_provenance(secret, provenance)
    }

    #[pyo3(signature = (secret, provenance="system", calling_principal="*", allowed_targets=None, allowed_argument_paths=None, ttl_secs=None))]
    pub fn register_capability(
        &self,
        secret: &str,
        provenance: &str,
        calling_principal: &str,
        allowed_targets: Option<Vec<String>>,
        allowed_argument_paths: Option<Vec<String>>,
        ttl_secs: Option<f64>,
    ) -> String {
        self.inner.register_capability(
            secret,
            provenance,
            calling_principal,
            allowed_targets.unwrap_or_else(|| vec!["*".to_string()]),
            allowed_argument_paths.unwrap_or_else(|| vec!["*".to_string()]),
            ttl_secs,
        )
    }

    #[pyo3(signature = (token, principal="agent", target_tool="*", argument_path="*", policy=None))]
    pub fn resolve_secret_reference(
        &self,
        token: &str,
        principal: &str,
        target_tool: &str,
        argument_path: &str,
        policy: Option<&PyNativeDataPlanePolicy>,
    ) -> PyResult<String> {
        let sref = ish_core::permissions::SecretRef(token.to_string());
        let princ = ish_core::permissions::Principal(principal.to_string());
        let tool = ish_core::permissions::CanonicalToolId(target_tool.to_string());
        let path = ish_core::permissions::ArgumentPath(argument_path.to_string());
        let core_pol = policy.map(|p| &p.inner);

        match self
            .inner
            .resolve_secret_reference(&sref, &princ, &tool, &path, core_pol)
        {
            Ok(sec) => Ok(sec.0),
            Err(ish_core::permissions::SecurityPolicyError::SanitizationOverride(redacted)) => {
                Ok(redacted)
            }
            Err(err) => Err(pyo3::exceptions::PyPermissionError::new_err(
                err.to_string(),
            )),
        }
    }

    #[pyo3(signature = (text, provenance="unknown"))]
    pub fn mask(&self, text: &str, provenance: &str) -> String {
        self.inner.mask_with_provenance(text, provenance)
    }

    pub fn unmask_str(&self, text: &str) -> String {
        self.inner.unmask_str(text)
    }

    #[pyo3(signature = (text, calling_agent="agent", target_tool="*", policy=None))]
    pub fn unmask_str_with_policy(
        &self,
        text: &str,
        calling_agent: &str,
        target_tool: &str,
        policy: Option<&PyNativeDataPlanePolicy>,
    ) -> String {
        self.inner.unmask_str_with_policy(
            text,
            calling_agent,
            target_tool,
            policy.map(|p| &p.inner),
        )
    }

    #[pyo3(signature = (val, calling_agent="agent", target_tool="*", policy=None, py_policy=None, opaque_ids=None, argument_path="", tool_backend=None, fail_closed=false, skip_plain_policy_sanitization=false))]
    pub fn unmask_nested<'py>(
        &self,
        py: Python<'py>,
        val: &Bound<'py, PyAny>,
        calling_agent: &str,
        target_tool: &str,
        policy: Option<&PyNativeDataPlanePolicy>,
        py_policy: Option<&Bound<'py, PyAny>>,
        opaque_ids: Option<&Bound<'py, PyAny>>,
        argument_path: &str,
        tool_backend: Option<&Bound<'py, PyAny>>,
        fail_closed: bool,
        skip_plain_policy_sanitization: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        unmask_nested_native_value(
            py,
            val,
            &self.inner,
            calling_agent,
            target_tool,
            policy.map(|p| &p.inner),
            py_policy,
            opaque_ids,
            argument_path.to_string(),
            tool_backend,
            fail_closed,
            skip_plain_policy_sanitization,
        )
    }
}

fn unmask_nested_native_value<'py>(
    py: Python<'py>,
    value: &Bound<'py, PyAny>,
    masker: &CoreSecretMasker,
    calling_agent: &str,
    target_tool: &str,
    policy: Option<&CoreNativeDataPlanePolicy>,
    py_policy: Option<&Bound<'py, PyAny>>,
    opaque_ids: Option<&Bound<'py, PyAny>>,
    argument_path: String,
    tool_backend: Option<&Bound<'py, PyAny>>,
    fail_closed: bool,
    skip_plain_policy_sanitization: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let sanitize_str = |s: &str| -> PyResult<String> {
        if let Some(p) = py_policy {
            let has_engine = p
                .getattr("policy_engine")
                .map(|e| !e.is_none())
                .unwrap_or(false);
            if has_engine && p.hasattr("sanitize")? {
                let kwargs = PyDict::new(py);
                kwargs.set_item("calling_agent", calling_agent)?;
                kwargs.set_item("target_tool", target_tool)?;
                let sanitized = p.call_method("sanitize", (s,), Some(&kwargs))?;
                return sanitized.extract::<String>();
            }
        }
        if let Some(pol) = policy {
            if pol.mask_secrets || pol.mask_pii {
                return Ok(pol.sanitize(s));
            }
        }
        Ok(s.to_string())
    };

    let is_identity_sensitive = value.is_instance_of::<PyDict>()
        || value.is_instance_of::<PyList>()
        || !(value.is_instance_of::<PyString>()
            || value.is_instance_of::<pyo3::types::PyInt>()
            || value.is_instance_of::<pyo3::types::PyFloat>()
            || value.is_instance_of::<pyo3::types::PyBool>()
            || value.is_instance_of::<pyo3::types::PyBytes>()
            || value.is_none());
    if is_identity_sensitive {
        if let Some(ids) = opaque_ids {
            let object_id = value.as_ptr() as usize;
            if ids
                .call_method1("__contains__", (object_id,))?
                .is_truthy()?
            {
                return Ok(value.clone());
            }
        }
    }

    if let Ok(text) = value.extract::<String>() {
        if !text.contains("[SECRET:") {
            if skip_plain_policy_sanitization {
                return Ok(value.clone());
            }
            let sanitized = sanitize_str(&text)?;
            if sanitized != text {
                return Ok(sanitized.into_pyobject(py)?.into_any());
            }
            return Ok(value.clone());
        }

        if tool_backend.is_none() && !fail_closed {
            let mut res = masker.unmask_str_with_policy(&text, calling_agent, target_tool, policy);
            res = sanitize_str(&res)?;
            return Ok(res.into_pyobject(py)?.into_any());
        }

        static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
        let re = TOKEN_RE.get_or_init(|| Regex::new(r"\[SECRET:[a-zA-Z0-9_-]+\]").unwrap());

        let mut res = text.clone();
        for mat in re.find_iter(&text) {
            let tok = mat.as_str();
            if !masker.has_token(tok) {
                return Err(pyo3::exceptions::PyPermissionError::new_err(format!(
                    "SecurityPolicyError: Forged or unissued secret reference '{tok}' rejected by anti-injection gate"
                )));
            }
            if let Some(backend) = tool_backend {
                if backend.hasattr("accepts_secret_at_path")? {
                    let accepts = backend
                        .call_method1("accepts_secret_at_path", (&argument_path,))?
                        .is_truthy()?;
                    if !accepts {
                        return Err(pyo3::exceptions::PyPermissionError::new_err(format!(
                            "SecurityPolicyError: Tool '{target_tool}' parameter '{argument_path}' is missing 'x-ish-secret-input' annotation"
                        )));
                    }
                }
            }
            let sref = ish_core::permissions::SecretRef(tok.to_string());
            let princ = ish_core::permissions::Principal(calling_agent.to_string());
            let tool = ish_core::permissions::CanonicalToolId(target_tool.to_string());
            let arg_p = if argument_path.is_empty() {
                "*"
            } else {
                &argument_path
            };
            let path = ish_core::permissions::ArgumentPath(arg_p.to_string());
            match masker.resolve_secret_reference(&sref, &princ, &tool, &path, policy) {
                Ok(resolved) => {
                    res = res.replace(tok, &resolved.0);
                }
                Err(ish_core::permissions::SecurityPolicyError::SanitizationOverride(redacted)) => {
                    res = res.replace(tok, &redacted);
                }
                Err(err) => {
                    return Err(pyo3::exceptions::PyPermissionError::new_err(format!(
                        "SecurityPolicyError: {err}"
                    )));
                }
            }
        }
        res = sanitize_str(&res)?;
        return Ok(res.into_pyobject(py)?.into_any());
    }

    if let Ok(dict) = value.cast::<PyDict>() {
        let result = PyDict::new(py);
        for (key, item) in dict.iter() {
            let key_str = key.str()?.to_str()?.to_string();
            let child_arg_path = if argument_path.is_empty() {
                key_str
            } else {
                format!("{argument_path}.{key_str}")
            };
            let unmasked = unmask_nested_native_value(
                py,
                &item,
                masker,
                calling_agent,
                target_tool,
                policy,
                py_policy,
                opaque_ids,
                child_arg_path,
                tool_backend,
                fail_closed,
                skip_plain_policy_sanitization,
            )?;
            result.set_item(key, unmasked)?;
        }
        return Ok(result.into_any());
    }

    if let Ok(list) = value.cast::<PyList>() {
        let result = PyList::empty(py);
        for (index, item) in list.iter().enumerate() {
            let child_arg_path = format!("{argument_path}[{index}]");
            let unmasked = unmask_nested_native_value(
                py,
                &item,
                masker,
                calling_agent,
                target_tool,
                policy,
                py_policy,
                opaque_ids,
                child_arg_path,
                tool_backend,
                fail_closed,
                skip_plain_policy_sanitization,
            )?;
            result.append(unmasked)?;
        }
        return Ok(result.into_any());
    }

    Ok(value.clone())
}

#[pyfunction]
pub fn sanitize_data_plane_py(
    payload: &str,
    mask_secrets: bool,
    mask_pii: bool,
    custom_patterns: Vec<(String, String)>,
) -> String {
    sanitize_data_plane(payload, mask_secrets, mask_pii, &custom_patterns)
}

fn sanitize_nested_native_value<'py>(
    py: Python<'py>,
    value: &Bound<'py, PyAny>,
    policy: &PyNativeDataPlanePolicy,
    opaque_paths: &Bound<'py, PyAny>,
    opaque_ids: &Bound<'py, PyAny>,
    path: Vec<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let path_tuple = PyTuple::new(py, path.iter().cloned())?;
    if opaque_paths
        .call_method1("__contains__", (&path_tuple,))?
        .is_truthy()?
    {
        return Ok(value.clone());
    }
    let is_identity_sensitive = value.is_instance_of::<PyDict>()
        || value.is_instance_of::<PyList>()
        || !(value.is_instance_of::<PyString>()
            || value.is_instance_of::<pyo3::types::PyInt>()
            || value.is_instance_of::<pyo3::types::PyFloat>()
            || value.is_instance_of::<pyo3::types::PyBool>()
            || value.is_instance_of::<pyo3::types::PyBytes>()
            || value.is_none());
    if is_identity_sensitive {
        let object_id = value.as_ptr() as usize;
        if opaque_ids
            .call_method1("__contains__", (object_id,))?
            .is_truthy()?
        {
            return Ok(value.clone());
        }
    }
    let is_container_or_string = value.is_instance_of::<PyDict>()
        || value.is_instance_of::<PyList>()
        || value.is_instance_of::<PyString>();
    if !is_container_or_string {
        return Ok(value.clone());
    }
    if let Ok(text) = value.extract::<String>() {
        return Ok(policy.inner.sanitize(&text).into_pyobject(py)?.into_any());
    }
    if let Ok(dict) = value.cast::<PyDict>() {
        let result = PyDict::new(py);
        for (key, item) in dict.iter() {
            let mut child_path = path.clone();
            child_path.push(key.clone());
            let sanitized = sanitize_nested_native_value(
                py,
                &item,
                policy,
                opaque_paths,
                opaque_ids,
                child_path,
            )?;
            result.set_item(key, sanitized)?;
        }
        return Ok(result.into_any());
    }
    if let Ok(list) = value.cast::<PyList>() {
        let result = PyList::empty(py);
        for (index, item) in list.iter().enumerate() {
            let mut child_path = path.clone();
            child_path.push(index.into_pyobject(py)?.into_any());
            result.append(sanitize_nested_native_value(
                py,
                &item,
                policy,
                opaque_paths,
                opaque_ids,
                child_path,
            )?)?;
        }
        return Ok(result.into_any());
    }
    Ok(value.clone())
}

#[pyfunction]
pub fn sanitize_nested_data_plane_py(
    py: Python<'_>,
    value: &Bound<'_, PyAny>,
    policy: &PyNativeDataPlanePolicy,
    opaque_paths: &Bound<'_, PyAny>,
    opaque_ids: &Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    Ok(
        sanitize_nested_native_value(py, value, policy, opaque_paths, opaque_ids, Vec::new())?
            .unbind(),
    )
}

fn find_forged_secret_path<'py>(
    value: &Bound<'py, PyAny>,
    opaque_paths: &Bound<'py, PyAny>,
    opaque_ids: &Bound<'py, PyAny>,
    path: Vec<Bound<'py, PyAny>>,
    display_path: String,
) -> PyResult<Option<String>> {
    let py = value.py();
    let path_tuple = PyTuple::new(py, path.iter().cloned())?;
    if opaque_paths
        .call_method1("__contains__", (&path_tuple,))?
        .is_truthy()?
    {
        return Ok(None);
    }
    let is_identity_sensitive = value.is_instance_of::<PyDict>()
        || value.is_instance_of::<PyList>()
        || !(value.is_instance_of::<PyString>()
            || value.is_instance_of::<pyo3::types::PyInt>()
            || value.is_instance_of::<pyo3::types::PyFloat>()
            || value.is_instance_of::<pyo3::types::PyBool>()
            || value.is_instance_of::<pyo3::types::PyBytes>()
            || value.is_none());
    if is_identity_sensitive
        && opaque_ids
            .call_method1("__contains__", (value.as_ptr() as usize,))?
            .is_truthy()?
    {
        return Ok(None);
    }
    if let Ok(text) = value.extract::<String>() {
        return Ok(text.contains("[SECRET:").then_some(display_path));
    }
    if let Ok(dict) = value.cast::<PyDict>() {
        for (key, child) in dict.iter() {
            let key_text = key.str()?.to_str()?.to_owned();
            let child_display_path = if display_path.is_empty() {
                key_text
            } else {
                format!("{display_path}.{key_text}")
            };
            let mut child_path = path.clone();
            child_path.push(key);
            if let Some(found) = find_forged_secret_path(
                &child,
                opaque_paths,
                opaque_ids,
                child_path,
                child_display_path,
            )? {
                return Ok(Some(found));
            }
        }
    } else if let Ok(list) = value.cast::<PyList>() {
        for (index, child) in list.iter().enumerate() {
            let mut child_path = path.clone();
            child_path.push(index.into_pyobject(py)?.into_any());
            if let Some(found) = find_forged_secret_path(
                &child,
                opaque_paths,
                opaque_ids,
                child_path,
                format!("{display_path}[{index}]"),
            )? {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

#[pyfunction]
pub fn find_forged_secret_path_py(
    value: &Bound<'_, PyAny>,
    opaque_paths: &Bound<'_, PyAny>,
    opaque_ids: &Bound<'_, PyAny>,
) -> PyResult<Option<String>> {
    find_forged_secret_path(value, opaque_paths, opaque_ids, Vec::new(), String::new())
}

#[pyfunction]
pub fn check_network_domain_py(
    host_or_url: &str,
    allowed_domains: Vec<String>,
    default_allow: bool,
) -> bool {
    check_network_domain(host_or_url, &allowed_domains, default_allow)
}
