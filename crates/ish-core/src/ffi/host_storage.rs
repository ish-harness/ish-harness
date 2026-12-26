//! The names and failure reporting of a retained storage connector.

use serde_json::{json, Value};

pub(super) const STORAGE: &str = "__ish_storage";
pub(super) const CLOSED: &str = "__ish_storage_closed";

pub(super) fn command(input: Value) -> Result<Value, String> {
    if let Some(error) = input
        .get("error")
        .or_else(|| input.get("message"))
        .and_then(Value::as_str)
    {
        tracing::warn!(%error, "storage connector close failed");
        return Ok(json!({"reported": true}));
    }
    Ok(json!({"storage": STORAGE, "closed": CLOSED}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_failure_is_accepted_by_rust() {
        assert_eq!(
            command(json!({"error": "disk close failed"})).unwrap(),
            json!({"reported": true})
        );
        assert_eq!(
            command(json!({"type": "Error", "message": "disk close failed"})).unwrap(),
            json!({"reported": true})
        );
        assert_eq!(
            command(json!({})).unwrap(),
            json!({"storage": STORAGE, "closed": CLOSED})
        );
    }
}
