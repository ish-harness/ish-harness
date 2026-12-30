use parking_lot::RwLock;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Default upper bound for object payloads retained in the in-memory ObjectTable.
pub const DEFAULT_OBJECT_TABLE_CAPACITY_BYTES: usize = 64 * 1024 * 1024;

/// A payload that is larger than the whole table: it was not kept, so there is no reference to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "a payload of {size} bytes was not stored: the object table holds at most {capacity} bytes"
)]
pub struct ObjectTooLarge {
    pub size: usize,
    pub capacity: usize,
}

#[derive(Default)]
struct ObjectTableInner {
    // Maps full digest ref ($DATA:<64-hex>) to payload
    storage: HashMap<String, Vec<u8>>,
    // Maps short prefix ref ($DATA:<16-hex>) to full digest ref ($DATA:<64-hex>)
    prefix_to_full: HashMap<String, String>,
    // Set of ambiguous 16-hex prefixes that have collided
    ambiguous_prefixes: HashMap<String, bool>,
    // Insertion order of full digest refs for FIFO eviction
    insertion_order: VecDeque<String>,
    // Current total payload bytes retained
    bytes: usize,
    // Upper bound on bytes (0 = unbounded)
    capacity_bytes: usize,
}

impl ObjectTableInner {
    fn new(capacity_bytes: usize) -> Self {
        Self {
            storage: HashMap::new(),
            prefix_to_full: HashMap::new(),
            ambiguous_prefixes: HashMap::new(),
            insertion_order: VecDeque::new(),
            bytes: 0,
            capacity_bytes,
        }
    }

    fn remove_entry(&mut self, full_ref: &str) -> Option<Vec<u8>> {
        let val = self.storage.remove(full_ref)?;
        self.bytes = self.bytes.saturating_sub(val.len());
        self.insertion_order.retain(|k| k != full_ref);
        let clean = full_ref.trim_start_matches("$DATA:");
        if clean.len() >= 16 {
            let short_ref = format!("$DATA:{}", &clean[..16]);
            if let Some(target) = self.prefix_to_full.get(&short_ref) {
                if target == full_ref {
                    self.prefix_to_full.remove(&short_ref);
                }
            }
        }
        Some(val)
    }
}

#[derive(Clone)]
pub struct ObjectTable {
    inner: Arc<RwLock<ObjectTableInner>>,
}

impl Default for ObjectTable {
    fn default() -> Self {
        Self::new()
    }
}

impl ObjectTable {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_OBJECT_TABLE_CAPACITY_BYTES)
    }

    pub fn with_capacity(capacity_bytes: usize) -> Self {
        Self {
            inner: Arc::new(RwLock::new(ObjectTableInner::new(capacity_bytes))),
        }
    }

    pub fn capacity(&self) -> usize {
        self.inner.read().capacity_bytes
    }

    pub fn bytes(&self) -> usize {
        self.inner.read().bytes
    }

    /// Keeps `data` and returns its reference. A payload over the capacity is refused: no reference would resolve.
    pub fn store(&self, data: &[u8]) -> Result<String, ObjectTooLarge> {
        let full_hash = crate::crypto::hash_sha256(data);
        let full_ref = format!("$DATA:{}", full_hash);
        let short_ref = format!("$DATA:{}", &full_hash[..16]);

        let mut inner = self.inner.write();

        if inner.capacity_bytes > 0 && data.len() > inner.capacity_bytes {
            return Err(ObjectTooLarge {
                size: data.len(),
                capacity: inner.capacity_bytes,
            });
        }

        if !inner.storage.contains_key(&full_ref) {
            // Evict oldest entries until within capacity if capacity is configured
            if inner.capacity_bytes > 0 {
                while inner.bytes.saturating_add(data.len()) > inner.capacity_bytes {
                    let Some(oldest) = inner.insertion_order.pop_front() else {
                        break;
                    };
                    if let Some(val) = inner.storage.remove(&oldest) {
                        inner.bytes = inner.bytes.saturating_sub(val.len());
                        let clean = oldest.trim_start_matches("$DATA:");
                        if clean.len() >= 16 {
                            let s_ref = format!("$DATA:{}", &clean[..16]);
                            if inner.prefix_to_full.get(&s_ref) == Some(&oldest) {
                                inner.prefix_to_full.remove(&s_ref);
                            }
                        }
                    }
                }
            }

            inner.bytes = inner.bytes.saturating_add(data.len());
            inner.storage.insert(full_ref.clone(), data.to_vec());
            inner.insertion_order.push_back(full_ref.clone());

            let is_collision = if let Some(existing) = inner.prefix_to_full.get(&short_ref) {
                *existing != full_ref
            } else {
                false
            };

            if is_collision {
                inner.ambiguous_prefixes.insert(short_ref.clone(), true);
                inner.prefix_to_full.remove(&short_ref);
            } else if !inner.ambiguous_prefixes.contains_key(&short_ref) {
                inner.prefix_to_full.insert(short_ref, full_ref.clone());
            }
        }

        Ok(full_ref)
    }

    pub fn store_str(&self, data: &str) -> Result<String, ObjectTooLarge> {
        self.store(data.as_bytes())
    }

    pub fn resolve_key(&self, ref_key: &str) -> Option<String> {
        let inner = self.inner.read();
        if ref_key.starts_with("$DATA:") {
            let clean = ref_key.trim_start_matches("$DATA:");
            if clean.len() == 64 {
                if inner.storage.contains_key(ref_key) {
                    return Some(ref_key.to_string());
                }
            } else if clean.len() == 16 {
                if inner.ambiguous_prefixes.contains_key(ref_key) {
                    return None;
                }
                return inner.prefix_to_full.get(ref_key).cloned();
            }
        }
        if inner.storage.contains_key(ref_key) {
            return Some(ref_key.to_string());
        }
        None
    }

    pub fn get(&self, ref_key: &str) -> Option<Vec<u8>> {
        let full = self.resolve_key(ref_key)?;
        let inner = self.inner.read();
        inner.storage.get(&full).cloned()
    }

    pub fn get_str(&self, ref_key: &str) -> Option<String> {
        self.get(ref_key)
            .and_then(|bytes| String::from_utf8(bytes).ok())
    }

    pub fn delete(&self, ref_key: &str) -> bool {
        let full = match self.resolve_key(ref_key) {
            Some(k) => k,
            None => return false,
        };
        let mut inner = self.inner.write();
        inner.remove_entry(&full).is_some()
    }

    pub fn len(&self) -> usize {
        self.inner.read().storage.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.read().storage.is_empty()
    }

    pub fn contains(&self, ref_key: &str) -> bool {
        self.resolve_key(ref_key).is_some()
    }

    pub fn clear(&self) {
        let mut inner = self.inner.write();
        inner.storage.clear();
        inner.prefix_to_full.clear();
        inner.ambiguous_prefixes.clear();
        inner.insertion_order.clear();
        inner.bytes = 0;
    }
}

#[cfg(test)]
mod object_table_capacity_tests {
    use super::ObjectTable;

    #[test]
    fn test_object_table_bounded_capacity_and_fifo_eviction() {
        let table = ObjectTable::with_capacity(5);
        let first = table.store(b"abc").unwrap();
        let second = table.store(b"de").unwrap();

        assert_eq!(table.capacity(), 5);
        assert_eq!(table.bytes(), 5);
        assert_eq!(table.get(&first).unwrap(), b"abc");
        assert_eq!(table.get(&second).unwrap(), b"de");

        // Storing "fg" (2 bytes) causes total to exceed 5 (5 + 2 = 7 > 5).
        // FIFO evicts the oldest entry ("abc", 3 bytes), leaving "de" and "fg" (4 bytes).
        let third = table.store(b"fg").unwrap();
        assert_eq!(table.bytes(), 4);
        assert!(table.get(&first).is_none());
        assert_eq!(table.get(&second).unwrap(), b"de");
        assert_eq!(table.get(&third).unwrap(), b"fg");
    }

    #[test]
    fn test_object_table_oversized_payload_rejected_from_cache() {
        let table = ObjectTable::with_capacity(3);
        let kept = table.store(b"abc").unwrap();
        let refused = table.store(b"oversized_payload").unwrap_err();
        assert_eq!((refused.size, refused.capacity), (17, 3));
        assert_eq!(table.bytes(), 3);
        assert_eq!(table.get(&kept).unwrap(), b"abc");
    }

    #[test]
    fn test_object_table_delete_and_clear_updates_bytes() {
        let table = ObjectTable::with_capacity(100);
        let first = table.store(b"hello").unwrap();
        let second = table.store(b"world").unwrap();
        assert_eq!(table.bytes(), 10);

        assert!(table.delete(&first));
        assert_eq!(table.bytes(), 5);
        assert!(table.get(&first).is_none());
        assert_eq!(table.get(&second).unwrap(), b"world");

        table.clear();
        assert_eq!(table.bytes(), 0);
        assert!(table.is_empty());
    }
}
