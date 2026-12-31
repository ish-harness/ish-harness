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
        // A request the answer reaches no more starts no function; one that runs already is served to its end.
        "placed" => {
            if !flag(1)? && !flag(2)? {
                "drop"
            } else {
                "serve"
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
        // A cancel callback: refused when it is a coroutine function and no loop could run what it returns.
        "listen" => {
            if flag(1)? && !flag(2)? && !flag(3)? {
                "refuse"
            } else {
                "register"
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
    // A handler that no loop will ever end fails its request with Rust's own error for a stopped loop.
    if mode == "stopped" {
        let mut answer = super::host_argument_checks::require_answer(
            &json!({"subject": "event_loop", "state": "stopped"}),
        )?;
        answer["mode"] = mode.into();
        return Ok(answer);
    }
    if mode == "refuse" {
        let message = "an async cancel callback needs an event loop to run it: register it inside a running loop";
        let code = ish_data_plane::host_error::ASYNC_HANDLER_IN_SYNC_CALL;
        return Ok(
            json!({"mode": mode, "failure": {"ok": false, "error": message, "code": code, "details": {}}}),
        );
    }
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
            (json!(["placed", false, false]), "drop"),
            (json!(["placed", true, false]), "serve"),
            (json!(["placed", false, true]), "serve"),
            (json!(["loop_end", true, true]), "finish_unstarted"),
            (json!(["loop_end", true, false]), "finish"),
            (json!(["loop_end", false, true]), "worker"),
            (json!(["loop_end", false, false]), "stopped"),
            (json!(["listen", true, false, false]), "refuse"),
            (json!(["listen", true, true, false]), "register"),
            (json!(["listen", true, false, true]), "register"),
            (json!(["listen", false, false, false]), "register"),
            (json!(["interrupted_wait", true]), "retry"),
            (json!(["interrupted_wait", false]), "raise"),
        ] {
            assert_eq!(host_await(facts).unwrap()["mode"], mode);
        }
    }

    #[test]
    fn a_stopped_loop_is_answered_with_the_failure_to_raise() {
        let stopped = host_await(json!(["loop_end", false, false])).unwrap();
        assert_eq!(stopped["failure"]["ok"], false, "{stopped}");
        assert_eq!(
            stopped["failure"],
            super::super::host_argument_checks::require_answer(
                &json!({"subject": "event_loop", "state": "stopped"})
            )
            .unwrap()["failure"]
        );
        for facts in [
            json!(["loop_end", true, false]),
            json!(["loop_end", false, true]),
        ] {
            assert!(host_await(facts).unwrap().get("failure").is_none());
        }
    }
}
