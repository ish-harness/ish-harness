//! A model configuration, or an entry of its cascade, that is not what it must be is refused on every way into
//! Rust. Read as an object with nothing set, it would name the default model of the default provider.

use super::ish_invoke_json_from_host;
use super::sessions_tests::{agent as sessions_agent, data, run_turn, store, Model};
use serde_json::{json, Value};

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json_from_host(op, &payload.to_string())).unwrap()
}

/// Model configurations that are refused: the code, and what the error says, of the member `at`.
fn refused(at: &str) -> Vec<(Value, &'static str, String)> {
    let kind = |value: Value, says: &str| (value, "invalid_type", format!("{at}{says}"));
    let argument = |value: Value, says: &str| (value, "invalid_argument", format!("{at}{says}"));
    let entry = ".providers[0] must be an object";
    vec![
        kind(json!({"providers": ["anthropic:claude-sonnet"]}), entry),
        kind(json!({"providers": [123]}), entry),
        kind(json!({"providers": [null]}), entry),
        argument(
            json!({"providers": [{"providers": ["x"]}]}),
            ".providers[0].providers: a cascade member cannot itself be a cascade",
        ),
        kind(json!({"providers": "bad"}), ".providers must be an array"),
        argument(json!({"providers": []}), ".providers must not be empty"),
    ]
}

#[track_caller]
fn assert_refused(op: &str, payload: Value, code: &str, says: &str) {
    let out = call(op, payload.clone());
    assert_eq!(out["ok"], false, "{op} {payload}: {out}");
    assert_eq!(out["code"], code, "{op} {payload}: {out}");
    let error = out["error"].as_str().unwrap();
    assert!(error.contains(says), "{op} {payload}: {out}");
    // the value is never repeated: it can hold a key
    assert!(!error.contains("claude"), "{out}");
}

#[test]
fn an_agents_configuration_and_a_run_refuse_a_wrong_cascade() {
    for (config, code, says) in refused("model_config") {
        assert_refused(
            "agent.configuration",
            json!({"agent": {"model_config": config}}),
            code,
            &says,
        );
        assert_refused(
            "agent.run",
            json!({"user_prompt": "hi", "model_config": config}),
            code,
            &says,
        );
    }
}

#[test]
fn model_generate_refuses_a_wrong_cascade() {
    for (config, code, says) in refused("model_config") {
        assert_refused(
            "model.generate",
            json!({"prompt": "hi", "model_config": config}),
            code,
            &says,
        );
    }
}

#[test]
fn a_session_refuses_a_wrong_cascade() {
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    for (config, code, says) in refused("model_config") {
        let agent = json!({"model_config": config, "persistence_handle": persistence});
        assert_refused("session.start", json!({"agent": agent}), code, &says);
    }
}

#[test]
fn a_subagent_and_a_draft_refuse_a_wrong_model() {
    let good = json!({"name": "m", "base_url": "http://127.0.0.1:1", "api_key": "k"});
    let mut cases = Vec::new();
    for (config, code, says) in refused("subagents[0].model") {
        let subagents = json!([{"name": "c", "model": config}]);
        cases.push((json!({"subagents": subagents}), code, says));
    }
    for (config, code, says) in refused("speculative_draft_model") {
        cases.push((json!({"speculative_draft_model": config}), code, says));
    }
    for wrong in [json!(5), json!(["x"]), json!(true)] {
        cases.push((
            json!({"subagents": [{"name": "c", "model": wrong}]}),
            "invalid_type",
            "subagents[0].model must be a string or an object".into(),
        ));
        cases.push((
            json!({"speculative_draft_model": wrong}),
            "invalid_type",
            "speculative_draft_model must be a string or an object".into(),
        ));
    }
    for (members, code, says) in cases {
        let mut run = json!({"user_prompt": "hi", "model_config": good});
        let members = members.as_object().unwrap().clone();
        run.as_object_mut().unwrap().extend(members);
        assert_refused("agent.run", run, code, &says);
    }
}

#[test]
fn an_empty_draft_cascade_is_answered_as_the_conformance_case_expects() {
    let out = call(
        "agent.run",
        json!({"user_prompt": "hi", "model_config": {"name": "m"}, "speculative_draft_model": {"providers": []}}),
    );
    assert_eq!(out["code"], "invalid_argument", "{out}");
    assert_eq!(
        out["error"], "speculative_draft_model.providers must not be empty",
        "{out}"
    );
}

#[test]
fn nothing_stands_beside_the_members_of_a_cascade() {
    let member = json!({"name": "m"});
    for (op, payload, at) in [
        (
            "agent.configuration",
            json!({"agent": {"model_config": {"providers": [member], "temperature": 1}}}),
            "model_config.temperature",
        ),
        (
            "model.generate",
            json!({"prompt": "hi", "model_config": {"providers": [member], "timeout": 1}}),
            "model_config.timeout",
        ),
        (
            "agent.run",
            json!({"user_prompt": "hi", "model_config": member,
                "speculative_draft_model": {"providers": [member], "max_output_tokens": 1}}),
            "speculative_draft_model.max_output_tokens",
        ),
        (
            "agent.run",
            json!({"user_prompt": "hi", "model_config": member,
                "subagents": [{"name": "c", "model": {"providers": [member], "name": "n"}}]}),
            "subagents[0].model.name",
        ),
        (
            "model.generate",
            json!({"prompt": "hi", "model_config": {"providers": [member], "extra": {"tag": "a"}}}),
            "model_config.extra",
        ),
    ] {
        let says = format!("{at} is not read beside providers: set it on each member");
        assert_refused(op, payload, "invalid_argument", &says);
    }
}

#[test]
fn an_extra_that_is_no_object_is_refused_for_its_type_beside_providers_too() {
    let member = json!({"name": "m"});
    for config in [
        json!({"providers": [member], "extra": "x"}),
        json!({"name": "m", "extra": "x"}),
    ] {
        let payload = json!({"prompt": "hi", "model_config": config});
        assert_refused(
            "model.generate",
            payload,
            "invalid_type",
            "extra must be an object",
        );
    }
}

/// The members of a cascade are the definition's: a session of one takes an effort, and no model.
#[test]
fn a_session_of_a_cascade_takes_a_turn_after_its_options_are_set() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let agent = cascade_agent(&model, &store(&dir));
    let opened = data("session.start", json!({"agent": agent}));
    let handle = opened["handle"].as_str().unwrap();
    assert_eq!(options(handle), ["effort", "sandbox"]);
    let effort = json!({"handle": handle, "key": "effort", "value": "low"});
    data("session.set_config", effort);
    let change = json!({"handle": handle, "key": "model", "value": "other"});
    let out = call("session.set_config", change);
    assert_eq!(out["code"], "invalid_argument", "{out}");
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("the agent's model is a cascade"),
        "{out}"
    );
    run_turn(handle, "hi");
    let requests = model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(
        requests[0].contains("\"reasoning_effort\":\"low\""),
        "{requests:?}"
    );
}

#[test]
fn a_model_chosen_before_the_agent_had_a_cascade_is_said_to_be_ignored() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let single = sessions_agent(&model, &persistence);
    let opened = data("session.start", json!({"agent": single}));
    let handle = opened["handle"].as_str().unwrap().to_string();
    let change = json!({"handle": handle, "key": "model", "value": "other"});
    data("session.set_config", change);
    let id = opened["session_id"].clone();
    data("handle.close", json!({"handle": handle}));

    let mut agent = cascade_agent(&model, &persistence);
    agent["name"] = single["name"].clone();
    let loaded = data("session.load", json!({"agent": agent, "session_id": id}));
    let handle = loaded["handle"].as_str().unwrap();
    assert_eq!(options(handle), ["effort", "sandbox"]);
    let log = data(
        "session.events",
        json!({"handle": handle, "after_sequence": 0}),
    );
    let log = log["stream"].as_str().unwrap().to_string();
    let last = loaded["last_sequence"].as_u64().unwrap();
    let mut said = false;
    loop {
        let stream = crate::ffi::stream::behind(log.clone());
        let event = data("session.events.advance", stream)["event"].clone();
        said |= event["kind"] == "config_changed"
            && event["payload"]["key"] == "model"
            && event["payload"]["value"].is_null();
        if event.is_null() || event["sequence"].as_u64().unwrap() >= last {
            break;
        }
    }
    assert!(said, "nothing said of the ignored model");
    run_turn(handle, "hi");
    assert!(model
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .contains("\"model\":\"m\""));
}

fn cascade_agent(model: &Model, persistence: &str) -> Value {
    let member =
        json!({"provider": "openai_chat", "name": "m", "base_url": model.url, "api_key": "k"});
    json!({"model_config": {"providers": [member]}, "persistence_handle": persistence})
}

fn options(handle: &str) -> Vec<String> {
    let listed = data("session.config", json!({"handle": handle}));
    let listed = listed["options"].as_array().unwrap().iter();
    let keys = listed.filter_map(|option| option["key"].as_str());
    keys.filter(|key| ["model", "effort", "sandbox"].contains(key))
        .map(str::to_string)
        .collect()
}

#[test]
fn a_prefixed_draft_string_is_split_before_it_is_read() {
    let request =
        json!({"model": "anthropic:claude-x", "speculative_draft_model": "anthropic:claude-y"});
    let normalized = super::normalize_agent_request(&request).unwrap();
    assert_eq!(
        normalized["speculative_draft_model"],
        json!({"name": "claude-y", "provider": "anthropic"})
    );
}

#[test]
fn a_cascade_being_built_names_the_member() {
    assert_refused(
        "model.cascade.normalize",
        json!({"providers": [{"model": "m"}, "anthropic:claude-sonnet"]}),
        "invalid_type",
        "providers[1] must be an object",
    );
}

#[test]
fn a_model_configuration_that_is_no_object_is_refused() {
    for wrong in [json!("bad"), json!(123), json!(["x"])] {
        for (op, payload) in [
            (
                "agent.configuration",
                json!({"agent": {"model_config": wrong}}),
            ),
            (
                "model.generate",
                json!({"prompt": "hi", "model_config": wrong}),
            ),
        ] {
            let out = call(op, payload);
            assert_eq!(out["code"], "invalid_type", "{op} {wrong}: {out}");
        }
    }
}
