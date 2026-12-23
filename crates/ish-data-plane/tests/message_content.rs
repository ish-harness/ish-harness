//! A message whose content is null or left out: only an assistant message that calls tools may be.

use ish_data_plane::types::ChatMessage;
use serde_json::{json, Value};

#[test]
fn a_message_without_content_is_refused_like_one_with_null() {
    let calls = json!([{"id": "c1", "name": "read", "arguments": {}}]);
    let read = |message: Value| serde_json::from_value::<ChatMessage>(message);
    for role in ["user", "system", "tool", "assistant"] {
        for message in [
            json!({"role": role}),
            json!({"role": role, "content": null}),
        ] {
            let error = read(message).unwrap_err().to_string();
            assert!(
                error.contains(&format!("null content in a message of role '{role}'")),
                "{error}"
            );
        }
    }
    for message in [
        json!({"role": "assistant", "tool_calls": calls}),
        json!({"role": "assistant", "content": null, "tool_calls": calls}),
    ] {
        assert!(read(message).unwrap().content.is_empty());
    }
    assert!(read(json!({"role": "user", "content": []})).is_ok());
}
