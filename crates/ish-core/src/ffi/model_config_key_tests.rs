//! An unknown key of a model configuration given as a plain object is refused, on every way into Rust.

use super::host_argument_checks::model_config_members;
use super::ish_invoke_json_from_host;
use super::sessions_tests::{store, Model};
use super::sse_fixtures::{chat_reply, chat_tool_call_reply};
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
    assert_eq!(config, json!({"name": "m", "extra": {"x_vendor": 1}}));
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

/// The members of the `extra` the tests below give: a plain value, a nested one and a null, all as given.
fn extra() -> Value {
    json!({"x_vendor": 1, "x_nested": {"a": [true, null]}, "x_null": null, "x_empty": ""})
}

/// A configuration of `provider` served by `model`, with [`extra`].
fn served(provider: &str, model: &Model) -> Value {
    json!({"provider": provider, "name": "fixture", "base_url": model.url, "api_key": "fixture", "extra": extra()})
}

/// The body of the first request `model` received.
fn sent(model: &Model) -> Value {
    let requests = model.requests.lock().unwrap();
    let request = requests.first().expect("no request reached the model");
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    serde_json::from_str(body).unwrap()
}

fn assert_carries_extra(body: &Value) {
    for (key, value) in extra().as_object().unwrap() {
        assert_eq!(body.get(key), Some(value), "{key} in {body}");
    }
    assert!(body.get("extra").is_none(), "{body}");
}

fn done() -> Model {
    Model::scripted(vec![chat_reply("done", 3, 2)])
}

#[test]
fn every_protocol_sends_the_members_of_extra() {
    // The fixture answers as the chat protocol does: the other protocols fail on the answer, after the request.
    for provider in ["openai_chat", "openai_responses", "anthropic", "gemini"] {
        let model = done();
        call(
            "model.generate",
            json!({"prompt": "hi", "model_config": served(provider, &model)}),
        );
        assert_carries_extra(&sent(&model));
    }
}

#[test]
fn a_run_and_its_cascade_members_send_the_members_of_extra() {
    for cascade in [false, true] {
        let model = done();
        let mut config = served("openai_chat", &model);
        if cascade {
            // an empty one beside the providers says nothing
            config = json!({"providers": [config], "extra": {}});
        }
        let out = call(
            "agent.run",
            json!({"user_prompt": "hi", "model_config": config}),
        );
        assert_eq!(out["ok"], true, "{out}");
        assert_carries_extra(&sent(&model));
    }
}

#[test]
fn a_streamed_turn_of_a_session_sends_the_members_of_extra() {
    let dir = tempfile::tempdir().unwrap();
    let model = done();
    let agent = json!({
        "model_config": served("openai_chat", &model),
        "persistence_handle": store(&dir),
    });
    let opened = call("session.start", json!({"agent": agent}));
    let session = opened["data"]["handle"].clone();
    let turn = call("session.prompt", json!({"handle": session, "text": "go"}));
    let stream = turn["data"]["stream"].as_str().unwrap();
    while !call("agent.stream.advance", super::stream::behind(stream))["data"]["event"].is_null() {}
    assert_carries_extra(&sent(&model));
    call("handle.close", json!({"handle": session}));
}

#[test]
fn a_subagent_sends_the_members_of_its_own_extra() {
    let child = done();
    let parent = Model::scripted(vec![
        chat_tool_call_reply("task", &json!({"subagent_name": "c", "prompt": "go"})),
        chat_reply("done", 3, 2),
    ]);
    let mut config = served("openai_chat", &parent);
    config.as_object_mut().unwrap().remove("extra");
    let out = call(
        "agent.run",
        json!({
            "user_prompt": "hi",
            "model_config": config,
            "subagents": [{"name": "c", "description": "d", "instructions": "i", "model": served("openai_chat", &child)}],
        }),
    );
    assert_eq!(out["ok"], true, "{out}");
    assert_carries_extra(&sent(&child));
    assert!(sent(&parent).get("x_vendor").is_none());
}

#[test]
fn a_normalized_subagent_keeps_the_extra_of_its_model() {
    let model = json!({"name": "m", "extra": extra()});
    let out = call(
        "subagent.definition.normalize",
        json!({"definition": {"name": "c", "description": "d", "instructions": "i", "model": model}}),
    );
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(
        out["data"]["definition"]["model"]["extra"],
        extra(),
        "{out}"
    );
}

#[test]
fn a_draft_model_sends_the_members_of_extra() {
    let model = done();
    let draft =
        crate::engine::speculative::draft_model(&served("openai_chat", &model), None).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let history = [crate::types::ChatMessage::user("hi")];
    runtime.block_on(draft.generate(&history)).unwrap();
    assert_carries_extra(&sent(&model));
}

#[test]
fn the_options_of_extra_are_written_over_those_of_the_objects_rust_writes() {
    let model = done();
    let mut config = served("openai_chat", &model);
    config["extra"] = json!({"stream_options": {"x_option": 1}});
    config["extra_body"] = json!({"stream_options": {"y_option": 2}, "x_body": 3});
    call(
        "model.generate",
        json!({"prompt": "hi", "model_config": config}),
    );
    let body = sent(&model);
    assert_eq!(
        body["stream_options"],
        json!({"include_usage": true, "x_option": 1, "y_option": 2})
    );
    assert_eq!(body["x_body"], 3);
}

#[test]
fn a_member_that_would_be_lost_is_refused() {
    for (extra, extra_body, error) in [
        (
            json!({"x": 1}),
            json!({"x": 2}),
            "extra and extra_body both set 'x'",
        ),
        (
            json!({"stream_options": {"o": 1}}),
            json!({"stream_options": {"o": 2}}),
            "extra and extra_body both set 'stream_options.o'",
        ),
        (
            json!({"messages": []}),
            Value::Null,
            "extra cannot override provider request field 'messages'",
        ),
        (
            json!({"stream": false}),
            Value::Null,
            "extra cannot override provider request field 'stream'",
        ),
    ] {
        let mut config = good();
        config["extra"] = extra;
        config["extra_body"] = extra_body;
        let out = call(
            "model.generate",
            json!({"prompt": "hi", "model_config": config}),
        );
        assert_eq!(out["ok"], false, "{out}");
        assert!(out["error"].as_str().unwrap().contains(error), "{out}");
    }
}

#[test]
fn an_extra_beside_the_members_of_a_cascade_is_refused() {
    let out = call(
        "agent.run",
        json!({"user_prompt": "hi", "model_config": {"providers": [good()], "extra": {"x_vendor": 1}}}),
    );
    assert_eq!(out["code"], "invalid_argument", "{out}");
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("is not read beside providers"),
        "{out}"
    );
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
    // the further members of an open type, which the schema does not list
    assert!(read.remove("extra"), "{read:?}");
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
