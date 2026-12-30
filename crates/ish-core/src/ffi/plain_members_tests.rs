//! A member the description renders `plain` is not sent by some SDKs while it holds its zero value, so Rust must read
//! the zero value exactly as it reads no member, or refuse it where leaving the member out permits nothing the zero value
//! would not. The schema declares the second kind (`x-ish-empty-is-refused`, with what leaving it out does). This calls
//! every operation both ways: an undeclared member must answer the same, a declared one must refuse the zero value.
//!
//! Two members may be judged together (both given, or one without the other), so each plain member is also tried beside
//! each other member of the request.
//!
//! What it covers: the members of each operation's own request, with the request filled by sample values for its
//! required members and a fresh handle from `<namespace>.create` where there is one. Where that request is refused, only
//! the checks Rust makes before the refusal are compared. Not covered: members of nested values (a message inside a
//! request), members whose kind is any JSON or an enum, class members that reach Rust through another member, and the
//! operations in `NOT_CALLED`.

use super::sessions_tests::{self, Model};
use super::sse_fixtures::chat_reply;
use super::sse_fixtures::chat_tool_call_reply;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// These listen on a port, start a program, run code, or wait for something no test sends.
const NOT_CALLED: &[&str] = &[
    "control_plane.",
    "session.serve_http",
    "mcp.transport.",
    "mcp.client.open",
    "sandbox.",
    "model.",
    ".wait",
    ".next",
    "agents_md.",
];

fn call(operation: &str, payload: &Value) -> Value {
    // It serves this process's standard input until that closes: here it gets an input of its own, already closed.
    if operation == "session.serve_acp" {
        return match super::sessions::serve_acp_over(payload, tokio::io::empty(), tokio::io::sink())
        {
            Ok(data) => json!({"ok": true, "data": data}),
            Err(error) => json!({"ok": false, "error": error}),
        };
    }
    serde_json::from_str(&super::ish_invoke_json(operation, &payload.to_string()))
        .expect("an envelope")
}

fn zero(kind: &str) -> Option<Value> {
    Some(match kind {
        "string" | "bytes" => json!(""),
        "boolean" => json!(false),
        "integer" => json!(0),
        "number" => json!(0.0),
        "list" => json!([]),
        "map" | "json_object" => json!({}),
        _ => return None,
    })
}

fn sample(kind: &str) -> Value {
    match kind {
        "string" => json!("x"),
        "bytes" => json!("eA=="),
        "boolean" => json!(true),
        "integer" => json!(1),
        "number" => json!(1.0),
        "list" => json!([]),
        _ => json!({}),
    }
}

/// The parts of `first` that a second identical call answered identically; the rest (ids, clock readings) is `null`.
fn steady(first: &Value, second: &Value) -> Value {
    match (first, second) {
        (Value::Object(a), Value::Object(b)) => Value::Object(
            a.iter()
                .map(|(k, v)| (k.clone(), steady(v, b.get(k).unwrap_or(&Value::Null))))
                .collect::<Map<_, _>>(),
        ),
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            Value::Array(a.iter().zip(b).map(|(x, y)| steady(x, y)).collect())
        }
        _ if first == second => first.clone(),
        _ => Value::Null,
    }
}

/// `answer` with `null` wherever the steady answer has it, so the two compare only where the operation repeats itself.
fn masked(answer: &Value, like: &Value) -> Value {
    match (answer, like) {
        (_, Value::Null) => Value::Null,
        (Value::Object(a), Value::Object(b)) => Value::Object(
            a.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        b.get(k).map_or_else(|| v.clone(), |l| masked(v, l)),
                    )
                })
                .collect::<Map<_, _>>(),
        ),
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            Value::Array(a.iter().zip(b).map(|(x, y)| masked(x, y)).collect())
        }
        _ => answer.clone(),
    }
}

/// The declared members the sample requests above do not reach, and the nested ones: a request holding the empty value,
/// and what Rust's refusal of it says.
fn refusals() -> Vec<(&'static str, &'static str, Value, &'static str)> {
    let made = |operation: &str| call(operation, &json!({}))["data"]["handle"].clone();
    let message = json!({"sender": "a", "recipient": "b", "action": "go", "payload": {}, "message_id": "", "timestamp": 1.0});
    vec![
        (
            "eval.run.finish",
            "run_id",
            json!({"status": "failed", "run_id": "", "cases": [], "captures": []}),
            "persistence and run_id",
        ),
        (
            "host.value.require",
            "name",
            json!({"rule": "present", "name": ""}),
            "",
        ),
        (
            "host.state.require",
            "name",
            json!({"rule": "present", "name": ""}),
            "",
        ),
        (
            "model.config",
            "reasoning_display",
            json!({"model": "gpt-4o-mini", "reasoning_display": ""}),
            "reasoning_display",
        ),
        (
            "model.decide",
            "anthropic_version",
            json!({"model": "anthropic:claude-x", "api_key": "k", "anthropic_version": "", "text": "x", "questions": []}),
            "anthropic_version",
        ),
        (
            "model.provider.resolve",
            "provider",
            json!({"model": "gpt-4o-mini", "provider": ""}),
            "provider",
        ),
        (
            "persistence.resolve",
            "sqlite_synchronous",
            json!({"sqlite_synchronous": ""}),
            "sqlite_synchronous",
        ),
        (
            "persistence.resolve",
            "path",
            json!({"handle": made("persistence.create"), "path": ""}),
            "not both",
        ),
        (
            "server.stream_record",
            "event_type",
            json!({"format": "sse", "data": {}, "event_type": ""}),
            "event",
        ),
        (
            "a2a.message.send",
            "message/message_id",
            json!({"handle": made("a2a.create"), "message": message}),
            "message_id",
        ),
        (
            "agent.run",
            "catalog_format",
            json!({"user_prompt": "x", "skill_catalog_handle": made("skills.create"), "catalog_format": ""}),
            "catalog format",
        ),
        (
            "agent.run",
            "stream_handle",
            json!({"user_prompt": "x", "stream_handle": ""}),
            "stream",
        ),
    ]
}

/// A request of `operation` with a sample value for each required member, and a fresh handle where it has one to make.
fn sample_request(operation: &str, fields: &[Value], operations: &BTreeSet<&str>) -> Value {
    let creator = format!("{}.create", operation.split('.').next().unwrap_or_default());
    let mut payload = Map::new();
    for field in fields {
        let key = field["key"].as_str().unwrap_or_default();
        if key == "handle" && operations.contains(creator.as_str()) && operation != creator {
            let made = call(&creator, &json!({}));
            payload.insert(key.into(), made["data"]["handle"].clone());
        } else if field["required"] == true {
            let kind = field["type"]["k"].as_str().unwrap_or_default();
            payload.insert(key.into(), sample(kind));
        }
    }
    Value::Object(payload)
}

/// The `request_id` of an event that asks for an answer.
fn find_request_id(event: &Value) -> Option<String> {
    match event {
        Value::Object(members) => members
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| members.values().find_map(find_request_id)),
        _ => None,
    }
}

#[test]
fn a_plain_member_at_its_zero_value_is_read_as_no_member() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../sdks/generator/describe/api.json"
    );
    let api: Value = serde_json::from_str(&std::fs::read_to_string(path).expect("api.json"))
        .expect("api.json is JSON");
    let types = api["types"].as_object().expect("types");
    let schemas: Value = serde_json::from_str(include_str!("../../schemas/operation-schemas.json"))
        .expect("schemas");
    let requests: BTreeMap<&str, &Value> = schemas["operations"]
        .as_object()
        .expect("operations")
        .iter()
        .map(|(name, operation)| (name.as_str(), &operation["request_schema"]["properties"]))
        .collect();
    let operations: BTreeSet<&str> = requests.keys().copied().collect();
    let (mut compared, mut accepted, mut differ) = (0, 0, Vec::new());
    let mut shown = BTreeSet::new();
    for operation in &operations {
        if NOT_CALLED.iter().any(|part| operation.contains(part)) {
            continue;
        }
        let name: String = operation
            .split(['.', '_'])
            .map(|w| w[..1].to_uppercase() + &w[1..])
            .collect::<String>()
            + "Request";
        let Some(fields) = types.get(&name).and_then(|t| t["fields"].as_array()) else {
            continue;
        };
        let base = || sample_request(operation, fields, &operations);
        for field in fields {
            let kind = field["type"]["k"].as_str().unwrap_or_default();
            // a list or map declared to be a value is sent when empty, though the description renders it plain
            if field["render"] != "plain"
                || !field["host"].is_null()
                || field["empty_is_a_value"] == true
            {
                continue;
            }
            let (Some(key), Some(empty)) = (field["key"].as_str(), zero(kind)) else {
                continue;
            };
            let without = base();
            let mut with = base();
            with[key] = empty;
            let first = call(operation, &without);
            let like = steady(&first, &call(operation, &base()));
            let answer = call(operation, &with);
            compared += 1;
            accepted += usize::from(first["ok"] == true);
            let differs = masked(&answer, &like) != like;
            if requests[operation][key]["x-ish-empty-is-refused"].is_string() {
                if differs && answer["ok"] != false {
                    differ.push(format!(
                        "{operation} {key}: declared refused; absent {first}; zero {answer}"
                    ));
                } else if differs {
                    shown.insert(format!("{operation} {key}"));
                }
            } else if differs {
                differ.push(format!("{operation} {key}: absent {first}; zero {answer}"));
            }
        }
    }
    // a session whose turn is waiting at a question; its folder and model live as long as the calls
    let dir = tempfile::tempdir().expect("a folder");
    let model = Model::scripted(vec![
        chat_tool_call_reply("ask_user", &json!({"question": "Which?"})),
        chat_reply("done", 3, 2),
    ]);
    let agent = sessions_tests::agent(&model, &sessions_tests::store(&dir));
    let options = json!({"mode": "ask", "interactive": true});
    let started =
        sessions_tests::data("session.start", json!({"agent": agent, "options": options}));
    let session = started["handle"].clone();
    sessions_tests::data("session.prompt", json!({"handle": session, "text": "hi"}));
    let log = sessions_tests::data(
        "session.events",
        json!({"handle": session, "after_sequence": 0}),
    );
    let stream = log["stream"].as_str().expect("a stream").to_string();
    let request = loop {
        let next = sessions_tests::data(
            "session.events.advance",
            crate::ffi::stream::behind(stream.clone()),
        );
        assert!(!next["event"].is_null(), "no question was asked: {next}");
        if let Some(id) = find_request_id(&next["event"]) {
            break id;
        }
    };
    let declined = |member: &str, empty: Value| {
        let mut payload = json!({"handle": session, "request_id": request, "declined": true});
        payload[member] = empty;
        payload
    };
    let answers = [
        (
            "session.answer_question",
            "selected",
            declined("selected", json!([])),
            "not both",
        ),
        (
            "session.answer_question",
            "text",
            declined("text", json!("")),
            "not both",
        ),
    ];
    for (operation, key, payload, says) in refusals().into_iter().chain(answers) {
        let answer = call(operation, &payload);
        let message = answer["error"].as_str().unwrap_or_default();
        if answer["ok"] == false && message.contains(says) {
            shown.insert(format!("{operation} {key}"));
        } else {
            differ.push(format!(
                "{operation} {key}: not refused as {says:?}: {answer}"
            ));
        }
    }
    for (operation, properties) in &requests {
        for (key, member) in properties.as_object().into_iter().flatten() {
            if member["x-ish-empty-is-refused"].is_string()
                && !shown.contains(&format!("{operation} {key}"))
            {
                differ.push(format!(
                    "{operation} {key}: declared refused, and no case shows it"
                ));
            }
        }
    }
    println!("plain members compared: {compared}, {accepted} of them on an accepted request");
    assert!(accepted > 0, "no operation accepted its sample request");
    assert!(
        differ.is_empty(),
        "plain members Rust reads apart from none:\n{}",
        differ.join("\n")
    );
}

/// Standard input is read until the client closes it, so nothing may be read for a request that is refused.
#[test]
fn serve_acp_refuses_a_wrong_argument_before_it_reads() {
    for (request, says) in [
        (json!({"agent": 5}), "agent must be an object"),
        (json!({"agent": "x"}), "agent must be an object"),
        (
            json!({"agent": {}, "agent_host": 5}),
            "agent_host must be a string",
        ),
    ] {
        let answer = call("session.serve_acp", &request);
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(error.contains(says), "{request}: {answer}");
        let host = super::ish_invoke_json_from_host("session.serve_acp", &request.to_string());
        let host: Value = serde_json::from_str(&host).expect("an envelope");
        assert_eq!(host["ok"], false, "{request}: {host}");
    }
}

/// A second member whose kind does not say what it takes: a value Rust accepts.
fn second_sample(operation: &str, key: &str) -> Option<Value> {
    let creator = match key {
        "blob_table_handle" => Some("data.blob.create"),
        "object_table_handle" => Some("data.object.create"),
        "persistence_handle" => Some("persistence.create"),
        "data_policy_handle" => Some("data_policy.create"),
        "secret_masker_handle" => Some("security.masker.create"),
        "skill_catalog_handle" => Some("skills.create"),
        "context_handle" => Some("context.create"),
        "memory_handle" => Some("memory.create"),
        "plan_handle" => Some("plan.create"),
        "event_bus_handle" => Some("events.create"),
        _ => None,
    };
    if let Some(creator) = creator {
        return Some(call(creator, &json!({}))["data"]["handle"].clone());
    }
    Some(match key {
        "trace_context" => json!({"traceparent": TRACEPARENT}),
        "mode" if operation.starts_with("persistence.") => json!("memory"),
        "mode" if operation.starts_with("session.") => json!("ask"),
        "mode" | "trace_export_data" => json!("digest"),
        "default_mode" => json!("allow"),
        "sqlite_synchronous" => json!("FULL"),
        "overflow_policy" => json!("block"),
        "forced_backend" => json!("software-scalar"),
        "grammar" => json!("mqtt"),
        "preset" if operation.starts_with("otel.") => json!("generic"),
        "max_turns" | "model_timeout_override" => json!(1),
        // a setting of the whole process: any other number would limit what the tests beside this one may send
        "max_in_flight" => json!(16),
        "context_window_tokens" => json!(8000),
        // a short random id repeats by chance, and would not be taken for random
        "hex_chars" => json!(32),
        "opaque_paths" => json!([["a"]]),
        "events" => json!(["before_model"]),
        "entity_types" => json!(["agent"]),
        "stage" => json!("input"),
        "kind" => json!("generic"),
        _ => return None,
    })
}

const TRACEPARENT: &str = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01";

/// Values of a second member `key`; a text is a path inside `folder`, where an operation may make a file of it.
fn second_values(
    operation: &str,
    key: &str,
    kind: &str,
    model: &Value,
    folder: &std::path::Path,
) -> Vec<Value> {
    if let Some(value) = second_sample(operation, key) {
        return vec![value];
    }
    match (key, kind) {
        ("model_config", _) => vec![model.clone()],
        (_, "string") => vec![json!(folder.join("x"))],
        (_, "boolean") => vec![json!(true), json!(false)],
        (_, "list") => vec![json!([]), json!(["x"])],
        _ => vec![sample(kind)],
    }
}

/// What the sample request of `operation` needs beyond a value of each required member's kind to be accepted.
fn accepted_members(operation: &str, model: &Value, folder: &std::path::Path) -> Value {
    let made = |creator: &str| call(creator, &json!({}))["data"]["handle"].clone();
    match operation {
        "agent.run" => json!({"model_config": model}),
        "eval.case" => json!({"case": {"id": "c"}, "content": "x"}),
        "async_job.format" => json!({"action": "cancelled"}),
        "trace.context.parse" => json!({"traceparent": TRACEPARENT}),
        "trace.context.child" => json!({"parent": {"traceparent": TRACEPARENT}}),
        "agent.stream.advance" | "agent.stream.close" => {
            json!({"handle": call("agent.stream.open", &json!({}))["data"]["stream"]})
        }
        "model.config" => json!({"model": "m"}),
        "model.provider.normalize" => json!({"provider": "openai_chat"}),
        "server.response_plan" => json!({"status": 200}),
        "eval.run.finish" => json!({"status": "failed", "cases": [], "captures": []}),
        "workflow.run_step" => {
            json!({"handle": made("persistence.create"), "operation": "id.generate"})
        }
        "security.masker.unmask_nested" | "security.masker.unmask_nested_host" => {
            json!({"handle": made("security.masker.create")})
        }
        "data_policy.engine.unmask" => json!({"masker_handle": made("security.masker.create")}),
        "session.start" => json!({}),
        name if name.starts_with("session.") && !name.starts_with("session.serve") => {
            let persistence = folder.join(format!("{}.db", uuid::Uuid::new_v4()));
            let agent = json!({"model_config": model,
                               "persistence_handle": call("persistence.create",
                                                          &json!({"path": persistence}))["data"]["handle"]});
            let opened = call("session.start", &json!({ "agent": agent }));
            json!({"handle": opened["data"]["handle"]})
        }
        name if name.starts_with("workflow.graph.") && name != "workflow.graph.create" => {
            json!({"handle": made("workflow.graph.create")})
        }
        "workflow.reconcile_claim"
        | "workflow.reject"
        | "workflow.callback_step.prepare"
        | "workflow.callback_step.finish"
        | "approval.resume.begin"
        | "approval.resume.inspect"
        | "approval.resume.settle"
        | "approval.resume.finish"
        | "approval.resume.persist_reapproval"
        | "approval.resume.session.begin" => json!({"handle": made("persistence.create")}),
        _ => json!({}),
    }
}

#[test]
fn a_plain_member_beside_a_second_member_is_read_as_no_member() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../sdks/generator/describe/api.json"
    );
    let api: Value = serde_json::from_str(&std::fs::read_to_string(path).expect("api.json"))
        .expect("api.json is JSON");
    let schemas: Value = serde_json::from_str(include_str!("../../schemas/operation-schemas.json"))
        .expect("schemas");
    let requests = schemas["operations"].as_object().expect("operations");
    let operations: BTreeSet<&str> = requests.keys().map(String::as_str).collect();
    let folder = tempfile::tempdir().expect("a folder");
    let stub = Model::new("ok");
    let model = json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k",
                       "retry_attempts": 0});
    // each pair once, and those a request that was accepted shows: a refused one answers the same for every pair
    let (mut compared, mut proved, mut differ) = (BTreeSet::new(), BTreeSet::new(), Vec::new());
    for operation in &operations {
        // (the model operations that have plain members are refused before they call anything)
        let called = [
            "model.config",
            "model.decide",
            "model.provider.normalize",
            "model.provider.resolve",
            "sandbox.process.format",
        ]
        .contains(operation)
            || !NOT_CALLED.iter().any(|part| operation.contains(part));
        let name: String = operation
            .split(['.', '_'])
            .map(|w| w[..1].to_uppercase() + &w[1..])
            .collect::<String>()
            + "Request";
        let Some(fields) = api["types"][&name]["fields"].as_array().filter(|_| called) else {
            continue;
        };
        for second in fields {
            let q = second["key"].as_str().unwrap_or_default();
            if !second["host"].is_null() || second["required"] == true || q == "handle" {
                continue;
            }
            let kind = second["type"]["k"].as_str().unwrap_or_default();
            for value in second_values(operation, q, kind, &model, folder.path()) {
                let beside = || {
                    let mut payload = sample_request(operation, fields, &operations);
                    let more = accepted_members(operation, &model, folder.path());
                    for (name, value) in more.as_object().into_iter().flatten() {
                        payload[name] = value.clone();
                    }
                    payload[q] = value.clone();
                    payload
                };
                let first = call(operation, &beside());
                let like = steady(&first, &call(operation, &beside()));
                for field in fields {
                    let kind = field["type"]["k"].as_str().unwrap_or_default();
                    let plain = field["render"] == "plain"
                        && field["host"].is_null()
                        && field["empty_is_a_value"] != true;
                    let key = field["key"].as_str().unwrap_or_default();
                    let Some(empty) = zero(kind).filter(|_| plain && key != q) else {
                        continue;
                    };
                    let mut payload = beside();
                    payload[key] = empty;
                    let answer = call(operation, &payload);
                    let pair = (*operation, key.to_string(), q.to_string());
                    if first["ok"] == true {
                        proved.insert(pair.clone());
                    }
                    compared.insert(pair);
                    let declared = &requests[*operation]["request_schema"]["properties"][key]
                        ["x-ish-empty-is-refused"];
                    let refused = declared.is_string() && answer["ok"] == false;
                    if masked(&answer, &like) != like && !refused {
                        differ.push(format!(
                            "{operation} {key} beside {q}={value}: absent {first}; zero {answer}"
                        ));
                    }
                }
            }
        }
    }
    let mut unproved: BTreeMap<&str, usize> = BTreeMap::new();
    for pair in compared.difference(&proved) {
        *unproved.entry(pair.0).or_default() += 1;
    }
    println!(
        "plain members compared beside a second one: {}, {} of them on an accepted request; unproved: {unproved:?}",
        compared.len(),
        proved.len()
    );
    // (1784 of them now; the rest need a claim, a job, a stored entry or an open session first)
    assert!(
        proved.len() >= 1750,
        "too few pairs are compared on an accepted request: {}",
        proved.len()
    );
    let limit = call("server.configure_webhooks", &json!({}))["data"]["max_in_flight"].clone();
    assert_eq!(limit, 16, "a sweep left a setting of the process changed");
    assert!(
        differ.is_empty(),
        "plain members Rust reads apart from none beside another:\n{}",
        differ.join("\n")
    );
}
