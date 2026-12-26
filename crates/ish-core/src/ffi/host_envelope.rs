//! Request envelopes and registration members for host calls.

use serde_json::{json, Value};

/// A facade's carried members cannot be overridden by its request.
pub(super) fn layer_carried(input: Value) -> Result<Value, String> {
    let keys = input[3].as_array().ok_or("carried keys must be an array")?;
    let carried = input[0]
        .as_object()
        .ok_or("carried members must be an object")?;
    let mut request = input[1]
        .as_object()
        .ok_or("request must be an object")?
        .clone();
    let mut base = serde_json::Map::new();
    for key in keys {
        let key = key.as_str().ok_or("carried key must be text")?;
        if let Some(value) = carried.get(key) {
            base.insert(key.to_string(), value.clone());
        }
        request.remove(key);
    }
    super::agent_request::layer_agent_request(&json!({"layers": [base, request, input[2]]}))
}

/// Wrap a serialized request without decoding it in the host. An optional
/// registration describes the names served by the call and its primary name.
pub(super) fn call_envelope(input: Value) -> Result<Value, String> {
    let operation = input[0].as_str().ok_or("operation must be text")?;
    let payload = input[1].as_str().ok_or("payload must be text")?;
    let body = request_body(payload, input.get(2))?;
    Ok(json!({"text": json!({"operation": operation, "payload": body}).to_string()}))
}

/// Prepare a request for a completion entry that takes a bare object.
pub(super) fn registered_body(input: Value) -> Result<Value, String> {
    let payload = input[0].as_str().ok_or("payload must be text")?;
    let body = request_body(payload, input.get(1))?;
    Ok(json!({"text": body.to_string()}))
}

fn request_body(payload: &str, registration: Option<&Value>) -> Result<Value, String> {
    let mut body = super::parse_request_json(payload)?;
    if let Some(registration) = registration.filter(|value| !value.is_null()) {
        let omit = registration["omit"] == true
            || (registration["omit_when_fallback"] == true && registration["fallback"] == true);
        if !omit && !registration["field"].is_null() {
            register(&mut body, registration)?;
        }
    }
    Ok(body)
}

/// Set a member of a request's nested object, omitting an absent value.
pub(super) fn nested_member(input: Value) -> Result<Value, String> {
    let mut body = input[0]
        .as_object()
        .cloned()
        .ok_or("request must be an object")?;
    let key = input[2].as_str().ok_or("member must be text")?;
    if input[4] == true && input[3].as_str() == Some("") {
        return Ok(json!({"request": body}));
    }
    if input[1].is_null() {
        body.insert(key.to_owned(), input[3].clone());
        return Ok(json!({"request": body}));
    }
    let parent = input[1].as_str().ok_or("parent must be text")?;
    if !input[3].is_null() {
        body.entry(parent.to_string())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or("parent must be an object")?
            .insert(key.to_string(), input[3].clone());
    }
    Ok(json!({"request": body}))
}

/// Place a group under its parent only when it has members.
pub(super) fn nested_group(input: Value) -> Result<Value, String> {
    let mut body = input[0]
        .as_object()
        .cloned()
        .ok_or("request must be an object")?;
    let parent = input[1].as_str().ok_or("parent must be text")?;
    let group = input[2].as_object().ok_or("group must be an object")?;
    if !group.is_empty() {
        body.insert(parent.to_string(), Value::Object(group.clone()));
    }
    Ok(json!({"request": body}))
}

/// Insert the primary dispatch name before the names of the other handlers.
fn register(body: &mut Value, registration: &Value) -> Result<(), String> {
    let field = registration["field"]
        .as_str()
        .ok_or("registration field must be text")?;
    let supplied = registration["names"]
        .as_array()
        .ok_or("registration names must be an array")?;
    let mut names = Vec::new();
    for name in supplied {
        if name.is_string() {
            names.push(name.clone());
        } else if name["given"] == true && name["name"].is_string() {
            names.push(name["name"].clone());
        } else if name["given"] != false {
            return Err("registration names must be strings or named facts".into());
        }
    }
    if let Some(primary) = registration["by"]
        .as_str()
        .filter(|_| registration.get("fallback").is_none() || registration["fallback"] == true)
        .and_then(|key| body.get(key))
        .filter(|value| !value.is_null())
    {
        names.insert(0, primary.clone());
    }
    body.as_object_mut()
        .ok_or("request must be an object")?
        .insert(field.into(), Value::Array(names));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{call_envelope, nested_group, nested_member, registered_body};
    use serde_json::{json, Value};

    #[test]
    fn carried_members_override_request_and_other_members_remain() {
        let answer = super::layer_carried(json!([
            {"handle": "owned", "unused": 1},
            {"handle": "other", "name": "request"},
            {"fixed": true},
            ["handle"]
        ]))
        .unwrap();
        assert_eq!(
            answer["request"],
            json!({"handle":"owned", "name":"request", "fixed":true})
        );
    }

    #[test]
    fn registration_uses_the_request_primary_before_other_names() {
        let result = call_envelope(json!(["op", r#"{"name":"primary"}"#,
            {"field":"registered_handlers","names":["other"],"by":"name"}]))
        .unwrap();
        let envelope: Value = serde_json::from_str(result["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            envelope["payload"]["registered_handlers"],
            json!(["primary", "other"])
        );
        let result = call_envelope(
            json!(["op", "{}", {"field":"registered_handlers","names":[],"by":"name"}]),
        )
        .unwrap();
        let envelope: Value = serde_json::from_str(result["text"].as_str().unwrap()).unwrap();
        assert_eq!(envelope["payload"]["registered_handlers"], json!([]));
    }

    #[test]
    fn omitted_registration_keeps_the_request_unchanged() {
        let result = registered_body(json!([r#"{"name":"primary"}"#,
            {"field":"registered_handlers","names":[],"by":"name","omit":true}]))
        .unwrap();
        let body: Value = serde_json::from_str(result["text"].as_str().unwrap()).unwrap();
        assert_eq!(body, json!({"name":"primary"}));
        let result = registered_body(json!([r#"{"name":"primary"}"#,
            {"field":"handlers","names":[{"name":"a","given":true},{"name":"b","given":false}],
             "by":"name","fallback":true,"omit_when_fallback":true}]))
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(result["text"].as_str().unwrap()).unwrap(),
            json!({"name":"primary"})
        );
        let result = registered_body(json!([r#"{"name":"primary"}"#,
            {"field":"handlers","names":[{"name":"a","given":true},{"name":"b","given":false}],
             "by":"name","fallback":false,"omit_when_fallback":true}]))
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(result["text"].as_str().unwrap()).unwrap(),
            json!({"name":"primary","handlers":["a"]})
        );
    }

    #[test]
    fn only_given_members_create_their_parent() {
        assert_eq!(
            nested_member(json!([{"options":{"a":1}}, "options", "b", 2])).unwrap()["request"],
            json!({"options":{"a":1,"b":2}})
        );
        assert_eq!(
            nested_member(json!([{}, "options", "b", null])).unwrap()["request"],
            json!({})
        );
        assert_eq!(
            nested_member(json!([{"text":"held"}, null, "text", "", true])).unwrap()["request"],
            json!({"text":"held"})
        );
        assert_eq!(
            nested_member(json!([{"text":"held"}, null, "text", "", false])).unwrap()["request"],
            json!({"text":""})
        );
    }

    #[test]
    fn empty_groups_are_absent() {
        assert_eq!(
            nested_group(json!([{}, "options", {}])).unwrap()["request"],
            json!({})
        );
        assert_eq!(
            nested_group(json!([{}, "options", {"a": 1}])).unwrap()["request"],
            json!({"options":{"a":1}})
        );
    }

    #[test]
    fn invalid_registration_and_payload_are_refused() {
        assert!(call_envelope(json!(["op", "{}", {"field":"handlers","names":[1]}])).is_err());
        assert!(call_envelope(json!(["op", "not JSON"])).is_err());
    }
}
