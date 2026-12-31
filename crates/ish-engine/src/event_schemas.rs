//! Test builds check every event the engine sends against the published schema of its kind
//! (`events` of the operation schema catalog): closed, also where the published type is open.

use crate::types::StreamEvent;
use ish_data_plane::events::CoreEvent;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

/// The members a session adds to an event of the loop before it sends it: an agent stream has none.
const ADDED_BY_A_SESSION: [(&str, &[&str]); 3] = [
    (
        "usage",
        &[
            "context_used",
            "context_estimated",
            "context_window",
            "session_cost_usd",
        ],
    ),
    ("compaction", &["compaction_id", "status"]),
    ("compaction_started", &["compaction_id", "trigger"]),
];

/// Events of an agent stream whose payload has no published type: `StreamEvent.data` is any JSON.
/// (A session makes its own events of them, which are checked.)
const UNPUBLISHED_IN_A_STREAM: [&str; 5] = ["token", "reasoning", "tool_start", "tool_end", "done"];

/// What `compaction_started` of an agent stream says, which the session event does not.
const COMPACTION_STARTED_OF_A_STREAM: &str = "context_used_before";

/// Published kinds no test of this crate sends, each with the reason.
const NOT_SENT: [(&str, &str); 0] = [];

static PUBLISHED: LazyLock<BTreeMap<String, Value>> = LazyLock::new(|| {
    let catalog: Value = serde_json::from_str(include_str!(
        "../../ish-core/schemas/operation-schemas.json"
    ))
    .expect("the catalog is JSON");
    let events = catalog["events"].as_object().expect("events");
    events
        .iter()
        .map(|(kind, schema)| {
            let mut schema = schema.clone();
            close(&mut schema);
            (kind.clone(), schema)
        })
        .collect()
});

/// The data of an agent stream's `subagent` event. Its `history` and `events` are of types other
/// operations publish.
static SUBAGENT_OF_A_STREAM: LazyLock<Value> = LazyLock::new(|| {
    let catalog: Value = serde_json::from_str(include_str!(
        "../../ish-core/schemas/operation-schemas.json"
    ))
    .expect("the catalog is JSON");
    let mut schema = catalog["stream_events"]["subagent"].clone();
    close(&mut schema);
    for member in ["history", "events"] {
        schema["properties"][member]["items"] = json!({"type": "object"});
    }
    schema
});

static SEEN: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(|| {
    // SAFETY: the function takes nothing and lives as long as the program.
    unsafe { libc::atexit(every_kind_was_sent) };
    Mutex::default()
});

/// Every object that lists its members takes no other one.
fn close(schema: &mut Value) {
    match schema {
        Value::Object(members) => {
            members.values_mut().for_each(close);
            if members.get("properties").is_some_and(Value::is_object)
                && matches!(
                    members.get("additionalProperties"),
                    None | Some(Value::Bool(true))
                )
            {
                members.insert("additionalProperties".into(), json!(false));
            }
        }
        Value::Array(items) => items.iter_mut().for_each(close),
        _ => {}
    }
}

fn check(kind: &str, schema: &Value, payload: &Value, from: &str) {
    let validator = jsonschema::validator_for(schema).expect("a published schema compiles");
    let wrong: Vec<String> = validator
        .iter_errors(payload)
        .map(|error| format!("{} at `{}`", error, error.instance_path()))
        .collect();
    assert!(
        wrong.is_empty(),
        "the `{kind}` event {from} is not of its published type: {wrong:?}: {payload}"
    );
}

/// A test's made-up payload, with what its published type requires and the test says nothing about.
fn whole(kind: &str, mut payload: Value) -> Value {
    let Some(schema) = PUBLISHED.get(kind) else {
        return payload;
    };
    let required = schema["required"].as_array().into_iter().flatten();
    for name in required.filter_map(Value::as_str) {
        let mut wanted = &schema["properties"][name];
        if let Some(referred) = wanted["$ref"].as_str() {
            wanted = &schema["$defs"][referred.trim_start_matches("#/$defs/")];
        }
        let nullable = wanted["type"]
            .as_array()
            .is_some_and(|types| types.contains(&json!("null")));
        let value = match (wanted["enum"].get(0), wanted["type"].as_str()) {
            _ if nullable => Value::Null,
            (Some(first), _) => first.clone(),
            (_, Some("array")) => json!([]),
            (_, Some("boolean")) => json!(false),
            (_, Some("integer" | "number")) => json!(0),
            (_, Some("object")) => json!({}),
            _ => json!(""),
        };
        if let Some(members) = payload.as_object_mut() {
            members.entry(name).or_insert(value);
        }
    }
    payload
}

impl crate::session::Session {
    /// [`Self::emit`] for a test that says only the members it is about.
    pub(crate) fn emit_made_up(&self, kind: &str, payload: Value) -> CoreEvent {
        self.emit(kind, whole(kind, payload))
    }
}

/// An event of a session.
pub(crate) fn session(event: &CoreEvent) {
    // a kind of a test's own
    if event.kind.starts_with("x_") {
        return;
    }
    let schema = PUBLISHED
        .get(&event.kind)
        .unwrap_or_else(|| panic!("the event kind `{}` has no published type", event.kind));
    check(&event.kind, schema, &event.payload, "of a session");
    SEEN.lock().insert(event.kind.clone());
}

/// An event of an agent stream, as the loop sends it.
pub(crate) fn stream(event: &StreamEvent) {
    let kind = event.event_type.as_str();
    if kind == "subagent" {
        check(
            kind,
            &SUBAGENT_OF_A_STREAM,
            &event.data,
            "of an agent stream",
        );
        return;
    }
    if UNPUBLISHED_IN_A_STREAM.contains(&kind) {
        return;
    }
    let mut schema = PUBLISHED
        .get(kind)
        .unwrap_or_else(|| panic!("the stream event `{kind}` has no published type"))
        .clone();
    if let Some((_, added)) = ADDED_BY_A_SESSION.iter().find(|(name, _)| *name == kind) {
        if let Some(required) = schema["required"].as_array_mut() {
            required.retain(|name| !added.contains(&name.as_str().unwrap_or_default()));
        }
    }
    if kind == "compaction_started" {
        schema["properties"][COMPACTION_STARTED_OF_A_STREAM] =
            json!({"type": "integer", "minimum": 0});
    }
    check(kind, &schema, &event.data, "of an agent stream");
}

/// When the whole suite ran, every published kind was sent by some test or is listed with why not.
extern "C" fn every_kind_was_sent() {
    let filtered = std::env::args().skip(1).any(|argument| {
        !argument.starts_with('-') || argument == "--exact" || argument.starts_with("--skip")
    });
    if filtered {
        return;
    }
    let seen = SEEN.lock();
    let listed = |kind: &str| NOT_SENT.iter().any(|(name, _)| *name == kind);
    let unsent: Vec<&String> = PUBLISHED
        .keys()
        .filter(|kind| !seen.contains(*kind) && !listed(kind))
        .collect();
    let sent_after_all: Vec<&str> = NOT_SENT
        .iter()
        .filter(|(kind, _)| seen.contains(*kind))
        .map(|(kind, _)| *kind)
        .collect();
    if !unsent.is_empty() || !sent_after_all.is_empty() {
        eprintln!(
            "event kinds no test sent: {unsent:?}; listed as not sent but sent: {sent_after_all:?}"
        );
        std::process::abort();
    }
}

#[test]
fn a_member_the_published_type_does_not_list_is_found() {
    let open = json!({"type": "object", "properties": {"a": {"type": "object", "properties": {}}}});
    let mut closed = open.clone();
    close(&mut closed);
    assert!(jsonschema::validator_for(&open)
        .unwrap()
        .is_valid(&json!({"a": {"b": 1}, "c": 2})));
    let closed = jsonschema::validator_for(&closed).unwrap();
    assert!(!closed.is_valid(&json!({"c": 2})));
    assert!(!closed.is_valid(&json!({"a": {"b": 1}})));
}
