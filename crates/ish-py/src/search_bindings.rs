use ish_core::search::{
    capture_environment_fingerprint, verify_environment_integrity, Bm25Index as CoreBm25Index,
    LwwScratchpad as CoreLwwScratchpad,
};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

// 13. NativeBm25Index & NativeLwwScratchpad & Search/Skill Utilities
#[pyclass(name = "NativeBm25Index")]
#[derive(Clone)]
pub struct PyBm25Index {
    inner: CoreBm25Index,
}

#[pymethods]
impl PyBm25Index {
    #[new]
    #[pyo3(signature = (k1=1.5, b=0.75))]
    pub fn new(k1: f64, b: f64) -> Self {
        Self {
            inner: CoreBm25Index::new(k1, b),
        }
    }

    #[staticmethod]
    pub fn tokenize(text: &str) -> Vec<String> {
        CoreBm25Index::tokenize(text)
    }

    pub fn add_document(&self, text: &str) -> usize {
        self.inner.add_document(text)
    }

    pub fn num_docs(&self) -> usize {
        self.inner.num_docs()
    }

    #[pyo3(signature = (query, top_k=5))]
    pub fn search(&self, query: &str, top_k: usize) -> Vec<(usize, f64)> {
        self.inner.search(query, top_k)
    }
}

#[pyclass(name = "NativeLwwScratchpad")]
#[derive(Clone)]
pub struct PyLwwScratchpad {
    inner: CoreLwwScratchpad,
}

#[pymethods]
impl PyLwwScratchpad {
    #[new]
    pub fn new(node_id: &str) -> Self {
        Self {
            inner: CoreLwwScratchpad::new(node_id),
        }
    }

    pub fn set(&self, key: &str, value_json: &str, timestamp: f64) -> PyResult<()> {
        self.inner
            .set_json(key, value_json, timestamp)
            .map_err(PyValueError::new_err)
    }

    pub fn set_json(&self, key: &str, value_json: &str, timestamp: f64) -> PyResult<()> {
        self.inner
            .set_json(key, value_json, timestamp)
            .map_err(PyValueError::new_err)
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.inner.get(key)
    }

    pub fn export_entries(&self) -> std::collections::HashMap<String, (String, f64, String)> {
        self.inner.export_entries()
    }

    pub fn merge_entry(
        &self,
        key: &str,
        value_json: &str,
        timestamp: f64,
        node_id: &str,
    ) -> PyResult<()> {
        self.inner
            .merge_entry_json_if_newer(key, value_json, timestamp, node_id)
            .map(|_| ())
            .map_err(PyValueError::new_err)
    }

    pub fn merge_entry_if_newer(
        &self,
        key: &str,
        value_json: &str,
        timestamp: f64,
        node_id: &str,
    ) -> PyResult<bool> {
        self.inner
            .merge_entry_json_if_newer(key, value_json, timestamp, node_id)
            .map_err(PyValueError::new_err)
    }

    pub fn merge_entry_json_if_newer(
        &self,
        key: &str,
        value_json: &str,
        timestamp: f64,
        node_id: &str,
    ) -> PyResult<bool> {
        self.inner
            .merge_entry_json_if_newer(key, value_json, timestamp, node_id)
            .map_err(PyValueError::new_err)
    }
}

#[pyfunction]
pub fn capture_env_fingerprint_py(
    base_dir: &str,
    max_files: usize,
) -> std::collections::HashMap<String, String> {
    capture_environment_fingerprint(base_dir, max_files)
}

#[pyfunction]
pub fn verify_env_integrity_py(
    expected: std::collections::HashMap<String, String>,
    base_dir: &str,
) -> std::collections::HashMap<String, std::collections::HashMap<String, String>> {
    verify_environment_integrity(&expected, base_dir)
        .into_iter()
        .map(|(path, (expected, current))| {
            (
                path,
                std::collections::HashMap::from([
                    ("expected".to_owned(), expected),
                    ("current".to_owned(), current),
                ]),
            )
        })
        .collect()
}
