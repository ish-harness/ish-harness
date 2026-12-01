use ish_core::memory::{AgentsMdMemory as CoreAgentsMdMemory, MemoryStore as CoreMemoryStore};
use pyo3::prelude::*;

// 4. NativeMemoryStore
#[pyclass(name = "NativeMemoryStore")]
#[derive(Clone)]
pub struct PyMemoryStore {
    inner: CoreMemoryStore,
}

#[pymethods]
impl PyMemoryStore {
    #[new]
    #[pyo3(signature = (default_scope=None))]
    pub fn new(default_scope: Option<&str>) -> Self {
        let inner = match default_scope {
            Some(scope) => CoreMemoryStore::with_default_scope(scope),
            None => CoreMemoryStore::new(),
        };
        Self { inner }
    }

    #[getter]
    pub fn default_scope(&self) -> &str {
        self.inner.default_scope()
    }

    pub fn store(&self, scope: &str, key: &str, content: &str) {
        self.inner.store(scope, key, content);
    }

    #[pyo3(signature = (key, scope=None))]
    pub fn get(&self, key: &str, scope: Option<&str>) -> Option<String> {
        self.inner.get(key, scope)
    }

    #[pyo3(signature = (query, scope=None))]
    pub fn search(&self, query: &str, scope: Option<&str>) -> Vec<(String, String, String)> {
        self.inner
            .search(query, scope)
            .into_iter()
            .map(|e| (e.scope, e.key, e.content))
            .collect()
    }

    #[pyo3(signature = (query, scope=None))]
    pub fn recall_formatted(&self, query: &str, scope: Option<&str>) -> String {
        self.inner.recall_formatted(query, scope)
    }

    pub fn get_system_prompt_block(&self) -> String {
        self.inner.get_system_prompt_block()
    }

    pub fn clear(&self) {
        self.inner.clear();
    }
}

impl Default for PyMemoryStore {
    fn default() -> Self {
        Self::new(None)
    }
}

#[pyclass(name = "NativeAgentsMdMemory")]
#[derive(Clone)]
pub struct PyAgentsMdMemory {
    inner: CoreAgentsMdMemory,
}

#[pymethods]
impl PyAgentsMdMemory {
    #[new]
    #[pyo3(signature = (path=None, file_path=None))]
    pub fn new(path: Option<&str>, file_path: Option<&str>) -> Self {
        Self {
            inner: CoreAgentsMdMemory::from_paths(path, file_path),
        }
    }

    #[getter]
    pub fn path(&self) -> &str {
        &self.inner.path
    }

    pub fn load(&self) -> String {
        self.inner.load()
    }

    pub fn append(&self, text: &str) {
        self.inner.append(text);
    }

    #[pyo3(signature = (pitfall, context=""))]
    pub fn append_pitfall(&self, pitfall: &str, context: &str) {
        self.inner.append_pitfall(pitfall, context);
    }
}
