//! Canonical JSON text: compact, object keys sorted at every depth.
//!
//! `serde_json::Map` is ordered by key only when the `preserve_order` feature is off. Cargo unifies that
//! feature across the whole build, and the pinned ACP wire crate turns it on, so any text that is hashed,
//! stored or compared must not depend on the map's own order. Everything that needs a canonical form goes
//! through these functions.

use serde::Serialize;
use serde_json::Value;

/// Sort every object's keys, recursively, in place.
pub fn sort_keys(value: &mut Value) {
    value.sort_all_objects();
}

/// Compact JSON text of `value` with object keys sorted at every depth.
pub fn to_string(value: &Value) -> String {
    let mut sorted = value.clone();
    sort_keys(&mut sorted);
    sorted.to_string()
}

/// Compact JSON bytes of any serializable value with object keys sorted at every depth.
pub fn to_vec<T: Serialize>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut json = serde_json::to_value(value)?;
    sort_keys(&mut json);
    serde_json::to_vec(&json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_sorted_at_every_depth() {
        let value = serde_json::json!({"z": 1, "a": [{"y": 1, "b": 2}]});
        assert_eq!(to_string(&value), r#"{"a":[{"b":2,"y":1}],"z":1}"#);
        assert_eq!(
            to_vec(&value).unwrap(),
            br#"{"a":[{"b":2,"y":1}],"z":1}"#.to_vec()
        );
    }

    fn object_in_order(keys: &[&str]) -> Value {
        let mut map = serde_json::Map::new();
        for (index, key) in keys.iter().enumerate() {
            map.insert(
                (*key).to_string(),
                serde_json::json!({ "n": index, "inner": {"b": 1, "a": 2} }),
            );
        }
        Value::Object(map)
    }

    /// Guards the build-wide `preserve_order` hazard: the same logical object inserted in opposite
    /// orders must give identical canonical text and identical digests, whatever features other
    /// dependencies enable on serde_json.
    #[test]
    fn insertion_order_never_changes_canonical_output_or_hashes() {
        let mut forward = object_in_order(&["a", "b", "c"]);
        let mut reverse = object_in_order(&["c", "b", "a"]);
        // Equal key sets, equal values; only insertion order differs.
        for (key, value) in forward.as_object_mut().unwrap().clone() {
            reverse[&key] = value;
        }
        assert_eq!(forward, reverse);
        assert_eq!(to_string(&forward), to_string(&reverse));
        assert_eq!(to_vec(&forward).unwrap(), to_vec(&reverse).unwrap());
        assert_eq!(
            crate::fingerprint::hash_json_without_credentials(&forward),
            crate::fingerprint::hash_json_without_credentials(&reverse)
        );
        assert_eq!(
            crate::crypto::hash_sha256(&to_vec(&forward).unwrap()),
            crate::crypto::hash_sha256(&to_vec(&reverse).unwrap())
        );
    }
}
