//! A request member whose schema type admits null is not required: leaving it out means the same as sending null.
//! The SDKs never send null for an unset member, so each of these operations must answer an absent member exactly as
//! it answers null.

use serde_json::{json, Map, Value};

fn call(operation: &str, payload: Value) -> Value {
    serde_json::from_str(&super::ish_invoke_json(operation, &payload.to_string()))
        .expect("an envelope")
}

fn handle(operation: &str) -> String {
    let envelope = call(operation, json!({}));
    assert_eq!(envelope["ok"], true, "{operation}: {envelope}");
    envelope["data"]["handle"]
        .as_str()
        .expect("a handle")
        .to_string()
}

/// The envelope without what differs between two runs of the same call (clock readings, generated ids).
fn stable(value: &Value) -> Value {
    match value {
        Value::Object(members) => Value::Object(
            members
                .iter()
                .filter(|(key, _)| {
                    !matches!(
                        key.as_str(),
                        "timestamp" | "event_id" | "id" | "event" | "handle"
                    )
                })
                .map(|(key, item)| (key.clone(), stable(item)))
                .collect::<Map<_, _>>(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(stable).collect()),
        other => other.clone(),
    }
}

/// Runs `operation` once with `member` null and once with it left out, each on fresh state, and requires the same envelope.
fn absent_is_null(operation: &str, setup: &str, member: &str, base: impl Fn(&str) -> Value) {
    let run = |present: bool| {
        let owner = if setup.is_empty() {
            String::new()
        } else {
            handle(setup)
        };
        let mut payload = base(&owner);
        if present {
            set(&mut payload, member, Value::Null);
        }
        stable(&call(operation, payload))
    };
    assert_eq!(
        run(false),
        run(true),
        "{operation}: absent {member} must answer as null does"
    );
}

fn set(payload: &mut Value, path: &str, value: Value) {
    let mut node = payload;
    let parts: Vec<&str> = path.split('/').collect();
    for part in &parts[..parts.len() - 1] {
        node = &mut node[*part];
    }
    node[parts[parts.len() - 1]] = value;
}

fn message(owner: &str) -> Value {
    json!({"handle": owner, "message": {"sender": "a", "recipient": "b", "action": "go", "payload": {}, "message_id": "m1", "timestamp": 1.0}})
}

#[test]
fn an_a2a_message_without_correlation_id_is_one_with_null() {
    for operation in [
        "a2a.message.append",
        "a2a.message.route",
        "a2a.message.send",
    ] {
        absent_is_null(operation, "a2a.create", "message/correlation_id", message);
    }
}

#[test]
fn acp_complete_turn_without_session_id_is_one_with_null() {
    absent_is_null(
        "acp.complete_turn",
        "",
        "session_id",
        |_| json!({"id": 1, "response": "x"}),
    );
}

#[test]
fn events_operations_without_their_nullable_member_answer_as_with_null() {
    absent_is_null(
        "events.inbox",
        "events.create",
        "agent",
        |owner| json!({"handle": owner}),
    );
    absent_is_null(
        "events.matches_topic",
        "events.create",
        "topic",
        |owner| json!({"handle": owner, "pattern": "*"}),
    );
    absent_is_null(
        "events.publish",
        "events.create",
        "topic",
        |owner| json!({"handle": owner, "payload": {}}),
    );
    absent_is_null(
        "events.poll",
        "events.create",
        "subscription",
        |_| json!({}),
    );
    absent_is_null(
        "events.unsubscribe",
        "events.create",
        "subscription",
        |_| json!({}),
    );
    absent_is_null(
        "events.mailbox.send",
        "events.mailbox.create",
        "topic",
        |owner| json!({"handle": owner, "payload": {}}),
    );
}

#[test]
fn mcp_client_messages_without_a_method_are_ones_with_null() {
    absent_is_null("mcp.client.request", "", "method", |_| json!({"id": 1}));
    absent_is_null("mcp.client.notification", "", "method", |_| json!({}));
}

#[test]
fn workflow_positions_next_without_a_step_name_is_one_with_null() {
    absent_is_null(
        "workflow.positions.next",
        "workflow.positions.create",
        "step_name",
        |owner| json!({"handle": owner}),
    );
}
