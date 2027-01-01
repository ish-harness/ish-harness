//! Driver-free storage connector contract shared by all native SDKs.

use parking_lot::RwLock;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// A host-owned flat-record store. Implementations provide atomic `put_if`
/// semantics and return records as JSON; portable validation and state
/// transitions remain in the Rust storage layer.
pub trait StorageConnector: Send + Sync {
    fn get(&self, collection: &str, key: &str) -> Result<Option<Value>, String>;
    fn put(&self, collection: &str, key: &str, record: Value) -> Result<(), String>;
    fn put_if(
        &self,
        collection: &str,
        key: &str,
        record: Value,
        expected_revision: Option<u64>,
    ) -> Result<bool, String>;
    fn query(
        &self,
        collection: &str,
        filters: &BTreeMap<String, Value>,
        order_by: Option<&str>,
        descending: bool,
        limit: Option<usize>,
    ) -> Result<Vec<Value>, String>;
    fn delete(&self, collection: &str, key: &str) -> Result<bool, String>;

    /// Delete a record only while its `revision` (1 when it names none) is `expected_revision`;
    /// false when it has another one or is gone. The provided form reads and then deletes, so a write
    /// between the two is lost: a store that can delete conditionally overrides it.
    fn delete_if(
        &self,
        collection: &str,
        key: &str,
        expected_revision: u64,
    ) -> Result<bool, String> {
        let revision = self
            .get(collection, key)?
            .map(|record| record.get("revision").and_then(Value::as_u64).unwrap_or(1));
        if revision != Some(expected_revision) {
            return Ok(false);
        }
        self.delete(collection, key)
    }

    /// Whether `query` without `order_by` answers `session_messages` in the order the rows were first
    /// written. They are then loaded in that order; otherwise by their `created_at`.
    fn keeps_save_order(&self) -> bool {
        false
    }
}

/// Thread-safe in-memory reference connector, useful for tests and examples.
#[derive(Default)]
pub struct InMemoryStorageConnector {
    records: RwLock<HashMap<String, BTreeMap<String, Value>>>,
}

impl InMemoryStorageConnector {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Rust-owned query semantics for a flat-record collection: every filter names a top-level member (a dot is part
/// of the name), which must equal its expected value, then rows are ordered by `order_by` (missing values first, numbers
/// compared exactly), reversed when `descending`, and truncated to `limit`.
///
/// A host connector opened in scan mode only returns whole collections; the core applies this to the
/// scanned rows, so hosts never re-implement filtering, ordering or limits.
pub fn apply_query(
    mut rows: Vec<Value>,
    filters: &BTreeMap<String, Value>,
    order_by: Option<&str>,
    descending: bool,
    limit: Option<usize>,
) -> Vec<Value> {
    rows.retain(|record| {
        filters
            .iter()
            .all(|(field, expected)| record.get(field) == Some(expected))
    });
    if let Some(field) = order_by {
        rows.sort_by(|a, b| {
            let order = compare_json_values(a.get(field), b.get(field));
            if descending {
                order.reverse()
            } else {
                order
            }
        });
    }
    if let Some(limit) = limit {
        rows.truncate(limit);
    }
    rows
}

impl StorageConnector for InMemoryStorageConnector {
    fn get(&self, collection: &str, key: &str) -> Result<Option<Value>, String> {
        Ok(self
            .records
            .read()
            .get(collection)
            .and_then(|records| records.get(key).cloned()))
    }

    fn put(&self, collection: &str, key: &str, record: Value) -> Result<(), String> {
        self.records
            .write()
            .entry(collection.to_string())
            .or_default()
            .insert(key.to_string(), record);
        Ok(())
    }

    fn put_if(
        &self,
        collection: &str,
        key: &str,
        record: Value,
        expected_revision: Option<u64>,
    ) -> Result<bool, String> {
        let mut all = self.records.write();
        let records = all.entry(collection.to_string()).or_default();
        match expected_revision {
            None if records.contains_key(key) => Ok(false),
            None => {
                records.insert(key.to_string(), record);
                Ok(true)
            }
            Some(expected) => {
                let Some(existing) = records.get(key) else {
                    return Ok(false);
                };
                if existing.get("revision").and_then(Value::as_u64) != Some(expected) {
                    return Ok(false);
                }
                records.insert(key.to_string(), record);
                Ok(true)
            }
        }
    }

    fn query(
        &self,
        collection: &str,
        filters: &BTreeMap<String, Value>,
        order_by: Option<&str>,
        descending: bool,
        limit: Option<usize>,
    ) -> Result<Vec<Value>, String> {
        let all = self.records.read();
        let rows = all
            .get(collection)
            .into_iter()
            .flat_map(|records| records.values())
            .cloned()
            .collect::<Vec<_>>();
        Ok(apply_query(rows, filters, order_by, descending, limit))
    }

    fn delete(&self, collection: &str, key: &str) -> Result<bool, String> {
        Ok(self
            .records
            .write()
            .get_mut(collection)
            .is_some_and(|records| records.remove(key).is_some()))
    }
}

fn compare_json_values(left: Option<&Value>, right: Option<&Value>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(Value::Number(a)), Some(Value::Number(b))) => compare_json_numbers(a, b),
        (Some(Value::String(a)), Some(Value::String(b))) => a.cmp(b),
        (Some(Value::Bool(a)), Some(Value::Bool(b))) => a.cmp(b),
        (Some(a), Some(b)) => a.to_string().cmp(&b.to_string()),
    }
}

fn compare_json_numbers(
    left: &serde_json::Number,
    right: &serde_json::Number,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    use Ordering::{Greater, Less};

    if let (Some(left), Some(right)) = (left.as_i64(), right.as_i64()) {
        return left.cmp(&right);
    }

    if let (Some(left), Some(right)) = (left.as_u64(), right.as_u64()) {
        return left.cmp(&right);
    }

    if let (Some(left), Some(right)) = (left.as_i64(), right.as_u64()) {
        return if left < 0 {
            Less
        } else {
            (left as u64).cmp(&right)
        };
    }

    if let (Some(left), Some(right)) = (left.as_u64(), right.as_i64()) {
        return if right < 0 {
            Greater
        } else {
            left.cmp(&(right as u64))
        };
    }

    if let (Some(integer), Some(float)) = (left.as_i64(), right.as_f64()) {
        return compare_i64_f64(integer, float);
    }
    if let (Some(float), Some(integer)) = (left.as_f64(), right.as_i64()) {
        return compare_i64_f64(integer, float).reverse();
    }
    if let (Some(integer), Some(float)) = (left.as_u64(), right.as_f64()) {
        return compare_u64_f64(integer, float);
    }
    if let (Some(float), Some(integer)) = (left.as_f64(), right.as_u64()) {
        return compare_u64_f64(integer, float).reverse();
    }

    left.as_f64()
        .zip(right.as_f64())
        .and_then(|(left, right)| left.partial_cmp(&right))
        .unwrap_or_else(|| left.to_string().cmp(&right.to_string()))
}

fn compare_i64_f64(integer: i64, float: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    if float < i64::MIN as f64 {
        return Ordering::Greater;
    }
    // i64::MAX rounds up to 2^63 as f64, so that endpoint is out of range.
    if float >= -(i64::MIN as f64) {
        return Ordering::Less;
    }
    let truncated = float as i64;
    match integer.cmp(&truncated) {
        Ordering::Equal if float.fract() > 0.0 => Ordering::Less,
        Ordering::Equal if float.fract() < 0.0 => Ordering::Greater,
        ordering => ordering,
    }
}

fn compare_u64_f64(integer: u64, float: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    if float < 0.0 {
        return Ordering::Greater;
    }
    // u64::MAX rounds up to 2^64 as f64, so that endpoint is out of range.
    if float >= (u64::MAX as f64) {
        return Ordering::Less;
    }
    let truncated = float as u64;
    match integer.cmp(&truncated) {
        Ordering::Equal if float.fract() > 0.0 => Ordering::Less,
        ordering => ordering,
    }
}

/// Shared ownership alias used by the WAL logger and native bridges.
pub type SharedStorageConnector = Arc<dyn StorageConnector>;

#[cfg(test)]
mod tests {
    use super::{apply_query, InMemoryStorageConnector, StorageConnector, Value};
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn put_if_is_atomic_for_insert_and_revision_cas() {
        let store = InMemoryStorageConnector::new();
        assert!(store
            .put_if("snapshots", "s1", json!({"revision":1}), None)
            .unwrap());
        assert!(!store
            .put_if("snapshots", "s1", json!({"revision":1}), None)
            .unwrap());
        assert!(!store
            .put_if("snapshots", "s1", json!({"revision":3}), Some(2))
            .unwrap());
        assert!(store
            .put_if("snapshots", "s1", json!({"revision":2}), Some(1))
            .unwrap());
        assert_eq!(
            store.get("snapshots", "s1").unwrap(),
            Some(json!({"revision":2}))
        );
    }

    #[test]
    fn query_filters_sorts_and_limits_records() {
        let store = InMemoryStorageConnector::new();
        store
            .put("traces", "a", json!({"status":"done","start_time":1}))
            .unwrap();
        store
            .put("traces", "b", json!({"status":"done","start_time":3}))
            .unwrap();
        store
            .put("traces", "c", json!({"status":"running","start_time":2}))
            .unwrap();
        let filters = [("status".to_string(), json!("done"))]
            .into_iter()
            .collect();
        let result = store
            .query("traces", &filters, Some("start_time"), true, Some(1))
            .unwrap();
        assert_eq!(result, [json!({"status":"done","start_time":3})]);
    }

    #[test]
    fn query_orders_adjacent_large_integer_values_exactly() {
        let store = InMemoryStorageConnector::new();
        store
            .put(
                "records",
                "lower",
                serde_json::json!({"value": 9_007_199_254_740_992u64}),
            )
            .unwrap();
        store
            .put(
                "records",
                "upper",
                serde_json::json!({"value": 9_007_199_254_740_993u64}),
            )
            .unwrap();

        let ascending = store
            .query("records", &BTreeMap::new(), Some("value"), false, None)
            .unwrap();
        let descending = store
            .query("records", &BTreeMap::new(), Some("value"), true, None)
            .unwrap();

        assert_eq!(ascending[0]["value"], 9_007_199_254_740_992u64);
        assert_eq!(ascending[1]["value"], 9_007_199_254_740_993u64);
        assert_eq!(descending[0]["value"], 9_007_199_254_740_993u64);
        assert_eq!(descending[1]["value"], 9_007_199_254_740_992u64);
    }

    #[test]
    fn query_orders_integers_exactly_against_rounded_float_values() {
        let store = InMemoryStorageConnector::new();
        store
            .put(
                "records",
                "integer",
                json!({"value": 9_007_199_254_740_993u64}),
            )
            .unwrap();
        store
            .put(
                "records",
                "float",
                json!({"value": 9_007_199_254_740_992.0}),
            )
            .unwrap();
        let sorted = store
            .query("records", &BTreeMap::new(), Some("value"), false, None)
            .unwrap();
        assert_eq!(sorted[0]["value"], 9_007_199_254_740_992.0);
        assert_eq!(sorted[1]["value"], 9_007_199_254_740_993u64);

        store
            .put("records", "negative", json!({"value": -1i64}))
            .unwrap();
        store
            .put("records", "unsigned", json!({"value": u64::MAX}))
            .unwrap();
        let sorted = store
            .query("records", &BTreeMap::new(), Some("value"), false, None)
            .unwrap();
        assert_eq!(sorted[0]["value"], -1);
        assert_eq!(sorted.last().unwrap()["value"], u64::MAX);
    }

    #[test]
    fn apply_query_filters_orders_and_limits_scanned_rows() {
        let rows = vec![
            json!({"n": 3, "tag": "a", "meta": {"k": 1}}),
            json!({"n": 1, "tag": "b", "meta": {"k": 1}}),
            json!({"tag": "a", "meta": {"k": 1}}),
            json!({"n": 2, "tag": "a", "meta": {"k": 2}}),
        ];
        let mut filters = BTreeMap::new();
        filters.insert("tag".to_string(), json!("a"));
        filters.insert("meta".to_string(), json!({"k": 1}));
        let ascending = apply_query(rows.clone(), &filters, Some("n"), false, None);
        // Rows without the ordering field sort first.
        assert_eq!(
            ascending,
            vec![
                json!({"tag": "a", "meta": {"k": 1}}),
                json!({"n": 3, "tag": "a", "meta": {"k": 1}})
            ]
        );
        let limited = apply_query(rows.clone(), &BTreeMap::new(), Some("n"), true, Some(2));
        assert_eq!(limited[0]["n"], 3);
        assert_eq!(limited[1]["n"], 2);
        assert_eq!(
            apply_query(rows, &filters, None, false, Some(0)),
            Vec::<Value>::new()
        );
    }
}
