use ish_core::skills::{list_skill_subdir_files, read_skill_reference};
use pyo3::prelude::*;

type SkillPathResult = (Vec<String>, Vec<(String, String)>);

fn call_skill_operation(
    operation: &str,
    payload: serde_json::Value,
) -> PyResult<serde_json::Value> {
    let response = ish_core::ffi::ish_invoke_json(operation, &payload.to_string());
    let envelope: serde_json::Value = serde_json::from_str(&response)
        .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?;
    if envelope.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        return Err(pyo3::exceptions::PyValueError::new_err(
            envelope
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Rust skill catalog operation failed")
                .to_owned(),
        ));
    }
    Ok(envelope["data"].clone())
}

// 5. NativeSkillCatalog
#[pyclass(name = "NativeSkillCatalog")]
pub struct PySkillCatalog {
    handle: String,
}

#[pymethods]
impl PySkillCatalog {
    #[new]
    pub fn new() -> PyResult<Self> {
        let response = ish_core::ffi::ish_invoke_json("skills.create", "{}");
        let envelope: serde_json::Value = serde_json::from_str(&response)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?;
        if envelope.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                envelope
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("could not create Rust skill catalog")
                    .to_owned(),
            ));
        }
        Ok(Self {
            handle: envelope["data"]["handle"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        })
    }

    #[getter]
    pub fn handle(&self) -> &str {
        &self.handle
    }

    pub fn register(&self, name: &str, description: &str, content: &str) -> PyResult<()> {
        call_skill_operation(
            "skills.register",
            serde_json::json!({"handle":self.handle,"name":name,"description":description,"content":content}),
        )?;
        Ok(())
    }

    pub fn remove(&self, name: &str) -> PyResult<bool> {
        let result = call_skill_operation(
            "skills.remove",
            serde_json::json!({"handle":self.handle,"name":name}),
        )?;
        Ok(result["removed"].as_bool().unwrap_or(false))
    }

    pub fn add_search_path(&self, path: &str) -> PyResult<SkillPathResult> {
        let result = call_skill_operation(
            "skills.add_search_path",
            serde_json::json!({"handle":self.handle,"path":path}),
        )?;
        Ok((
            serde_json::from_value(result["loaded"].clone()).unwrap_or_default(),
            serde_json::from_value(result["diagnostics"].clone()).unwrap_or_default(),
        ))
    }

    pub fn get(&self, name: &str) -> Option<String> {
        call_skill_operation(
            "skills.get",
            serde_json::json!({"handle":self.handle,"name":name}),
        )
        .ok()?
        .get("content")?
        .as_str()
        .map(str::to_owned)
    }

    pub fn get_reference(&self, name: &str, relative_path: &str) -> PyResult<String> {
        call_skill_operation(
            "skills.get",
            serde_json::json!({"handle":self.handle,"name":name,"file_path":relative_path}),
        )?
        .get("content")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err(format!("Skill '{name}' not found")))
    }

    pub fn list(&self) -> PyResult<Vec<(String, String)>> {
        let result =
            call_skill_operation("skills.list", serde_json::json!({"handle":self.handle}))?;
        serde_json::from_value(result["skills"].clone())
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    #[pyo3(signature = (query, limit=10))]
    pub fn search(&self, query: &str, limit: usize) -> PyResult<Vec<String>> {
        let result = call_skill_operation(
            "skills.search",
            serde_json::json!({"handle":self.handle,"query":query,"limit":limit}),
        )?;
        serde_json::from_value(result["skills"].clone())
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    #[pyo3(signature = (max_items=40, catalog_format="standard"))]
    pub fn get_catalog_prompt(&self, max_items: usize, catalog_format: &str) -> PyResult<String> {
        call_skill_operation(
            "skills.prompt",
            serde_json::json!({"handle":self.handle,"max_items":max_items,"catalog_format":catalog_format}),
        )?
        .get("prompt")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| pyo3::exceptions::PyRuntimeError::new_err("Rust skill catalog did not return a prompt"))
    }

    #[pyo3(signature = (name, max_active=None))]
    pub fn activate(&self, name: &str, max_active: Option<usize>) -> PyResult<String> {
        let activation = call_skill_operation(
            "skills.activate",
            serde_json::json!({"handle":self.handle,"name":name,"max_active":max_active}),
        )?;
        serde_json::to_string(&activation)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn deactivate(&self, name: &str) -> PyResult<Vec<String>> {
        let result = call_skill_operation(
            "skills.deactivate",
            serde_json::json!({"handle":self.handle,"name":name}),
        )?;
        serde_json::from_value(result["active_skills"].clone())
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }

    pub fn active_skills(&self) -> PyResult<Vec<String>> {
        let result =
            call_skill_operation("skills.active", serde_json::json!({"handle":self.handle}))?;
        serde_json::from_value(result["active_skills"].clone())
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))
    }
}

impl Default for PySkillCatalog {
    fn default() -> Self {
        Self::new().expect("Rust skill catalog creation must succeed")
    }
}

impl Drop for PySkillCatalog {
    fn drop(&mut self) {
        let _ = ish_core::ffi::ish_invoke_json(
            "handle.close",
            &serde_json::json!({"handle":self.handle}).to_string(),
        );
    }
}

#[pyfunction]
pub fn list_skill_subdir_files_py(skill_dir: Option<&str>, subdir: &str) -> Vec<String> {
    skill_dir.map_or_else(Vec::new, |path| list_skill_subdir_files(path, subdir))
}

#[pyfunction]
pub fn read_skill_reference_py(
    skill_dir: &str,
    skill_name: &str,
    rel_path: &str,
) -> PyResult<String> {
    match read_skill_reference(skill_dir, skill_name, rel_path) {
        Ok(c) => Ok(c),
        Err((etype, msg)) => {
            if etype == "PermissionError" {
                Err(pyo3::exceptions::PyPermissionError::new_err(msg))
            } else {
                Err(pyo3::exceptions::PyFileNotFoundError::new_err(msg))
            }
        }
    }
}
