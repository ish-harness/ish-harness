//! Roll back a retained handle when the host cannot decode its answer.
use serde_json::{json, Value};

pub(super) fn preflight(data: Value) -> Result<Value, String> {
    if !data.is_object() {
        return Err(super::invalid_argument("request must be an object"));
    }
    Ok(json!({}))
}

pub(super) fn rollback(data: Value) -> Result<Value, String> {
    let closed = data
        .get("handle")
        .and_then(Value::as_str)
        .map(|handle| {
            super::handles::close_handle_now(super::global_registry(), handle)
                .map(|answer| answer["closed"] == true)
                .unwrap_or(false)
        })
        .unwrap_or(false);
    Ok(json!({"closed": closed}))
}

#[cfg(test)]
mod tests {
    use super::rollback;
    use serde_json::json;

    #[test]
    fn rollback_without_a_handle_is_safe() {
        assert_eq!(
            rollback(json!({"other": 1})).unwrap(),
            json!({"closed": false})
        );
    }

    unsafe extern "C" fn notice(
        _: u64,
        _: *const std::ffi::c_char,
        _: *const std::ffi::c_char,
        _: *mut std::ffi::c_void,
    ) {
    }

    #[test]
    fn invalid_requests_open_nothing_and_rollback_closes_a_handle() {
        assert!(super::preflight(json!([])).is_err());
        assert!(super::preflight(json!({})).is_ok());
        let opened = super::super::agent_host::open(&json!({}), notice, 0, 0).unwrap();
        let handle = opened["handle"].as_str().unwrap().to_owned();
        assert_eq!(rollback(opened).unwrap(), json!({"closed": true}));
        assert!(!super::super::agent_host::close_handle(&handle));
    }
}
