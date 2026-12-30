//! The routing of a native notification. Bindings supply their retained-session names; Rust selects the route.
use serde_json::{json, Value};

/// [`classify`], and the failure of a request whose notification cannot be routed: the host only reports what is refused,
/// so the request is answered here.
pub(super) fn command(input: Value) -> Result<Value, String> {
    let id = input["id"]
        .as_u64()
        .or_else(|| input["id"].as_str().and_then(|id| id.parse().ok()));
    classify(input).inspect_err(|error| {
        if let Some(id) = id.filter(|id| *id != 0) {
            super::completion::fail(id, error.clone());
        }
    })
}

fn classify(input: Value) -> Result<Value, String> {
    let name = input["name"].as_str().ok_or("notification needs a name")?;
    let request = match input.get("id") {
        // Pump notices may omit the request id. Requests always carry one.
        None => false,
        Some(id) => match id {
            Value::String(id) => id != "0",
            Value::Number(id) => id
                .as_i64()
                .map_or_else(|| id.as_u64().is_some_and(|n| n != 0), |n| n != 0),
            _ => return Err("notification needs an id".into()),
        },
    };
    let kind = if request {
        "request"
    } else {
        match name {
            "__ish_cancel" => "cancel",
            "__ish_done" => "done",
            _ if input["closed"]
                .as_array()
                .is_some_and(|names| names.iter().any(|n| n == name)) =>
            {
                "closed"
            }
            _ => "ignore",
        }
    };
    Ok(json!({"kind": kind}))
}

#[cfg(test)]
mod tests {
    use super::classify;
    use serde_json::json;

    #[test]
    fn routes_requests_and_notices() {
        for (id, name, kind) in [
            (1, "__ish_done", "request"),
            (0, "__ish_cancel", "cancel"),
            (0, "__ish_done", "done"),
            (0, "closed", "closed"),
            (0, "other", "ignore"),
        ] {
            assert_eq!(
                classify(json!({"id":id,"name":name,"closed":["closed"]})).unwrap()["kind"],
                kind
            );
        }
        assert_eq!(
            classify(json!({"name":"__ish_done","closed":[]})).unwrap()["kind"],
            "done"
        );
        assert_eq!(
            classify(json!({"name":"other","closed":[]})).unwrap()["kind"],
            "ignore"
        );
        assert!(classify(json!({"id":null,"name":"other","closed":[]})).is_err());
    }
}
