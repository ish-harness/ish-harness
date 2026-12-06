use ish_core::context::ContextStore as CoreContextStore;
use ish_core::persistence::SqliteWalLogger;
use ish_core::types::ChatMessage as CoreChatMessage;
use pyo3::prelude::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn nonnegative_usize(value: i64, name: &str) -> PyResult<usize> {
    usize::try_from(value).map_err(|_| {
        pyo3::exceptions::PyValueError::new_err(format!("{name} must be a non-negative integer"))
    })
}

#[pyclass(name = "NativeContextStore")]
pub struct PyContextStore {
    pub(crate) inner: CoreContextStore,
    persistence: Option<SqliteWalLogger>,
    namespace: Option<String>,
    handle: Option<String>,
}

impl PyContextStore {
    fn persisted_key(namespace: &str, key: &str) -> String {
        format!(
            "{}:{}",
            hex::encode(namespace.as_bytes()),
            hex::encode(key.as_bytes())
        )
    }

    fn persist(&self) -> PyResult<()> {
        let (Some(persistence), Some(namespace)) = (&self.persistence, &self.namespace) else {
            return Ok(());
        };
        let entries = self.inner.export_entries();
        let mut desired = std::collections::HashSet::new();
        let current = entries;
        for entry in current.iter().cloned() {
            let key = Self::persisted_key(namespace, &entry.key);
            desired.insert(key.clone());
            let record = json!({"namespace":namespace,"key":entry.key,"revision":entry.revision,"entry":entry});
            persistence
                .put_app_record("context_entries", &key, &record)
                .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?;
        }
        let mut filters = BTreeMap::new();
        filters.insert("namespace".to_string(), Value::String(namespace.clone()));
        for record in persistence
            .query_app_records("context_entries", &filters)
            .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?
        {
            if let Some(key) = record.get("key").and_then(Value::as_str) {
                let record_key = Self::persisted_key(namespace, key);
                if !desired.contains(&record_key) {
                    persistence
                        .delete_app_record("context_entries", &record_key)
                        .map_err(|error| {
                            pyo3::exceptions::PyRuntimeError::new_err(error.to_string())
                        })?;
                }
            }
        }
        Ok(())
    }
}

#[pyfunction]
#[pyo3(signature = (messages_json, max_messages=40, keep_first=2, keep_last=20))]
pub fn compact_context_messages_py(
    messages_json: &str,
    max_messages: usize,
    keep_first: usize,
    keep_last: usize,
) -> PyResult<String> {
    let messages: Vec<CoreChatMessage> = serde_json::from_str(messages_json)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
    let compacted =
        ish_core::context::compact_messages(messages, max_messages, keep_first, keep_last);
    serde_json::to_string(&compacted)
        .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
}

#[pymethods]
impl PyContextStore {
    #[new]
    #[pyo3(signature = (persistence_handle=None, namespace=None, context_handle=None))]
    pub fn new(
        persistence_handle: Option<&str>,
        namespace: Option<&str>,
        context_handle: Option<&str>,
    ) -> PyResult<Self> {
        if let Some(handle) = context_handle.filter(|handle| !handle.is_empty()) {
            let registry = ish_core::ffi::global_registry();
            let inner = registry
                .contexts
                .get(handle)
                .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("Invalid context handle"))?
                .clone();
            let binding = registry
                .context_persistence
                .get(handle)
                .map(|binding| binding.value().clone());
            return Ok(Self {
                inner,
                persistence: binding.as_ref().map(|binding| binding.persistence.clone()),
                namespace: binding.map(|binding| binding.namespace),
                handle: Some(handle.to_string()),
            });
        }
        let (persistence, namespace) = match (persistence_handle, namespace) {
            (None, None) => (None, None),
            (Some(handle), Some(namespace))
                if !handle.is_empty() && !namespace.trim().is_empty() =>
            {
                let logger = ish_core::ffi::global_registry()
                    .persistence
                    .get(handle)
                    .ok_or_else(|| {
                        pyo3::exceptions::PyValueError::new_err("Invalid persistence handle")
                    })?
                    .clone();
                (Some(logger), Some(namespace.to_string()))
            }
            (Some(_), Some(_)) => {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "persistence_handle and namespace must not be empty",
                ));
            }
            _ => {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "persistence_handle and namespace must be provided together",
                ));
            }
        };
        let inner = CoreContextStore::new();
        if let (Some(logger), Some(namespace)) = (&persistence, &namespace) {
            let mut filters = BTreeMap::new();
            filters.insert("namespace".to_string(), Value::String(namespace.clone()));
            let records = logger
                .query_app_records("context_entries", &filters)
                .map_err(|error| pyo3::exceptions::PyRuntimeError::new_err(error.to_string()))?;
            let entries = records
                .into_iter()
                .filter_map(|record| record.get("entry").cloned())
                .map(serde_json::from_value)
                .collect::<Result<Vec<ish_core::ContextEntry>, _>>()
                .map_err(|error| {
                    pyo3::exceptions::PyRuntimeError::new_err(format!(
                        "Invalid persisted context entry: {error}"
                    ))
                })?;
            inner.import_entries(entries);
        }
        Ok(Self {
            inner,
            persistence,
            namespace,
            handle: None,
        })
    }

    #[getter]
    pub fn handle(&self) -> Option<String> {
        self.handle.clone()
    }

    pub fn blackboard_tool_schema_json(&self) -> PyResult<String> {
        serde_json::to_string(&CoreContextStore::blackboard_tool_schema())
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn blackboard_tool_description(&self) -> &'static str {
        CoreContextStore::blackboard_tool_description()
    }

    pub fn agent_tool_specs_json(&self, include_artifact_tools: bool) -> PyResult<String> {
        serde_json::to_string(&CoreContextStore::agent_tool_specs(include_artifact_tools))
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn blackboard_action_json(&self, args_json: &str, agent_name: &str) -> PyResult<String> {
        let args: serde_json::Value = serde_json::from_str(args_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let result = self.inner.blackboard_action(&args, agent_name);
        self.persist()?;
        Ok(result)
    }

    pub fn context_tool_action_json(
        &self,
        tool: &str,
        args_json: &str,
        agent_name: &str,
    ) -> PyResult<String> {
        let args: serde_json::Value = serde_json::from_str(args_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let result = self.inner.context_tool_action(tool, &args, agent_name);
        self.persist()?;
        Ok(result)
    }

    #[pyo3(signature = (key, value_json, author="system", description="", timestamp=None, expected_rev=None))]
    pub fn set(
        &self,
        key: &str,
        value_json: &str,
        author: &str,
        description: &str,
        timestamp: Option<f64>,
        expected_rev: Option<u64>,
    ) -> PyResult<u64> {
        let value = serde_json::from_str(value_json)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        let revision = self
            .inner
            .set_with_occ(key, value, author, description, timestamp, expected_rev)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        self.persist()?;
        Ok(revision)
    }

    #[pyo3(signature = (key, content, author="system", expected_rev=None))]
    pub fn append(
        &self,
        key: &str,
        content: &str,
        author: &str,
        expected_rev: Option<u64>,
    ) -> PyResult<u64> {
        let revision = self
            .inner
            .append(key, content, author, expected_rev)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        self.persist()?;
        Ok(revision)
    }

    #[pyo3(signature = (key, start_line, end_line, replacement, author="system", expected_rev=None))]
    pub fn replace_lines(
        &self,
        key: &str,
        start_line: usize,
        end_line: usize,
        replacement: &str,
        author: &str,
        expected_rev: Option<u64>,
    ) -> PyResult<u64> {
        let revision = self
            .inner
            .replace_lines(key, start_line, end_line, replacement, author, expected_rev)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        self.persist()?;
        Ok(revision)
    }

    #[pyo3(signature = (key, start_line=1, end_line=None))]
    pub fn read_formatted_slice(
        &self,
        key: &str,
        start_line: usize,
        end_line: Option<usize>,
    ) -> PyResult<String> {
        self.inner
            .read_formatted_slice(key, start_line, end_line)
            .map_err(|error| match error {
                ish_core::context::ContextError::NotFound(_) => {
                    pyo3::exceptions::PyKeyError::new_err(format!("Key '{key}' not found."))
                }
                other => pyo3::exceptions::PyValueError::new_err(other.to_string()),
            })
    }

    #[pyo3(signature = (key, query, use_regex=false, max_matches=10))]
    pub fn search_formatted(
        &self,
        key: &str,
        query: &str,
        use_regex: bool,
        max_matches: usize,
    ) -> PyResult<String> {
        self.inner
            .search_formatted(key, query, use_regex, max_matches)
            .map_err(|error| match error {
                ish_core::context::ContextError::NotFound(_) => {
                    pyo3::exceptions::PyKeyError::new_err(format!("Key '{key}' not found."))
                }
                other => pyo3::exceptions::PyValueError::new_err(other.to_string()),
            })
    }

    pub fn list_formatted(&self) -> String {
        self.inner.list_formatted()
    }

    pub fn get_json(&self, key: &str) -> PyResult<Option<String>> {
        self.inner
            .get(key)
            .map(|entry| {
                serde_json::to_string(&entry)
                    .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
            })
            .transpose()
    }

    pub fn has(&self, key: &str) -> bool {
        self.inner.has(key)
    }

    #[pyo3(signature = (key, author="system", expected_rev=None))]
    pub fn delete(&self, key: &str, author: &str, expected_rev: Option<u64>) -> PyResult<u64> {
        let revision = self
            .inner
            .delete_with_occ(key, author, expected_rev)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        self.persist()?;
        Ok(revision)
    }

    #[pyo3(signature = (key, author="system", expected_rev=None))]
    pub fn delete_with_occ(
        &self,
        key: &str,
        author: &str,
        expected_rev: Option<u64>,
    ) -> PyResult<u64> {
        let revision = self
            .inner
            .delete_with_occ(key, author, expected_rev)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        self.persist()?;
        Ok(revision)
    }

    #[pyo3(signature = (key))]
    pub fn list_sections(&self, key: &str) -> PyResult<String> {
        self.inner
            .list_sections(key)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    #[pyo3(signature = (key, heading, max_depth=None, index=None))]
    pub fn read_section(
        &self,
        key: &str,
        heading: &str,
        max_depth: Option<usize>,
        index: Option<usize>,
    ) -> PyResult<String> {
        self.inner
            .read_section(key, heading, max_depth, index)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    #[pyo3(signature = (key, path))]
    pub fn project_json(&self, key: &str, path: &str) -> PyResult<String> {
        self.inner
            .project_json(key, path)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn document_inspect(&self, key: &str) -> PyResult<String> {
        self.inner
            .document_inspect(key)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    #[pyo3(signature = (key, query, limit=6))]
    pub fn document_search(&self, key: &str, query: &str, limit: i64) -> PyResult<String> {
        let limit = nonnegative_usize(limit, "limit")?;
        self.inner
            .document_search(key, query, limit)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    #[pyo3(signature = (key, queries, limit_each=1))]
    pub fn document_compare(
        &self,
        key: &str,
        queries: Vec<(String, String)>,
        limit_each: i64,
    ) -> PyResult<String> {
        let limit_each = nonnegative_usize(limit_each, "limit_each")?;
        self.inner
            .document_compare(key, &queries, limit_each)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    #[pyo3(signature = (key, start_line=1, end_line=None, path=None, full=false))]
    pub fn document_read(
        &self,
        key: &str,
        start_line: i64,
        end_line: Option<i64>,
        path: Option<&str>,
        full: bool,
    ) -> PyResult<String> {
        let start_line = nonnegative_usize(start_line, "start_line")?;
        let end_line = end_line
            .map(|value| nonnegative_usize(value, "end_line"))
            .transpose()?;
        self.inner
            .document_read(key, start_line, end_line, path, full)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn document_stats(&self, key: &str) -> PyResult<String> {
        self.inner
            .document_stats(key)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    #[pyo3(signature = (key, path, content, author="system", expected_rev=None))]
    pub fn patch_json(
        &self,
        key: &str,
        path: &str,
        content: &str,
        author: &str,
        expected_rev: Option<u64>,
    ) -> PyResult<u64> {
        let revision = self
            .inner
            .patch_json(key, path, content, author, expected_rev)
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))?;
        self.persist()?;
        Ok(revision)
    }

    pub fn list_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.inner.list())
            .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
    }

    pub fn clear(&self) {
        self.inner.clear();
        let _ = self.persist();
    }

    pub fn system_prompt_block(&self) -> String {
        self.inner.system_prompt_block()
    }

    #[pyo3(signature = (key, start_line=None, end_line=None))]
    pub fn read_line_range(
        &self,
        key: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> PyResult<Option<String>> {
        let start_line = start_line.unwrap_or(1);
        let end_line = end_line.unwrap_or(start_line);
        self.inner
            .read_line_range(key, start_line, end_line)
            .map(|s| {
                serde_json::to_string(&s)
                    .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
            })
            .transpose()
    }

    #[pyo3(signature = (key, offset=None, limit=None))]
    pub fn read_byte_slice(
        &self,
        key: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> PyResult<Option<String>> {
        let offset = offset.unwrap_or(0);
        let limit = limit.unwrap_or(4096);
        self.inner
            .read_byte_slice(key, offset, limit)
            .map(|s| {
                serde_json::to_string(&s)
                    .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
            })
            .transpose()
    }

    #[pyo3(signature = (key, pattern, context_lines=2, max_matches=20))]
    pub fn grep(
        &self,
        key: &str,
        pattern: &str,
        context_lines: usize,
        max_matches: usize,
    ) -> PyResult<String> {
        self.inner
            .grep(key, pattern, context_lines, max_matches)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
            .and_then(|matches| {
                serde_json::to_string(&matches)
                    .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
            })
    }
}

impl Default for PyContextStore {
    fn default() -> Self {
        Self::new(None, None, None).expect("default context store construction is infallible")
    }
}

impl Drop for PyContextStore {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let registry = ish_core::ffi::global_registry();
            registry.contexts.remove(&handle);
            registry.context_persistence.remove(&handle);
        }
    }
}
