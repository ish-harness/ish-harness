use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use ish_core::sandbox::LocalSandbox as CoreLocalSandbox;
use ish_core::sandbox::ProcessLimits;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict};
use serde_json::{Map, Value};
use std::time::Duration;

fn wasi_request(
    module: &[u8],
    profile: Option<Value>,
    args: Option<Value>,
    env: Option<Value>,
    stdin: &[u8],
    fuel_limit: Option<u64>,
) -> Value {
    let mut request = Map::from_iter([(
        "module_b64".to_string(),
        Value::String(BASE64_STANDARD.encode(module)),
    )]);
    if let Some(args) = args {
        request.insert("args".into(), args);
    }
    if let Some(env) = env {
        request.insert("env".into(), env);
    }
    if !stdin.is_empty() {
        request.insert(
            "stdin_b64".into(),
            Value::String(BASE64_STANDARD.encode(stdin)),
        );
    }
    if let Some(fuel_limit) = fuel_limit {
        request.insert("fuel_limit".into(), Value::from(fuel_limit));
    }
    if let Some(profile) = profile {
        request.insert("profile".into(), profile);
    }
    Value::Object(request)
}

fn optional_python_json(value: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Value>> {
    Ok(value
        .filter(|value| !value.is_none())
        .map(pythonize::depythonize)
        .transpose()?)
}

#[pyfunction]
#[pyo3(signature = (module, *, profile=None, args=None, env=None, stdin=None, fuel_limit=None))]
pub fn run_wasi_module_py<'py>(
    py: Python<'py>,
    module: &Bound<'py, PyAny>,
    profile: Option<&Bound<'py, PyAny>>,
    args: Option<&Bound<'py, PyAny>>,
    env: Option<&Bound<'py, PyAny>>,
    stdin: Option<&Bound<'py, PyAny>>,
    fuel_limit: Option<u64>,
) -> PyResult<Bound<'py, PyAny>> {
    let module = module.extract::<Vec<u8>>()?;
    let stdin = stdin
        .map(|value| value.extract::<Vec<u8>>())
        .transpose()?
        .unwrap_or_default();
    let request = wasi_request(
        &module,
        optional_python_json(profile)?,
        optional_python_json(args)?,
        optional_python_json(env)?,
        &stdin,
        fuel_limit,
    );
    let request_json = serde_json::to_string(&request)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let response = ish_core::ffi::ish_invoke_json("sandbox.wasm.execute", &request_json);
    let mut envelope: Value = serde_json::from_str(&response)
        .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?;
    if envelope.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(pyo3::exceptions::PyValueError::new_err(
            envelope
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Rust WASI execution failed")
                .to_string(),
        ));
    }
    let data = envelope
        .get_mut("data")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            pyo3::exceptions::PyRuntimeError::new_err("Rust WASI response omitted data")
        })?;
    let stdout = decode_wasi_output(data, "stdout_b64")?;
    let stderr = decode_wasi_output(data, "stderr_b64")?;
    let result = PyDict::new(py);
    for (key, value) in data.iter() {
        let converted = pythonize::pythonize(py, value)?;
        result.set_item(key, converted)?;
    }
    result.set_item("stdout", PyBytes::new(py, &stdout))?;
    result.set_item("stderr", PyBytes::new(py, &stderr))?;
    Ok(result.into_any())
}

fn decode_wasi_output(data: &mut Map<String, Value>, key: &str) -> PyResult<Vec<u8>> {
    let encoded = data
        .remove(key)
        .and_then(|value| value.as_str().map(str::to_string))
        .ok_or_else(|| {
            pyo3::exceptions::PyRuntimeError::new_err(format!(
                "Rust WASI response contained invalid output encoding: missing {key}"
            ))
        })?;
    BASE64_STANDARD.decode(encoded).map_err(|error| {
        pyo3::exceptions::PyRuntimeError::new_err(format!(
            "Rust WASI response contained invalid output encoding: {error}"
        ))
    })
}

#[cfg(test)]
mod wasi_binding_tests {
    use super::wasi_request;
    use serde_json::json;

    #[test]
    fn wasi_request_omits_unset_options_and_empty_stdin() {
        assert_eq!(
            wasi_request(b"wasm", None, None, None, b"", None),
            json!({
                "module_b64": "d2FzbQ=="
            })
        );
    }

    #[test]
    fn wasi_request_preserves_explicit_empty_options() {
        assert_eq!(
            wasi_request(
                b"wasm",
                Some(json!({})),
                Some(json!([])),
                Some(json!({})),
                b"input",
                Some(0)
            ),
            json!({
                "module_b64": "d2FzbQ==",
                "stdin_b64": "aW5wdXQ=",
                "profile": {},
                "args": [],
                "env": {},
                "fuel_limit": 0
            })
        );
    }
}

// 12. NativeSandbox
#[pyclass(name = "NativeSandbox")]
#[derive(Clone)]
pub struct PySandbox {
    inner: CoreLocalSandbox,
}

#[pymethods]
impl PySandbox {
    #[new]
    pub fn new(root_dir: &str) -> Self {
        Self {
            inner: CoreLocalSandbox::new(root_dir),
        }
    }

    pub fn root_dir(&self) -> String {
        self.inner.root_dir.to_string_lossy().into_owned()
    }

    pub fn resolve(&self, rel: &str) -> PyResult<String> {
        self.inner
            .resolve(rel)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(pyo3::exceptions::PyPermissionError::new_err)
    }

    #[pyo3(signature = (path, offset=1, limit=2000))]
    pub fn read_file(&self, path: &str, offset: i64, limit: i64) -> PyResult<String> {
        let offset = usize::try_from(offset).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("offset must be a non-negative integer")
        })?;
        let limit = usize::try_from(limit).map_err(|_| {
            pyo3::exceptions::PyValueError::new_err("limit must be a non-negative integer")
        })?;
        self.inner
            .read_file(path, offset, limit)
            .map_err(pyo3::exceptions::PyPermissionError::new_err)
    }

    pub fn write_file(&self, path: &str, content: &str) -> PyResult<String> {
        self.inner
            .write_file(path, content)
            .map_err(pyo3::exceptions::PyPermissionError::new_err)
    }

    pub fn edit_file(&self, path: &str, target: &str, replacement: &str) -> PyResult<String> {
        self.inner
            .edit_file(path, target, replacement)
            .map_err(pyo3::exceptions::PyPermissionError::new_err)
    }

    #[pyo3(signature = (path, recursive=true))]
    pub fn delete(&self, path: &str, recursive: bool) -> PyResult<String> {
        self.inner
            .delete(path, recursive)
            .map_err(pyo3::exceptions::PyPermissionError::new_err)
    }

    #[pyo3(signature = (path="."))]
    pub fn ls(&self, path: &str) -> PyResult<String> {
        self.inner
            .ls(path)
            .map_err(pyo3::exceptions::PyPermissionError::new_err)
    }

    #[pyo3(signature = (pattern="*", path="."))]
    pub fn glob(&self, pattern: &str, path: &str) -> PyResult<String> {
        self.inner
            .glob(pattern, path)
            .map_err(pyo3::exceptions::PyPermissionError::new_err)
    }

    #[pyo3(signature = (query, path=".", case_sensitive=true))]
    pub fn grep(&self, query: &str, path: &str, case_sensitive: bool) -> PyResult<String> {
        self.inner
            .grep(query, path, case_sensitive)
            .map_err(pyo3::exceptions::PyPermissionError::new_err)
    }

    #[pyo3(signature = (command, timeout_ms=30000, cpu_time_seconds=None, memory_bytes=None, strict_cpu=false, strict_memory=false, process_sandbox=false, disable_cpu_limit=false, disable_memory_limit=false))]
    pub fn execute_process<'py>(
        &self,
        py: Python<'py>,
        command: &str,
        timeout_ms: u64,
        cpu_time_seconds: Option<u64>,
        memory_bytes: Option<u64>,
        strict_cpu: bool,
        strict_memory: bool,
        process_sandbox: bool,
        disable_cpu_limit: bool,
        disable_memory_limit: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let sandbox = self.inner.clone();
        let command = command.to_string();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let result = sandbox
                .execute_process_async(
                    command,
                    Duration::from_millis(timeout_ms),
                    if process_sandbox {
                        ProcessLimits::process_sandbox(
                            cpu_time_seconds,
                            memory_bytes,
                            strict_cpu,
                            strict_memory,
                            disable_cpu_limit,
                            disable_memory_limit,
                        )
                    } else {
                        ProcessLimits {
                            cpu_time_seconds,
                            memory_bytes,
                            strict_cpu,
                            strict_memory,
                        }
                    },
                )
                .await
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Ok((
                result.stdout,
                result.stderr,
                result.exit_code,
                result.timed_out,
            ))
        })
    }

    #[pyo3(signature = (command, timeout_ms=30000, cpu_time_seconds=None, memory_bytes=None, network=false, process_sandbox=false, disable_cpu_limit=false, disable_memory_limit=false))]
    pub fn execute_kernel_process<'py>(
        &self,
        py: Python<'py>,
        command: &str,
        timeout_ms: u64,
        cpu_time_seconds: Option<u64>,
        memory_bytes: Option<u64>,
        network: bool,
        process_sandbox: bool,
        disable_cpu_limit: bool,
        disable_memory_limit: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let sandbox = self.inner.clone();
        let command = command.to_string();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let result = tokio::task::spawn_blocking(move || {
                sandbox.execute_kernel_process(
                    &command,
                    Duration::from_millis(timeout_ms),
                    if process_sandbox {
                        ProcessLimits::process_sandbox(
                            cpu_time_seconds,
                            memory_bytes,
                            cpu_time_seconds.is_some(),
                            memory_bytes.is_some(),
                            disable_cpu_limit,
                            disable_memory_limit,
                        )
                    } else {
                        ProcessLimits {
                            cpu_time_seconds,
                            memory_bytes,
                            strict_cpu: cpu_time_seconds.is_some(),
                            strict_memory: memory_bytes.is_some(),
                        }
                    },
                    network,
                )
            })
            .await
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Ok((
                result.stdout,
                result.stderr,
                result.exit_code,
                result.timed_out,
                result.isolation_backend,
            ))
        })
    }

    pub fn kernel_isolation_backend(&self) -> Option<String> {
        self.inner.kernel_isolation_backend().map(str::to_string)
    }
}
