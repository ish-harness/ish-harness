use pyo3::prelude::*;

#[pyfunction]
#[pyo3(signature = (request_json, server_name, server_version, tools_json, instructions=None, resources_json=None, prompts_json=None, resource_templates_json=None))]
pub fn mcp_server_dispatch_py(
    request_json: &str,
    server_name: &str,
    server_version: &str,
    tools_json: &str,
    instructions: Option<&str>,
    resources_json: Option<&str>,
    prompts_json: Option<&str>,
    resource_templates_json: Option<&str>,
) -> PyResult<String> {
    let tools: Vec<serde_json::Value> = serde_json::from_str(tools_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let resources: Vec<serde_json::Value> = resources_json
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?
        .unwrap_or_default();
    let prompts: Vec<serde_json::Value> = prompts_json
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?
        .unwrap_or_default();
    let resource_templates: Vec<serde_json::Value> = resource_templates_json
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?
        .unwrap_or_default();
    let action = ish_core::mcp::server_dispatch_json_with_templates(
        request_json,
        server_name,
        server_version,
        &tools,
        &resources,
        &resource_templates,
        &prompts,
        instructions,
    );
    serde_json::to_string(&action)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
#[pyo3(signature = (id_json, result_json, kind, resource_uri=None, prompt_description=None, modern=false, cacheable=false, server_name="ish-mcp-server", server_version="0.1.0"))]
pub fn mcp_server_complete_result_py(
    id_json: &str,
    result_json: &str,
    kind: &str,
    resource_uri: Option<&str>,
    prompt_description: Option<&str>,
    modern: bool,
    cacheable: bool,
    server_name: &str,
    server_version: &str,
) -> PyResult<String> {
    let id: serde_json::Value = serde_json::from_str(id_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let result: serde_json::Value = serde_json::from_str(result_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let response = ish_core::mcp::complete_server_result(
        id,
        result,
        kind,
        resource_uri,
        prompt_description,
        modern,
        cacheable,
        server_name,
        server_version,
    )
    .map_err(pyo3::exceptions::PyValueError::new_err)?;
    serde_json::to_string(&response)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
#[pyo3(signature = (id_json, result_json, is_error, modern, server_name, server_version, output_schema_json=None))]
pub fn mcp_server_complete_tool_py(
    id_json: &str,
    result_json: &str,
    is_error: bool,
    modern: bool,
    server_name: &str,
    server_version: &str,
    output_schema_json: Option<&str>,
) -> PyResult<String> {
    let id: serde_json::Value = serde_json::from_str(id_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let result: serde_json::Value = serde_json::from_str(result_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let output_schema: Option<serde_json::Value> = output_schema_json
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let Some(mut result) = result.as_object().cloned() else {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "tool callback result must be a JSON object",
        ));
    };
    if is_error {
        result.insert("isError".into(), serde_json::Value::Bool(true));
    }
    let response = ish_core::mcp::complete_tool_call_with_schema(
        id,
        serde_json::Value::Object(result),
        output_schema.as_ref(),
        modern,
        server_name,
        server_version,
    );
    serde_json::to_string(&response)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn mcp_client_request_py(
    id: u64,
    method: &str,
    params_json: &str,
    protocol_version: &str,
    client_name: &str,
    client_version: &str,
) -> PyResult<String> {
    let params: serde_json::Value = serde_json::from_str(params_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let request = ish_core::mcp::client_request(
        serde_json::json!(id),
        method,
        params,
        protocol_version,
        client_name,
        client_version,
    );
    serde_json::to_string(&request)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn mcp_client_notification_py(method: &str, params_json: &str) -> PyResult<String> {
    let params: serde_json::Value = serde_json::from_str(params_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    serde_json::to_string(&ish_core::mcp::client_notification(method, params))
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
#[pyo3(signature = (response_json, expected_id_json=None))]
pub fn mcp_client_result_py(
    response_json: &str,
    expected_id_json: Option<&str>,
) -> PyResult<String> {
    let response: serde_json::Value = serde_json::from_str(response_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let expected_id = expected_id_json
        .map(serde_json::from_str::<serde_json::Value>)
        .transpose()
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let result = ish_core::mcp::client_result_for_id(&response, expected_id.as_ref())
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
    serde_json::to_string(&result)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn mcp_client_route_response_py(
    response_json: &str,
) -> PyResult<(String, Option<String>, Option<String>)> {
    let (id, result) = ish_core::mcp::client_route_response(response_json)
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
    let id_json = serde_json::to_string(&id)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    match result {
        Ok(result) => {
            let result_json = serde_json::to_string(&result)
                .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
            Ok((id_json, Some(result_json), None))
        }
        Err(error) => Ok((id_json, None, Some(error))),
    }
}

#[pyfunction]
pub fn mcp_client_tools_py(result_json: &str) -> PyResult<String> {
    let result: serde_json::Value = serde_json::from_str(result_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let tools =
        ish_core::mcp::client_tools(&result).map_err(pyo3::exceptions::PyValueError::new_err)?;
    serde_json::to_string(&tools)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn mcp_client_catalog_py(result_json: &str, kind: &str) -> PyResult<String> {
    let result: serde_json::Value = serde_json::from_str(result_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let items = ish_core::mcp::client_catalog(&result, kind)
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
    serde_json::to_string(&items)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pyfunction]
pub fn mcp_client_catalog_page_py(
    result_json: &str,
    kind: &str,
) -> PyResult<(String, Option<String>)> {
    let result: serde_json::Value = serde_json::from_str(result_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let (items, cursor) = ish_core::mcp::client_catalog_page(&result, kind)
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
    let items_json = serde_json::to_string(&items)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    Ok((items_json, cursor))
}

#[pyfunction]
#[pyo3(signature = (seen_cursors_json, pages_returned, next_cursor=None))]
pub fn mcp_client_catalog_continue_py(
    seen_cursors_json: &str,
    pages_returned: usize,
    next_cursor: Option<&str>,
) -> PyResult<bool> {
    let seen_cursors: Vec<String> = serde_json::from_str(seen_cursors_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    ish_core::mcp::client_catalog_continue(next_cursor, &seen_cursors, pages_returned)
        .map_err(pyo3::exceptions::PyRuntimeError::new_err)
}

#[pyfunction]
pub fn mcp_client_tool_text_py(result_json: &str) -> PyResult<String> {
    let result: serde_json::Value = serde_json::from_str(result_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    Ok(ish_core::mcp::client_tool_text(&result))
}

use ish_core::mcp::transports::NativeMcpClient;
use pyo3::types::PyDict;
use std::collections::HashMap;
use std::sync::Arc;

#[pyclass(name = "NativeMcpClient")]
pub struct PyNativeMcpClient {
    client: Arc<NativeMcpClient>,
}

#[pymethods]
impl PyNativeMcpClient {
    #[staticmethod]
    #[pyo3(signature = (command, cwd=None, env=None, timeout=30.0, client_name=None, client_version=None))]
    pub fn start_stdio<'py>(
        py: Python<'py>,
        command: Vec<String>,
        cwd: Option<String>,
        env: Option<HashMap<String, String>>,
        timeout: f64,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let client = NativeMcpClient::start_stdio_with_client_info(
                command,
                cwd,
                env,
                timeout,
                client_name,
                client_version,
            )
            .await
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Ok(PyNativeMcpClient {
                client: Arc::new(client),
            })
        })
    }

    #[staticmethod]
    #[pyo3(signature = (url, headers=None, timeout=30.0, client_name=None, client_version=None))]
    pub fn start_http<'py>(
        py: Python<'py>,
        url: String,
        headers: Option<HashMap<String, String>>,
        timeout: f64,
        client_name: Option<String>,
        client_version: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let client = NativeMcpClient::start_http_with_client_info(
                url,
                headers,
                timeout,
                client_name,
                client_version,
            )
            .await
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Ok(PyNativeMcpClient {
                client: Arc::new(client),
            })
        })
    }

    pub fn list_tools<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let client = self.client.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let tools = client
                .list_tools()
                .await
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Python::attach(|py| {
                pythonize::pythonize(py, &tools)
                    .map(|b| b.unbind())
                    .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
            })
        })
    }

    pub fn call_tool<'py>(
        &self,
        py: Python<'py>,
        name: String,
        arguments: Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let args_val: serde_json::Value = pythonize::depythonize(&arguments)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        let client = self.client.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let text = client
                .call_tool(&name, &args_val)
                .await
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Ok(text)
        })
    }

    pub fn list_resources<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let client = self.client.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let resources = client
                .list_resources()
                .await
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Python::attach(|py| {
                pythonize::pythonize(py, &resources)
                    .map(|b| b.unbind())
                    .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
            })
        })
    }

    pub fn read_resource<'py>(&self, py: Python<'py>, uri: String) -> PyResult<Bound<'py, PyAny>> {
        let client = self.client.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let res = client
                .read_resource(&uri)
                .await
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Python::attach(|py| {
                pythonize::pythonize(py, &res)
                    .map(|b| b.unbind())
                    .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
            })
        })
    }

    pub fn list_prompts<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let client = self.client.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let prompts = client
                .list_prompts()
                .await
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Python::attach(|py| {
                pythonize::pythonize(py, &prompts)
                    .map(|b| b.unbind())
                    .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
            })
        })
    }

    #[pyo3(signature = (name, arguments=None))]
    pub fn get_prompt<'py>(
        &self,
        py: Python<'py>,
        name: String,
        arguments: Option<Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let args_val: Option<serde_json::Value> = arguments
            .map(|a| pythonize::depythonize(&a))
            .transpose()
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        let client = self.client.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let prompt = client
                .get_prompt(&name, args_val.as_ref())
                .await
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Python::attach(|py| {
                pythonize::pythonize(py, &prompt)
                    .map(|b| b.unbind())
                    .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
            })
        })
    }

    #[pyo3(signature = (method, params=None))]
    pub fn request<'py>(
        &self,
        py: Python<'py>,
        method: String,
        params: Option<Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let params_val: serde_json::Value = params
            .map(|value| pythonize::depythonize(&value))
            .transpose()
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?
            .unwrap_or_else(|| serde_json::json!({}));
        let client = self.client.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let result = client
                .send_request(&method, &params_val)
                .await
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Python::attach(|py| {
                pythonize::pythonize(py, &result)
                    .map(|value| value.unbind())
                    .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
            })
        })
    }

    #[pyo3(signature = (method, params=None))]
    pub fn notify<'py>(
        &self,
        py: Python<'py>,
        method: String,
        params: Option<Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let params_val: serde_json::Value = params
            .map(|value| pythonize::depythonize(&value))
            .transpose()
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?
            .unwrap_or_else(|| serde_json::json!({}));
        let client = self.client.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            client
                .send_notification(&method, &params_val)
                .await
                .map_err(pyo3::exceptions::PyRuntimeError::new_err)?;
            Ok(())
        })
    }

    pub fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let client = self.client.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            client.close().await;
            Ok(())
        })
    }
}
