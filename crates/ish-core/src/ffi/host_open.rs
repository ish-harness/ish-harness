//! What a host asks before it opens a retained handle.
use serde_json::{json, Value};

pub(super) fn preflight(data: Value) -> Result<Value, String> {
    if !data.is_object() {
        return Err(super::invalid_argument("request must be an object"));
    }
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_open_takes_an_object() {
        assert!(super::preflight(serde_json::json!([])).is_err());
        assert!(super::preflight(serde_json::json!({})).is_ok());
    }
}
