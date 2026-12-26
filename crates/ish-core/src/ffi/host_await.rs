//! Decisions for binding host awaitables to a call's execution context.

use serde_json::{json, Value};

/// The host reports which scheduling facilities are available. Rust selects
/// how the callback is served; the host performs its native async operation.
pub(super) fn host_await(input: Value) -> Result<Value, String> {
    let action = input[0].as_str().ok_or("missing await action")?;
    let flag = |index: usize| input[index].as_bool().ok_or("missing await fact");
    let mode = match action {
        "preinvoke" => {
            if flag(1)? && !flag(2)? && !flag(3)? {
                "reject"
            } else {
                "direct"
            }
        }
        "settle" => {
            if !flag(1)? {
                "direct"
            } else if flag(2)? {
                "loop"
            } else if flag(3)? || flag(4)? {
                "worker"
            } else {
                "reject"
            }
        }
        "loop_end" => {
            if flag(1)? && flag(2)? {
                "finish_unstarted"
            } else if flag(1)? {
                "finish"
            } else if flag(2)? {
                "worker"
            } else {
                "stopped"
            }
        }
        "interrupted_wait" => {
            if flag(1)? {
                "retry"
            } else {
                "raise"
            }
        }
        _ => return Err("unknown await action".into()),
    };
    Ok(json!({"mode": mode}))
}

#[cfg(test)]
mod tests {
    use super::host_await;
    use serde_json::json;

    #[test]
    fn selects_host_scheduling_and_stopped_loop_behavior() {
        for (facts, mode) in [
            (json!(["preinvoke", true, false, false]), "reject"),
            (json!(["preinvoke", true, true, false]), "direct"),
            (json!(["preinvoke", false, false, false]), "direct"),
            (json!(["preinvoke", true, false, true]), "direct"),
            (json!(["settle", false, false, false, false]), "direct"),
            (json!(["settle", true, true, false, false]), "loop"),
            (json!(["settle", true, false, true, false]), "worker"),
            (json!(["settle", true, false, false, true]), "worker"),
            (json!(["settle", true, false, false, false]), "reject"),
            (json!(["loop_end", true, true]), "finish_unstarted"),
            (json!(["loop_end", true, false]), "finish"),
            (json!(["loop_end", false, true]), "worker"),
            (json!(["loop_end", false, false]), "stopped"),
            (json!(["interrupted_wait", true]), "retry"),
            (json!(["interrupted_wait", false]), "raise"),
        ] {
            assert_eq!(host_await(facts).unwrap()["mode"], mode);
        }
    }
}
