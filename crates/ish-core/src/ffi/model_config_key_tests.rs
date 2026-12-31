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

/// Every way in that reads a model configuration with the `extra` given, as a request of each operation.
fn ways_in(config: Value, persistence: &str) -> Vec<(&'static str, Value)> {
    let child = json!({"name": "c", "description": "d", "instructions": "i", "model": config});
    let agent = json!({"model_config": config, "persistence_handle": persistence});
    vec![
        (
            "agent.run",
            json!({"user_prompt": "hi", "model_config": config}),
        ),
        (
            "agent.run",
            json!({"user_prompt": "hi", "model_config": good(), "subagents": [child]}),
        ),
        (
            "agent.run",
            json!({"user_prompt": "hi", "model_config": good(), "speculative_draft_model": config}),
        ),
        (
            "model.generate",
            json!({"prompt": "hi", "model_config": config}),
        ),
        ("model.cascade.normalize", json!({"providers": [config]})),
        (
            "subagent.definition.normalize",
            json!({"definition": child}),
        ),
        (
            "agent.configuration",
            json!({"agent": {"model_config": config}}),
        ),
        ("session.start", json!({"agent": agent})),
    ]
}

#[test]
fn what_rust_writes_is_refused_where_the_configuration_is_read_and_nothing_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    for (provider, extra, named) in [
        ("openai_chat", json!({"max_tokens": 9}), "'max_tokens'"),
        (
            "openai_chat",
            json!({"chat_template_kwargs": {"preserve_thinking": false}}),
            "'chat_template_kwargs.preserve_thinking'",
        ),
        (
            "openai_chat",
            json!({"stream_options": {"include_usage": false}}),
            "'stream_options.include_usage'",
        ),
        (
            "openai_chat",
            json!({"stream_options": "bad"}),
            "extra.stream_options must be",
        ),
        ("openai_responses", json!({"reasoning": {}}), "'reasoning'"),
        ("anthropic", json!({"thinking": {}}), "'thinking'"),
        (
            "gemini",
            json!({"generationConfig": {"maxOutputTokens": 9}}),
            "'generationConfig.maxOutputTokens'",
        ),
    ] {
        let model = done();
        let mut config = served(provider, &model);
        config["extra"] = extra;
        for (op, request) in ways_in(config, &persistence) {
            let out = call(op, request);
            assert_eq!(out["code"], "invalid_argument", "{op} {provider}: {out}");
            let error = out["error"].as_str().unwrap();
            assert!(error.contains(named), "{op} {provider}: {out}");
        }
        assert!(
            model.requests.lock().unwrap().is_empty(),
            "{provider} was called"
        );
    }
}

#[test]
fn a_check_of_an_agents_options_leaves_its_models_extra_to_the_run() {
    let mut config = good();
    config["extra"] = json!({"messages": []});
    let out = call(
        "agent.options.validate",
        json!({"options": {"model_config": config}}),
    );
    assert_eq!(out["ok"], true, "{out}");
}

#[test]
fn the_other_protocols_send_the_options_rust_does_not_write() {
    let model = done();
    let mut config = served("gemini", &model);
    config["extra"] = json!({"generationConfig": {"topK": 3}});
    config["max_output_tokens"] = json!(64);
    call(
        "model.generate",
        json!({"prompt": "hi", "model_config": config}),
    );
    assert_eq!(
        sent(&model)["generationConfig"],
        json!({"maxOutputTokens": 64, "topK": 3})
    );
}

#[test]
fn a_cascade_that_falls_back_sends_the_second_members_extra_in_a_streamed_run() {
    let first = Model::scripted(vec![refusal_reply("503 Service Unavailable", "no")]);
    let second = done();
    let mut failing = served("openai_chat", &first);
    failing["extra"] = json!({"x_first": 1});
    failing["retry_attempts"] = json!(0);
    let stream = call("agent.stream.open", json!({}))["data"]["stream"].clone();
    let request = json!({
        "user_prompt": "hi",
        "stream_handle": stream,
        "model_config": {"providers": [failing, served("openai_chat", &second)]},
    });
    let running = std::thread::spawn(move || call("agent.run", request));
    let stream = stream.as_str().unwrap();
    while !call("agent.stream.advance", super::stream::behind(stream))["data"]["event"].is_null() {}
    let out = running.join().unwrap();
    assert_eq!(out["ok"], true, "{out}");
    assert_carries_extra(&sent(&second));
    assert!(sent(&second).get("x_first").is_none());
}

#[test]
fn a_session_that_changes_its_model_keeps_the_extra() {
    let dir = tempfile::tempdir().unwrap();
    let model = done();
    let agent = json!({
        "model_config": served("openai_chat", &model),
        "persistence_handle": store(&dir),
    });
    let session = call("session.start", json!({"agent": agent}))["data"]["handle"].clone();
    let changed = call(
        "session.set_config",
        json!({"handle": session, "key": "model", "value": "gpt-4o"}),
    );
    assert_eq!(changed["ok"], true, "{changed}");
    drain_turn(&session);
    assert_eq!(sent(&model)["model"], "gpt-4o");
    assert_carries_extra(&sent(&model));
    call("handle.close", json!({"handle": session}));
}

#[test]
fn a_run_that_prefetches_with_a_draft_model_sends_the_drafts_extra() {
    let draft = done();
    let primary = done();
    let mut drafted = served("openai_chat", &draft);
    drafted["extra"] = json!({"x_draft": 1});
    let out = call(
        "agent.run",
        json!({
            "user_prompt": "hi",
            "model_config": served("openai_chat", &primary),
            "speculative_draft_model": drafted,
            "tools": [{"name": "digest", "description": "d", "operation": "crypto.sha256", "read_only": true}],
        }),
    );
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(sent(&draft)["x_draft"], 1);
    assert!(sent(&primary).get("x_draft").is_none());
}

/// The bytes of every file under `dir`.
fn read_all(dir: &std::path::Path, into: &mut Vec<u8>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            read_all(&path, into);
        } else {
            into.extend(std::fs::read(path).unwrap());
        }
    }
}

/// One turn of `session`, read to its end.
fn drain_turn(session: &Value) {
    let turn = call("session.prompt", json!({"handle": session, "text": "go"}));
    let stream = turn["data"]["stream"].as_str().unwrap();
    while !call("agent.stream.advance", super::stream::behind(stream))["data"]["event"].is_null() {}
}

/// A provider's refusal with `status`, whose body says `message`.
fn refusal_reply(status: &str, message: &str) -> String {
    let body = json!({"error": {"message": message}}).to_string();
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Values of `extra` and `extra_body` under names that say they hold a credential, and a long one that does not.
const HELD: [&str; 3] = [
    "internal-token-987654321",
    "gateway-pass-13579",
    "tenant-routing-0246813579",
];

fn with_held(model: &Model) -> Value {
    let mut config = served("openai_chat", model);
    config["extra"] = json!({"routing_secret": HELD[0], "x_route": [{"to": HELD[2]}]});
    config["extra_body"] = json!({"auth": {"password": HELD[1]}});
    config
}

#[test]
fn a_reply_that_repeats_a_value_of_extra_is_masked_in_the_error() {
    let model = Model::scripted(vec![refusal_reply("400 Bad Request", &HELD.join(" "))]);
    let out = call(
        "model.generate",
        json!({"prompt": "hi", "model_config": with_held(&model)}),
    );
    assert_eq!(out["ok"], false, "{out}");
    for held in HELD {
        assert!(!out.to_string().contains(held), "{out}");
    }
}

#[test]
fn a_session_hides_the_values_of_extra_in_its_events_and_its_store() {
    let dir = tempfile::tempdir().unwrap();
    let model = Model::scripted(vec![chat_reply(&HELD.join(" "), 3, 2)]);
    let agent = json!({"model_config": with_held(&model), "persistence_handle": store(&dir)});
    let session = call("session.start", json!({"agent": agent}))["data"]["handle"].clone();
    drain_turn(&session);
    let events = call(
        "session.events",
        json!({"handle": session, "after_sequence": 0}),
    );
    assert_eq!(events["ok"], true, "{events}");
    call("handle.close", json!({"handle": session}));
    let mut stored = Vec::new();
    read_all(dir.path(), &mut stored);
    let stored = String::from_utf8_lossy(&stored);
    assert!(
        stored.contains("[redacted]"),
        "nothing was stored as masked"
    );
    for held in HELD {
        assert!(!events.to_string().contains(held), "{events}");
        assert!(!stored.contains(held), "{held} is stored");
    }
}

#[test]
fn a_trace_keeps_the_names_of_extra_and_none_of_its_values() {
    let model =
        json!({"name": "m", "extra": {"a": "v1", "n": {"b": 2}}, "extra_body": {"c": "v3"}});
    let hidden = json!({"name": "m", "extra": {"a": "<redacted>", "n": {"b": "<redacted>"}},
                        "extra_body": {"c": "<redacted>"}});
    for (op, mut traced, expected) in [
        (
            "agent.run",
            json!({"model_config": {"providers": [model]}, "tools": [{"extra": "shown"}]}),
            json!({"model_config": {"providers": [hidden]}, "tools": [{"extra": "shown"}]}),
        ),
        (
            "agent.run",
            json!({"subagents": [{"model": model}], "speculative_draft_model": model}),
            json!({"subagents": [{"model": hidden}], "speculative_draft_model": hidden}),
        ),
        (
            "~core:model.config",
            json!({"ok": true, "data": {"config": model}}),
            json!({"ok": true, "data": {"config": hidden}}),
        ),
        ("model.config", model.clone(), hidden.clone()),
    ] {
        super::trace_mask::model_body_members(op, &mut traced);
        assert_eq!(traced, expected, "{op}");
    }
}

#[test]
fn model_provider_normalize_takes_and_refuses_extra_as_a_run_does() {
    let flat = |members: Value| {
        let mut config = json!({"provider": "openai_chat", "model": "m",
            "base_url": "http://127.0.0.1:9/v1", "api_key": "k"});
        for (key, value) in members.as_object().unwrap() {
            config[key] = value.clone();
        }
        config
    };
    let kept = json!({"extra": {"routing": "eu"}, "extra_body": {"gateway": 1}});
    let out = call("model.provider.normalize", flat(kept.clone()));
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["extra"], kept["extra"], "{out}");
    assert_eq!(out["data"]["extra_body"], kept["extra_body"], "{out}");
    let empty = call("model.provider.normalize", flat(json!({"extra": {}})));
    assert_eq!(empty["ok"], true, "{empty}");
    for members in [
        json!({"extra": {"host": true}}),
        json!({"extra": {"extra": 1}}),
        json!({"extra": {"model": "other"}}),
        json!({"extra": {"name": "other"}}),
        json!({"extra": {"timeout": 5}}),
        json!({"extra": {"base_url": "http://other"}}),
        json!({"extra": {"max_output_tokens": 5}}),
        json!({"extra": {"messages": []}}),
        json!({"extra": {"g": 1}, "extra_body": {"g": 2}}),
    ] {
        let normalized = call("model.provider.normalize", flat(members.clone()));
        let run = call(
            "agent.run",
            json!({"user_prompt": "hi", "model_config": flat(members.clone())}),
        );
        assert_eq!(normalized["ok"], false, "{members}: {normalized}");
        assert_eq!(normalized["code"], run["code"], "{members}: {run}");
        let words = |out: &Value| {
            let error = out["error"].as_str().unwrap().to_string();
            error
                .replace("model.provider.normalize", "agent.run")
                .replace("request.model_config", "request")
                .replace("model_config.", "request.")
        };
        assert_eq!(words(&normalized), words(&run), "{members}");
    }
    let out = call("model.provider.normalize", flat(json!({"extra": 1})));
    assert_eq!(out["code"], "invalid_type", "{out}");
    for members in [
        json!({"extra_body": []}),
        json!({"extra_body": {"model": "other"}}),
        json!({"extra_body": {"stream_options": 1}}),
    ] {
        let normalized = call("model.provider.normalize", flat(members.clone()));
        let run = call(
            "agent.run",
            json!({"user_prompt": "hi", "model_config": flat(members.clone())}),
        );
        assert_eq!(normalized["ok"], false, "{members}: {normalized}");
        assert_eq!(normalized["code"], run["code"], "{members}: {run}");
        assert_eq!(normalized["error"], run["error"], "{members}");
    }
}

#[test]
fn every_way_a_model_configuration_is_checked_refuses_what_a_run_refuses() {
    for members in [
        json!({"extra_body": []}),
        json!({"extra_body": {"model": "o"}}),
        json!({"extra_body": {"stream_options": 1}}),
        json!({"provider": "anthropic", "extra_body": {"g": 1}}),
        json!({"extra": {"g": 1}, "extra_body": {"g": 2}}),
        json!({"extra_headers": {"authorization": "x"}}),
    ] {
        let mut config = json!({"provider": "openai_chat", "model": "m",
            "base_url": "http://127.0.0.1:9/v1", "api_key": "k", "retry_attempts": 0});
        for (key, value) in members.as_object().unwrap() {
            config[key] = value.clone();
        }
        let run = call(
            "agent.run",
            json!({"user_prompt": "hi", "model_config": config}),
        );
        assert_eq!(run["ok"], false, "{members}: {run}");
        let second = json!({"providers": [{"provider": "openai_chat", "model": "m"}, config]});
        for (op, payload) in [
            (
                "model.generate",
                json!({"prompt": "hi", "model_config": config}),
            ),
            ("model.cascade.normalize", json!({"providers": [config]})),
            ("model.cascade.normalize", second.clone()),
            (
                "agent.configuration",
                json!({"agent": {"model_config": config}}),
            ),
            (
                "agent.configuration",
                json!({"agent": {"model_config": second}}),
            ),
            ("session.start", json!({"agent": {"model_config": config}})),
        ] {
            let out = call(op, payload);
            assert_eq!(out["ok"], false, "{members} {op}: {out}");
            assert_eq!(out["code"], run["code"], "{members} {op}: {out}");
            assert_eq!(out["error"], run["error"], "{members} {op}: {out}");
        }
    }
}

/// The members of a model configuration that no request can be sent with.
fn unsendable() -> [(&'static str, Value); 3] {
    [
        ("base_url", json!("not-a-url")),
        ("api_key", json!("k\n")),
        ("prompt_cost_per_million_tokens", json!(-1.0)),
    ]
}

/// `config` as `model.provider.normalize` takes it, which names its model `model` alone.
fn provider_form(config: &Value) -> Value {
    let mut form = config.clone();
    let members = form.as_object_mut().unwrap();
    if let Some(name) = members.remove("name") {
        members.insert("model".into(), name);
    }
    form
}

/// The calls that describe an agent without running it.
fn roots(config: &Value, persistence: &str) -> Vec<(&'static str, Value)> {
    let agent = json!({"model_config": config, "persistence_handle": persistence});
    vec![
        (
            "agent.configuration",
            json!({"agent": {"model_config": config}}),
        ),
        ("session.start", json!({"agent": agent})),
    ]
}

/// The answer's code and text, by which a refusal is compared with the run's.
fn refusal(op: &str, payload: Value) -> (Value, Value) {
    let out = call(op, payload);
    assert_eq!(out["ok"], false, "{op}: {out}");
    (out["code"].clone(), out["error"].clone())
}

#[test]
fn what_no_request_can_be_sent_with_is_refused_as_a_run_refuses_it() {
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    for (member, value) in unsendable() {
        let mut config = good();
        config[member] = value;
        let run = refusal(
            "agent.run",
            json!({"user_prompt": "hi", "model_config": config}),
        );
        for (op, request) in roots(&config, &persistence) {
            assert_eq!(refusal(op, request), run, "{op} {member}");
        }
        let cascade = json!({"providers": [good(), config]});
        let cost = member.ends_with("tokens");
        if !cost {
            let normalize = json!({"providers": [good(), config]});
            assert_eq!(
                refusal("model.cascade.normalize", normalize),
                run,
                "{member}"
            );
            assert_eq!(
                refusal("model.provider.normalize", provider_form(&config)),
                run,
                "{member}"
            );
            // The other member answers the run.
            let out = call(
                "agent.configuration",
                json!({"agent": {"model_config": cascade}}),
            );
            assert_eq!(out["ok"], true, "{member}: {out}");
        } else {
            let run = refusal(
                "agent.run",
                json!({"user_prompt": "hi", "model_config": cascade}),
            );
            assert_eq!(
                refusal("model.cascade.normalize", cascade.clone()),
                run,
                "{member}"
            );
            let options = json!({"options": {"model_config": config}});
            let single = refusal(
                "agent.run",
                json!({"user_prompt": "hi", "model_config": config}),
            );
            assert_eq!(refusal("agent.options.validate", options), single);
        }
    }
}

#[test]
fn an_absent_base_url_and_a_missing_key_are_not_judged() {
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    for config in [
        json!({"provider": "openai_chat", "name": "m"}),
        json!({"provider": "openai_chat", "name": "m", "base_url": null, "api_key": ""}),
    ] {
        for (op, request) in roots(&config, &persistence) {
            let out = call(op, request);
            assert_eq!(out["ok"], true, "{op}: {out}");
        }
        let out = call("model.provider.normalize", provider_form(&config));
        assert_eq!(out["ok"], true, "{out}");
    }
    // A host model provider's options are its own, which `agent.options.validate` cannot tell apart.
    let out = call(
        "agent.options.validate",
        json!({"options": {"model_config": {"base_url": "not-a-url", "api_key": "k\n"}}}),
    );
    assert_eq!(out["ok"], true, "{out}");
}
