//! An unknown key of a model configuration given as a plain object is refused, on every way into Rust.

use super::host_argument_checks::model_config_members;
use super::ish_invoke_json_from_host;
use super::sessions_tests::store;
use serde_json::{json, Value};

const REFUSED: &str = "unknown option 'modle'; options are [";

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json_from_host(op, &payload.to_string())).unwrap()
}

/// The words and the code the typed form answers for the same key.
fn typed_form() -> Value {
    call(
        "host.options.validate",
        json!({"kind": "model_config", "options": ["modle"]}),
    )
}

fn assert_refused_as_typed(op: &str, payload: Value) {
    let out = call(op, payload);
    let typed = typed_form();
    assert_eq!(out["ok"], false, "{op}: {out}");
    assert_eq!(out["code"], "invalid_argument", "{op}: {out}");
    assert_eq!(out["error"], typed["error"], "{op}: {out}");
    assert!(out["error"].as_str().unwrap().starts_with(REFUSED), "{out}");
}

/// A Rust-served configuration that would otherwise be taken.
fn good() -> Value {
    json!({"provider": "openai_chat", "name": "m", "base_url": "http://127.0.0.1:1", "api_key": "k"})
}

#[test]
fn a_run_refuses_an_unknown_key() {
    assert_refused_as_typed(
        "agent.run",
        json!({"user_prompt": "hi", "model_config": {"modle": 1}}),
    );
}

#[test]
fn a_cascade_member_of_a_run_refuses_an_unknown_key() {
    let mut member = good();
    member["modle"] = json!(1);
    assert_refused_as_typed(
        "agent.run",
        json!({"user_prompt": "hi", "model_config": {"providers": [member]}}),
    );
}

#[test]
fn a_subagent_at_any_depth_refuses_an_unknown_key() {
    let child = json!({"name": "c", "model": {"modle": 1}});
    for subagents in [
        json!([child.clone()]),
        json!([{"name": "p", "subagents": [child]}]),
    ] {
        assert_refused_as_typed(
            "agent.run",
            json!({"user_prompt": "hi", "model_config": good(), "subagents": subagents}),
        );
    }
    assert_refused_as_typed(
        "subagent.definition.normalize",
        json!({"definition": {"name": "c", "model": {"modle": 1}}}),
    );
}

#[test]
fn a_draft_model_refuses_an_unknown_key() {
    assert_refused_as_typed(
        "agent.run",
        json!({"user_prompt": "hi", "model_config": good(), "speculative_draft_model": {"modle": 1}}),
    );
}

#[test]
fn model_generate_refuses_an_unknown_key() {
    assert_refused_as_typed(
        "model.generate",
        json!({"prompt": "hi", "model_config": {"modle": 1}}),
    );
}

#[test]
fn a_cascade_being_built_refuses_an_unknown_key() {
    assert_refused_as_typed(
        "model.cascade.normalize",
        json!({"providers": [{"model": "m", "modle": 1}]}),
    );
}

#[test]
fn an_agents_configuration_and_its_sessions_refuse_an_unknown_key() {
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = json!({"model_config": {"modle": 1}, "persistence_handle": persistence});
    for op in ["agent.configuration", "session.start", "session.list"] {
        assert_refused_as_typed(op, json!({"agent": agent}));
    }
}

#[test]
fn a_key_of_extra_is_not_an_unknown_member() {
    let mut config = json!({"name": "m", "extra": {"x_vendor": 1}});
    model_config_members("agent.run", "request.model_config", &mut config, true).unwrap();
    assert_eq!(config, json!({"name": "m", "x_vendor": 1}));
}

#[test]
fn an_extra_key_that_names_a_member_is_refused() {
    for (key, value) in [("temperature", json!(1)), ("model", json!("other"))] {
        let out = call(
            "model.generate",
            json!({"prompt": "hi", "model_config": {"name": "m", "extra": {key: value}}}),
        );
        assert_eq!(out["code"], "invalid_argument", "{out}");
        assert_eq!(
            out["error"],
            format!("model.generate extra member '{key}' collides with the member '{key}' of request.model_config")
        );
    }
}

#[test]
fn the_options_of_a_host_model_provider_are_its_own() {
    let mut config = json!({"modle": 1, "extra": {"x_vendor": 1}});
    model_config_members("agent.run", "request.model_config", &mut config, false).unwrap();
    assert_eq!(config, json!({"modle": 1, "x_vendor": 1}));
}

/// The keys that `code` reads from a model configuration, by the forms `ish_models` reads them in.
fn keys_read(code: &str) -> std::collections::BTreeSet<String> {
    let code: String = code.split_whitespace().collect();
    ["config.get(\"", "(config,\"", "seconds(\""]
        .iter()
        .flat_map(|read| code.split(read).skip(1))
        .filter_map(|after| after.split_once('"'))
        .map(|(key, _)| key.to_string())
        .collect()
}

#[test]
fn every_key_rust_reads_from_a_model_configuration_is_a_member_and_every_member_is_read() {
    let models = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../ish-models/src");
    let source = |file: &str| std::fs::read_to_string(models.join(file)).unwrap();
    let until = |text: &str, end: &str| text[..text.find(end).expect(end)].to_string();
    let config = source("config.rs");
    let mut read = keys_read(&until(&config, "\n#[cfg(test)]"));
    let transport = source("transport.rs");
    let from = transport.find("pub fn from_config(").expect("from_config");
    read.extend(keys_read(&until(&transport[from..], "\n    }\n")));
    // another spelling of `name`, which is no member
    assert!(read.remove("model"), "{read:?}");
    for schema in [
        "/operations/model.config/response_schema/$defs/ModelConfig/properties",
        "/operations/agent.run/request_schema/$defs/ModelConfig/properties",
    ] {
        let members = super::abi_operation_schemas().pointer(schema);
        let members = members.and_then(Value::as_object).expect(schema);
        let members = members.keys().cloned().collect();
        assert_eq!(read, members, "{schema}");
    }
}

#[test]
fn a_plain_configuration_takes_the_context_window_of_its_model() {
    let mut given = good();
    given["context_window_tokens"] = json!(32_768);
    model_config_members("agent.run", "model_config", &mut given, true).unwrap();
    given["context_window_tokens"] = json!(3);
    let out = call(
        "model.generate",
        json!({"prompt": "hi", "model_config": given}),
    );
    assert_eq!(out["ok"], false, "{out}");
    let error = out["error"].as_str().unwrap();
    assert!(
        error.contains("context_window_tokens must be at least 4"),
        "{error}"
    );
}
