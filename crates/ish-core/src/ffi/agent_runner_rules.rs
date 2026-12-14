//! Rules of the agent runner's host-facing surface that every SDK used to check for itself.
//!
//! A host reports a fact about what it was given (which executors it has); Rust decides and words the
//! error, so the failure is identical in every SDK. A value of the wrong kind is `host.value.require`.

use serde_json::{json, Value};

pub(super) fn dispatch(op: &str, args: &Value) -> Option<Result<Value, String>> {
    Some(match op {
        "agent.subagent.require_executor" => require_executor(args),
        _ => return None,
    })
}

fn flag(args: &Value, op: &str, name: &str) -> Result<bool, String> {
    args.get(name)
        .and_then(Value::as_bool)
        .ok_or_else(|| super::invalid_argument(format!("{op} needs a boolean {name}")))
}

/// A host subagent runs through an execute handler or an agent instance; the host reports which it has.
fn require_executor(args: &Value) -> Result<Value, String> {
    let op = "agent.subagent.require_executor";
    let (execute, agent) = (flag(args, op, "execute")?, flag(args, op, "agent")?);
    require_executor_facts(execute, agent)?;
    Ok(json!({"execute": execute, "agent": agent}))
}

/// The rule itself, for the operations that receive the same facts inside a larger request.
pub(super) fn require_executor_facts(execute: bool, agent: bool) -> Result<(), String> {
    if execute || agent {
        Ok(())
    } else {
        Err(super::invalid_argument(
            "a subagent needs an execute handler or an agent instance",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(result: Option<Result<Value, String>>) -> String {
        result.unwrap().unwrap_err()
    }

    #[test]
    fn a_subagent_needs_an_executor() {
        let op = "agent.subagent.require_executor";
        assert!(dispatch(op, &json!({"execute": false, "agent": true}))
            .unwrap()
            .is_ok());
        let message = error(dispatch(op, &json!({"execute": false, "agent": false})));
        assert!(
            message.contains("a subagent needs an execute handler or an agent instance"),
            "{message}"
        );
    }
}
