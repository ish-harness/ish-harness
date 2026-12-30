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
                    !matches!(key.as_str(), "timestamp" | "event_id" | "id" | "handle")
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

/// Calls `operation` with `member` left out and with it null, each on the fresh state `base` makes. The handler
/// must run both times, and leave the same answer and the same `then`.
fn handled_alike(
    operation: &str,
    member: &str,
    base: impl Fn() -> Value,
    then: impl Fn(&Value) -> Value,
) {
    let run = |present: bool| {
        let mut payload = base();
        if present {
            set(&mut payload, member, Value::Null);
        }
        let answer = call(operation, payload.clone());
        assert_eq!(answer["ok"], true, "{operation} {member}: {answer}");
        (stable(&answer), stable(&then(&payload)))
    };
    assert_eq!(
        run(false),
        run(true),
        "{operation}: absent {member} must answer as null does"
    );
}

/// A bus with two events for agent `a`.
fn bus_with_events() -> String {
    let bus = handle("events.create");
    for payload in [1, 2] {
        let sent = call(
            "events.publish",
            json!({"handle": bus, "topic": "inbox.a", "payload": payload}),
        );
        assert_eq!(sent["ok"], true, "{sent}");
    }
    bus
}

// `events.matches_topic` and `events.unsubscribe` have no member whose type admits null, so they have no case.
#[test]
fn events_operations_without_their_nullable_member_answer_as_with_null() {
    let nothing = |_: &Value| Value::Null;
    // What was read before decides what each way of reading the inbox gives.
    let read_inbox = || {
        let payload = json!({"handle": bus_with_events(), "agent": "a"});
        let read = call("events.inbox", payload.clone());
        assert_eq!(
            read["data"]["events"].as_array().unwrap().len(),
            2,
            "{read}"
        );
        payload
    };
    for member in ["since_timestamp", "unread_only"] {
        handled_alike("events.inbox", member, read_inbox, nothing);
    }
    for member in ["source", "payload_text"] {
        handled_alike(
            "events.publish",
            member,
            || json!({"handle": handle("events.create"), "topic": "a", "payload": {"n": 1}}),
            |payload| call("events.history", json!({"handle": payload["handle"]})),
        );
    }
    for member in ["limit", "wait_ms"] {
        let subscribed = || {
            let bus = handle("events.create");
            let subscribed = call("events.subscribe", json!({"handle": bus, "pattern": "a"}));
            for payload in [1, 2] {
                call(
                    "events.publish",
                    json!({"handle": bus, "topic": "a", "payload": payload}),
                );
            }
            json!({"subscription": subscribed["data"]["subscription"]})
        };
        handled_alike("events.poll", member, subscribed, nothing);
    }
    handled_alike(
        "events.mailbox.send",
        "message_class",
        || json!({"handle": handle("events.mailbox.create"), "topic": "t", "payload": {}}),
        |payload| call("events.mailbox.pop", json!({"handle": payload["handle"]})),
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
