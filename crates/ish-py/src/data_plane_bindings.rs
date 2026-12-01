use ish_core::data_plane::{BlobTable as CoreBlobTable, ObjectTable as CoreObjectTable};
use pyo3::prelude::*;
use pyo3::types::PyBytes;

#[pyclass(name = "NativeObjectTable")]
#[derive(Clone)]
pub struct PyObjectTable {
    pub(super) inner: CoreObjectTable,
}

#[pymethods]
impl PyObjectTable {
    #[new]
    pub fn new() -> Self {
        Self {
            inner: CoreObjectTable::new(),
        }
    }

    pub fn store(&self, data: &[u8]) -> String {
        self.inner.store(data)
    }

    pub fn delete(&self, ref_key: &str) -> bool {
        self.inner.delete(ref_key)
    }

    pub fn get<'py>(&self, py: Python<'py>, ref_key: &str) -> Option<Bound<'py, PyBytes>> {
        self.inner.get(ref_key).map(|v| PyBytes::new(py, &v))
    }

    pub fn get_str(&self, ref_key: &str) -> Option<String> {
        self.inner.get_str(ref_key)
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.len() == 0
    }

    pub fn contains(&self, key: &str) -> bool {
        self.inner.contains(key)
    }

    pub fn clear(&self) {
        self.inner.clear();
    }
}

impl Default for PyObjectTable {
    fn default() -> Self {
        Self::new()
    }
}

#[pyclass(name = "NativeBlobTable")]
#[derive(Clone)]
pub struct PyBlobTable {
    pub(super) inner: CoreBlobTable,
}

#[pymethods]
impl PyBlobTable {
    #[new]
    #[pyo3(signature = (storage_dir=None, cache_capacity_bytes=None))]
    pub fn new(storage_dir: Option<String>, cache_capacity_bytes: Option<i128>) -> PyResult<Self> {
        let inner = match cache_capacity_bytes {
            None => CoreBlobTable::new(storage_dir.as_deref()),
            Some(capacity) => {
                let capacity = ish_core::data_plane::normalize_blob_cache_capacity_bytes(capacity)
                    .map_err(pyo3::exceptions::PyValueError::new_err)?;
                CoreBlobTable::with_cache_capacity(storage_dir.as_deref(), capacity)
            }
        };
        Ok(Self { inner })
    }

    #[pyo3(signature = (data, mime_type="application/octet-stream", filename=None))]
    pub fn store(&self, data: &[u8], mime_type: &str, filename: Option<&str>) -> PyResult<String> {
        self.inner
            .store_with_metadata(data, mime_type, filename)
            .map_err(|e| pyo3::exceptions::PyIOError::new_err(e.to_string()))
    }

    pub fn metadata_json(&self, ref_key: &str) -> PyResult<Option<String>> {
        self.inner
            .metadata(ref_key)
            .map(|metadata| {
                serde_json::to_string(&metadata)
                    .map_err(|error| pyo3::exceptions::PyValueError::new_err(error.to_string()))
            })
            .transpose()
    }

    pub fn get_path(&self, ref_key: &str) -> PyResult<String> {
        self.inner
            .path_for(ref_key)
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }

    pub fn delete(&self, ref_key: &str) -> bool {
        self.inner.delete(ref_key)
    }

    pub fn clear_cache(&self) {
        self.inner.clear_cache();
    }

    pub fn cached_bytes(&self) -> usize {
        self.inner.cached_bytes()
    }

    pub fn cache_capacity_bytes(&self) -> usize {
        self.inner.cache_capacity_bytes()
    }

    pub fn purge_all(&self) {
        self.inner.purge_all();
    }

    pub fn get<'py>(&self, py: Python<'py>, ref_key: &str) -> Option<Bound<'py, PyBytes>> {
        self.inner.get(ref_key).map(|v| PyBytes::new(py, &v))
    }

    pub fn get_str(&self, ref_key: &str) -> Option<String> {
        self.inner.get_str(ref_key)
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.len() == 0
    }

    pub fn contains(&self, key: &str) -> bool {
        self.inner.contains(key)
    }

    pub fn clear(&self) {
        self.inner.clear();
    }
}
