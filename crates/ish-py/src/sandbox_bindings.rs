use ish_core::sandbox::LocalSandbox as CoreLocalSandbox;
use ish_core::sandbox::ProcessLimits;
use pyo3::prelude::*;
use std::time::Duration;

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
