//! Every default the schemas state (they are the SDKs' documentation) is the one Rust applies: the settings of a run
//! are compared with `agent.configuration` of an agent that sets nothing, those of `model.decide` with a new client.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_core::ffi::ish_invoke_json;
use serde_json::{json, Map, Value};

fn schemas() -> Value {
    serde_json::from_str(include_str!("../schemas/operation-schemas.json")).unwrap()
}

/// The number, or on/off, that a description states: `... the Rust default (30)`.
fn stated(description: &str) -> Option<Value> {
    let start = ["Rust default (", "Default "]
        .iter()
        .find_map(|lead| Some(description.find(lead)? + lead.len()))?;
    let rest = &description[start..];
    let word: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect();
    let word = word.trim_end_matches('.');
    if let Some(mebibytes) = rest[word.len()..]
        .starts_with(" MiB")
        .then(|| word.parse::<u64>().ok())
        .flatten()
    {
        return Some(json!(mebibytes * 1024 * 1024));
    }
    match word {
        "on" => Some(json!(true)),
        "off" => Some(json!(false)),
        number => number.parse::<f64>().ok().map(|n| json!(n)),
    }
}

fn same(stated: &Value, real: &Value) -> bool {
    // a limit that is off is resolved as null
    if *stated == json!(false) && real.is_null() {
        return true;
    }
    let (a, b) = (stated, real);
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

/// Every default the members of `properties` state, as `default` or in words, checked against `resolved`. Returns the
/// members that state one and that `resolved` does not know.
fn check(
    place: &str,
    properties: &Map<String, Value>,
    resolved: impl Fn(&str) -> Option<Value>,
) -> Vec<String> {
    let mut unknown = Vec::new();
    for (name, schema) in properties {
        let words = schema["description"].as_str().and_then(stated);
        let member = schema.get("default").cloned();
        let claims: Vec<Value> = member.into_iter().chain(words).collect();
        if claims.is_empty() {
            continue;
        }
        let Some(real) = resolved(name) else {
            unknown.push(name.clone());
            continue;
        };
        for claim in claims {
            assert!(
                same(&claim, &real),
                "{place}.{name}: the schema states {claim}, Rust applies {real}"
            );
        }
    }
    unknown
}

fn configuration(options: Value) -> Value {
    let reply: Value = serde_json::from_str(&ish_invoke_json(
        "agent.configuration",
        &json!({"agent": options}).to_string(),
    ))
    .unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    reply["data"].clone()
}

#[test]
fn the_defaults_the_schemas_state_for_a_run_are_the_ones_rust_applies() {
    let schemas = schemas();
    let request = &schemas["operations"]["agent.run"]["request_schema"];
    let run = configuration(json!({}));
    let unknown = check(
        "agent.run",
        request["properties"].as_object().unwrap(),
        |name| run.get(name).cloned(),
    );
    // Not settings of the resolved configuration: what the run is given, and switches of the host's side.
    let given = [
        "sovereign",
        "speculative_gate",
        "pass_by_reference",
        "user_prompt",
        "prompt_cost_per_million_tokens",
        "completion_cost_per_million_tokens",
        "tool_errors",
        "skip_rust_deref",
        "sanitize_literal_arguments",
        "artifact_barrier",
        "max_artifact_retries",
        "resume_checkpoint",
        "instructions",
        "max_skill_prompt_items",
        "web",
    ];
    assert_eq!(
        unknown, given,
        "a new setting belongs in agent.configuration"
    );

    let model = &run["models"][0];
    // Its description states the default of Anthropic models.
    let anthropic = configuration(json!({"model_config": {
        "provider": "anthropic", "name": "claude-sonnet-4-5", "api_key": "k",
    }}));
    let path = |name: &str| match name {
        "connect_timeout" => Some("/timeouts/connect"),
        "headers_timeout" => Some("/timeouts/headers"),
        "idle_timeout" => Some("/timeouts/idle"),
        "retry_backoff_base" => Some("/retries/backoff_base"),
        "retry_backoff_max" => Some("/retries/backoff_max"),
        "retry_attempts" => Some("/retries/attempts"),
        "preserve_thinking" => Some("/preserve_thinking"),
        "sse_max_line_bytes" => Some("/sse_max_line_bytes"),
        "name" => Some("/name"),
        _ => None,
    };
    let unknown = check(
        "ModelConfig",
        request["$defs"]["ModelConfig"]["properties"]
            .as_object()
            .unwrap(),
        |name| match name {
            "anthropic_prompt_caching" => anthropic["models"][0].get(name).cloned(),
            name => model.pointer(path(name)?).cloned(),
        },
    );
    assert_eq!(unknown, Vec::<String>::new());
}

/// Each schema that repeats a transport setting of a provider model states the same default.
#[test]
fn every_copy_of_a_transport_setting_states_its_default() {
    let run = configuration(json!({}));
    let model = &run["models"][0];
    let known = [
        ("headers_timeout", model["timeouts"]["headers"].clone()),
        ("idle_timeout", model["timeouts"]["idle"].clone()),
        ("connect_timeout", model["timeouts"]["connect"].clone()),
        (
            "retry_backoff_base",
            model["retries"]["backoff_base"].clone(),
        ),
        ("retry_backoff_max", model["retries"]["backoff_max"].clone()),
    ];
    fn walk(value: &Value, known: &[(&str, Value)], place: &str, checked: &mut usize) {
        match value {
            Value::Object(members) => {
                if let Some(properties) = members.get("properties").and_then(Value::as_object) {
                    let only: Map<String, Value> = properties
                        .iter()
                        .filter(|(name, _)| known.iter().any(|(k, _)| k == name))
                        .map(|(name, schema)| (name.clone(), schema.clone()))
                        .collect();
                    *checked += only.len();
                    check(place, &only, |name| {
                        known
                            .iter()
                            .find(|(k, _)| *k == name)
                            .map(|(_, v)| v.clone())
                    });
                }
                for (name, member) in members {
                    walk(member, known, &format!("{place}/{name}"), checked);
                }
            }
            Value::Array(items) => items
                .iter()
                .for_each(|item| walk(item, known, place, checked)),
            _ => {}
        }
    }
    let mut checked = 0;
    walk(&schemas()["operations"], &known, "", &mut checked);
    assert!(checked >= 5, "{checked}");
}

#[test]
fn the_defaults_the_schema_states_for_model_decide_are_the_ones_rust_applies() {
    let client =
        ish_models::decisions::DecisionsClient::new("openai".into(), "m".into(), None, "k".into());
    let schemas = schemas();
    let properties = &schemas["operations"]["model.decide"]["request_schema"]["properties"];
    let unknown = check("model.decide", properties.as_object().unwrap(), |name| {
        Some(match name {
            "timeout" => json!(client.timeout.as_secs_f64()),
            "retry_attempts" => json!(client.retry_attempts),
            "max_tokens" => json!(client.max_tokens),
            "connect_timeout" => json!(client.transport.connect_timeout()),
            "headers_timeout" => json!(client.transport.headers_timeout().as_secs_f64()),
            "idle_timeout" => json!(client.transport.idle_timeout().as_secs_f64()),
            "retry_backoff_base" => json!(client.transport.backoff_base()),
            "retry_backoff_max" => json!(client.transport.backoff_max()),
            _ => return None,
        })
    });
    // `preserve_thinking` is refused when true; the others are the call's own values.
    assert_eq!(
        unknown,
        ["preserve_thinking", "provider", "model", "api_key"]
    );
}

#[test]
fn a_wrong_default_is_found() {
    let one = |schema: Value| {
        let properties = json!({ "wait": schema }).as_object().unwrap().clone();
        std::panic::catch_unwind(|| check("t", &properties, |_| Some(json!(1.0)))).is_err()
    };
    assert!(one(json!({"default": 0.5})));
    assert!(one(
        json!({"description": "omitted/null keeps the Rust default (0.5)."})
    ));
    assert!(!one(
        json!({"default": 1, "description": "omitted/null keeps the Rust default (1)."})
    ));
}
