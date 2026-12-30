//! The session's `model` option chooses a model of the agent's provider.

use super::super::sessions_tests::{authorized_request, data, run_turn, store, Model};
use super::{build_turn, choose_model, host_of, read_model, serve_acp_on, TurnAgent, TurnBuild};
use crate::ffi::ish_invoke_json_from_host;
use ish_data_plane::events::{Mode, UiError};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json_from_host(op, &payload.to_string())).unwrap()
}

/// The configuration a turn calls with when the session's model is `chosen`, or why `chosen` is refused.
fn chosen(config: &Value, chosen: &str, host: bool) -> Result<Value, String> {
    let mut config = config.as_object().unwrap().clone();
    choose_model(&mut config, chosen, host)?;
    Ok(Value::Object(config))
}

/// The refusal of a prefix of another provider than `own`.
fn of_another(model: &str, own: &str) -> String {
    format!("model '{model}' is of another provider than the agent's ({own}): a session's model is one of the agent's provider")
}

/// Every kind of definition against every kind of value: what a turn then calls.
#[test]
fn a_session_model_is_a_model_of_the_definitions_provider() {
    let kinds = [
        // (the definition's configuration, its provider, the wire `openai:` keeps)
        (
            json!({"name": "m", "api_key": "k"}),
            "openai",
            "openai_chat",
        ),
        (
            json!({"model": "m", "base_url": "http://x/v1/responses", "api_key": "k",
                "extra_headers": {"a": "b"}, "context_window_tokens": 100}),
            "openai",
            "openai_responses",
        ),
        (
            json!({"provider": "anthropic", "name": "m", "api_key": "k"}),
            "anthropic",
            "anthropic",
        ),
        (
            json!({"provider": "gemini", "name": "m", "api_key": "k"}),
            "gemini",
            "gemini",
        ),
        // no model at all
        (json!({}), "openai", "openai_chat"),
    ];
    for (own, family, wire) in kinds {
        // what the definition says beside the model's name and provider stays
        let called = |name: &str, provider: &str| {
            let mut called = own.clone();
            called.as_object_mut().unwrap().remove("model");
            called["name"] = json!(name);
            called["provider"] = json!(provider);
            Ok(called)
        };
        // a name is one of the definition's provider, whatever it looks like
        for name in ["x", "claude-x", "gemini-x", "gpt-x", "zzz:x"] {
            assert_eq!(
                chosen(&own, name, false),
                called(name, wire),
                "{own} {name}"
            );
        }
        for (value, prefix_family) in [
            ("openai:x", "openai"),
            ("openai_chat:x", "openai"),
            ("openai_responses:x", "openai"),
            ("anthropic:x", "anthropic"),
            ("gemini:x", "gemini"),
        ] {
            let got = chosen(&own, value, false);
            if prefix_family != family {
                assert_eq!(got, Err(of_another(value, family)), "{own}");
                continue;
            }
            let said = value.split_once(':').unwrap().0;
            let wire = if said == "openai" { wire } else { said };
            assert_eq!(got, called("x", wire), "{own} {value}");
        }
        for wrong in ["anthropic:", "openai: ", "   "] {
            assert!(chosen(&own, wrong, false).is_err(), "{own} {wrong:?}");
        }
        assert_eq!(chosen(&own, "", false), Ok(own.clone()));
    }
    // a cascade has no model to choose
    let cascade = json!({"providers": [{"name": "a"}]});
    for value in ["x", "anthropic:x"] {
        assert_eq!(chosen(&cascade, value, false), Ok(cascade.clone()));
    }
    // a host model provider gets the string as written, beside its own options, a cascade of its own included
    for own in [
        json!({"name": "m", "mine": 1}),
        json!({"providers": [{"name": "a"}]}),
        json!({"model": "m", "provider": "openai_responses"}),
    ] {
        for value in ["x", "anthropic:claude-x", "anthropic:", "openai:x", "zzz:x"] {
            let got = chosen(&own, value, true).unwrap();
            assert_eq!(got["name"], value, "{got}");
            assert_eq!(got.get("provider"), own.get("provider"), "{got}");
            assert_eq!(got.get("providers"), own.get("providers"), "{got}");
            assert_eq!(got.get("mine"), own.get("mine"), "{got}");
        }
    }
    let prepared = json!({"model": {"name": "m"}});
    let read = |model| read_model(&prepared, "openai_chat", model, false);
    let claude = ("openai_chat".into(), "claude-x".into());
    assert_eq!(read("claude-x"), Ok(claude));
    assert_eq!(
        read("anthropic:x"),
        Err(of_another("anthropic:x", "openai"))
    );
    assert!(read("anthropic:").is_err());
}

/// The turn of a session of `agent` whose model is `chosen`, as its factory builds it.
fn turn_of(agent: &Value, chosen: &str) -> Result<TurnAgent, UiError> {
    let dir = tempfile::tempdir().unwrap();
    let mut agent = agent.clone();
    agent["persistence_handle"] = json!(store(&dir));
    let host = host_of(&agent, None, true).unwrap();
    let config = BTreeMap::from([("model".to_string(), json!(chosen))]);
    build_turn(
        &host.definition.prepared,
        host.definition.features,
        crate::ffi::global_registry(),
        None,
        &TurnBuild::new("s", Mode::Auto, &config),
    )
}

#[test]
fn a_turn_that_cannot_read_its_model_says_so_without_marks() {
    let agent = json!({"model_config": {"name": "m", "api_key": "k"}});
    let said = turn_of(&agent, "anthropic:").err().unwrap().message;
    assert_eq!(said, "model 'anthropic:' names a provider but no model");
}

#[test]
fn the_agents_window_and_budgets_stay_when_the_model_changes() {
    let agent = json!({"model_config": {"name": "m", "api_key": "k"},
        "context_window_tokens": 1000, "max_total_tokens": 500});
    let turn = turn_of(&agent, "other").unwrap();
    assert_eq!(turn.config.context_window_tokens, Some(1000));
    assert_eq!(turn.config.max_total_tokens, Some(500));
}

/// An agent that calls `model`, with sessions in `persistence`.
fn agent(model: &Model, persistence: &str) -> Value {
    let config =
        json!({"name": "m", "provider": "openai_chat", "base_url": model.url, "api_key": "k"});
    json!({"model_config": config, "persistence_handle": persistence})
}

fn set_model(handle: &Value, value: Value) -> Value {
    call(
        "session.set_config",
        json!({"handle": handle, "key": "model", "value": value}),
    )
}

/// The `model` option of the session of `handle`.
fn model_option(handle: &Value) -> Value {
    let config = data("session.config", json!({"handle": handle}));
    let options = config["options"].as_array().unwrap().iter();
    options
        .clone()
        .find(|o| o["key"] == "model")
        .unwrap()
        .clone()
}

/// The stored events of the kind `kind` of the session `opened`.
fn logged(opened: &Value, kind: &str) -> Vec<Value> {
    let after = json!({"handle": opened["handle"], "after_sequence": 0});
    let log = data("session.events", after)["stream"].clone();
    let mut found = Vec::new();
    loop {
        let stream = crate::ffi::stream::behind(log.as_str().unwrap().to_string());
        let event = data("session.events.advance", stream)["event"].clone();
        if event.is_null() {
            return found;
        }
        if event["kind"] == kind {
            found.push(event["payload"].clone());
        }
        let seen = event["sequence"].as_u64().unwrap();
        if seen >= opened["last_sequence"].as_u64().unwrap() {
            return found;
        }
    }
}

/// The last request `model` received.
fn sent(model: &Model) -> String {
    model.requests.lock().unwrap().last().unwrap().clone()
}

#[test]
fn a_name_is_called_at_the_agents_endpoint_with_the_agents_key() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let opened = data(
        "session.start",
        json!({"agent": agent(&model, &persistence)}),
    );
    let handle = opened["handle"].clone();
    for (value, name) in [("claude-x", "claude-x"), ("openai_chat:other", "other")] {
        let set = set_model(&handle, json!(value));
        assert_eq!(set["ok"], true, "{set}");
        run_turn(handle.as_str().unwrap(), "hi");
        let sent = sent(&model);
        assert!(sent.contains(&format!(r#""model":"{name}""#)), "{sent}");
        assert!(
            sent.to_lowercase().contains("authorization: bearer k"),
            "{sent}"
        );
    }
    // what is stored is what was given, and a loaded session reads it the same way
    let id = opened["session_id"].clone();
    data("handle.close", json!({"handle": handle}));
    let load = json!({"agent": agent(&model, &persistence), "session_id": id});
    let loaded = data("session.load", load);
    let handle = loaded["handle"].clone();
    assert_eq!(model_option(&handle)["value"], "openai_chat:other");
    run_turn(handle.as_str().unwrap(), "again");
    assert!(sent(&model).contains(r#""model":"other""#));
}

#[test]
fn a_model_of_another_provider_is_refused_where_it_is_set() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let opened = data(
        "session.start",
        json!({"agent": agent(&model, &persistence)}),
    );
    let handle = opened["handle"].clone();
    let refused = set_model(&handle, json!("anthropic:claude-x"));
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    assert_eq!(refused["error"], of_another("anthropic:claude-x", "openai"));
    let refused = set_model(&handle, json!("anthropic:"));
    assert_eq!(
        refused["error"],
        "model 'anthropic:' names a provider but no model"
    );
    for blank in ["", "   "] {
        assert_eq!(set_model(&handle, json!(blank))["ok"], false, "{blank:?}");
    }
    assert_eq!(set_model(&handle, json!(5))["ok"], false);
    assert_eq!(model_option(&handle)["value"], "m");
}

#[test]
fn an_agent_without_a_model_offers_the_one_it_calls_and_takes_it() {
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = json!({"persistence_handle": persistence});
    let opened = data("session.start", json!({ "agent": agent }));
    let handle = opened["handle"].clone();
    let offered = model_option(&handle)["value"].clone();
    assert_eq!(offered, "gpt-4o-mini");
    assert_eq!(set_model(&handle, offered)["ok"], true);
}

#[test]
fn a_model_stored_under_another_provider_is_replaced_and_said_once() {
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let of = |config: Value| json!({"model_config": config, "persistence_handle": persistence});
    let claude = of(json!({"provider": "anthropic", "name": "claude-a", "api_key": "k"}));
    let opened = data("session.start", json!({ "agent": claude }));
    let set = set_model(&opened["handle"], json!("anthropic:claude-x"));
    assert_eq!(set["ok"], true, "{set}");
    let id = opened["session_id"].clone();
    data("handle.close", json!({"handle": opened["handle"]}));
    let openai = of(json!({"name": "m", "api_key": "k"}));
    let loaded = data("session.load", json!({"agent": openai, "session_id": id}));
    let told = logged(&loaded, "config_changed");
    let replaced: Vec<_> = told.iter().filter(|p| p["value"] == "m").collect();
    assert_eq!(replaced.len(), 1, "{told:?}");
    assert_eq!(model_option(&loaded["handle"])["value"], "m");
}

#[test]
fn a_settings_file_offers_and_sets_only_models_of_the_agents_provider() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let settings =
        json!({"models": ["other", "anthropic:claude-x"], "model": "anthropic:claude-y"});
    std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
    let persistence = store(&dir);
    let opened = data(
        "session.start",
        json!({"agent": agent(&model, &persistence), "options": {"settings_files": true}}),
    );
    let option = model_option(&opened["handle"]);
    assert_eq!(option["value"], "m", "{option}");
    assert_eq!(option["allowed_values"], json!(["m", "other"]), "{option}");
    let warned = logged(&opened, "warning");
    let warned: Vec<_> = warned
        .iter()
        .filter(|w| w["code"] == "settings_file_invalid")
        .map(|w| w["message"].as_str().unwrap())
        .collect();
    for left_out in [
        r#"`model` "anthropic:claude-y""#,
        r#"`models` "anthropic:claude-x""#,
    ] {
        assert!(warned.iter().any(|w| w.contains(left_out)), "{warned:?}");
    }
}

#[test]
fn a_settings_model_for_a_cascade_is_told_as_not_used() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let settings = json!({"model": "x", "models": ["x"]});
    std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
    let persistence = store(&dir);
    let mut cascade = agent(&model, &persistence);
    let member = cascade["model_config"].clone();
    cascade["model_config"] = json!({"providers": [member]});
    let opened = data(
        "session.start",
        json!({"agent": cascade, "options": {"settings_files": true}}),
    );
    let warned = logged(&opened, "warning");
    let warned: Vec<_> = warned
        .iter()
        .filter(|w| w["code"] == "settings_file_invalid")
        .map(|w| w["message"].as_str().unwrap())
        .collect();
    let words =
        "The session does not take a value of a settings file, so it is not used: `model` \"x\"";
    assert_eq!(warned, [words]);
    // and a load of the session says it too, before it answers
    let id = opened["session_id"].clone();
    data("handle.close", json!({"handle": opened["handle"]}));
    let load = json!({"agent": cascade, "session_id": id, "settings_files": true});
    let loaded = data("session.load", load);
    let warned = logged(&loaded, "warning");
    let said = warned.iter().filter(|w| w["message"] == words).count();
    assert_eq!(said, 2, "{warned:?}");
}

/// `session.serve_acp` for a client that makes one session and asks `method` of it; the answer to that.
fn ask_over_acp(agent: &Value, method: &'static str, params: Value) -> Value {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let host = host_of(agent, None, true).unwrap();
    crate::ffi::run_on_shared_ffi_runtime_no_enter(async move {
        let (client, server) = tokio::io::duplex(1 << 16);
        let (server_read, server_write) = tokio::io::split(server);
        let (read, mut write) = tokio::io::split(client);
        let client = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(read).lines();
            let new = json!({"cwd": std::env::temp_dir(), "mcpServers": []});
            let mut asked = vec![
                ("initialize", json!({"protocolVersion": 1})),
                ("session/new", new),
            ];
            let mut id = 0;
            let mut answer = Value::Null;
            while id < 3 {
                if id == 2 {
                    let mut params = params.clone();
                    params["sessionId"] = answer["result"]["sessionId"].clone();
                    asked.push((method, params));
                }
                let (method, params) = asked[id].clone();
                id += 1;
                let message =
                    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
                write
                    .write_all(format!("{message}\n").as_bytes())
                    .await
                    .unwrap();
                loop {
                    let line = lines.next_line().await.unwrap().expect("the server left");
                    let message: Value = serde_json::from_str(&line).unwrap();
                    if message["id"] == id {
                        answer = message;
                        break;
                    }
                }
            }
            write.shutdown().await.unwrap();
            answer
        });
        serve_acp_on(host, None, Vec::new(), false, server_read, server_write)
            .await
            .unwrap();
        client.await.unwrap()
    })
    .unwrap()
}

#[test]
fn a_model_of_another_provider_is_refused_over_acp_and_http() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let words = of_another("anthropic:claude-x", "openai");

    let set = json!({"configId": "model", "value": "anthropic:claude-x"});
    let answer = ask_over_acp(&agent, "session/set_config_option", set);
    let error = answer["error"].to_string();
    assert!(
        error.contains(&words) && !error.contains("ISH_"),
        "{answer}"
    );

    let token = format!("t-{}", uuid::Uuid::new_v4().simple());
    let options = json!({"port": 0, "auth_token": token});
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": options}),
    );
    let port = served["port"].as_u64().unwrap();
    let ask = |method: &str, path: &str, body: &str| {
        authorized_request(port, &token, method, path, body).unwrap()
    };
    let created = ask("POST", "/api/sessions", "{}");
    let body = &created[created.find("\r\n\r\n").unwrap() + 4..];
    let id = serde_json::from_str::<Value>(body).unwrap()["session_id"].clone();
    let path = format!("/api/sessions/{}/config", id.as_str().unwrap());
    let change = json!({"key": "model", "value": "anthropic:claude-x"}).to_string();
    let answer = ask("PATCH", &path, &change);
    assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
    assert!(
        answer.contains("invalid_argument") && answer.contains(&words),
        "{answer}"
    );
    data("handle.close", json!({"handle": served["handle"]}));
}

#[test]
fn a_session_hides_no_other_providers_key_from_commands() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let host = host_of(&agent(&model, &store(&dir)), None, true).unwrap();
    let factory = host.definition.factory(None);
    for name in ["ANTHROPIC_API_KEY", "GEMINI_API_KEY"] {
        let mut hidden = factory
            .secret_env_names
            .iter()
            .chain(&factory.auth_env_names);
        assert!(!hidden.any(|hidden| hidden == name), "{name}");
    }
}

/// What a host model was asked, kept by its notify function.
type Asked = std::sync::Mutex<Vec<String>>;

unsafe extern "C" fn answer_as_the_model(
    id: u64,
    name: *const std::ffi::c_char,
    args: *const std::ffi::c_char,
    asked: *mut std::ffi::c_void,
) {
    if id == 0 || std::ffi::CStr::from_ptr(name).to_bytes() != b"__ish_model" {
        return;
    }
    let request = std::ffi::CStr::from_ptr(args)
        .to_string_lossy()
        .into_owned();
    (*(asked as *const Asked)).lock().unwrap().push(request);
    let response = c"{\"content\":\"ok\",\"tool_calls\":[]}";
    crate::ffi::ish_ffi_callback_complete(id, response.as_ptr());
}

#[test]
fn a_host_model_is_asked_for_the_model_that_was_set() {
    let asked: &'static Asked = Box::leak(Box::default());
    let options = std::ffi::CString::new(
        json!({"handlers": crate::ffi::completion::HANDLER_MODEL}).to_string(),
    )
    .unwrap();
    let opened = unsafe {
        let out = crate::ffi::c_api::ish_ffi_agent_host_open_completion(
            options.as_ptr(),
            Some(answer_as_the_model),
            asked as *const Asked as *mut std::ffi::c_void,
            0,
        );
        let text = std::ffi::CStr::from_ptr(out).to_string_lossy().into_owned();
        crate::ffi::ish_ffi_free(out);
        serde_json::from_str::<Value>(&text).unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let agent = json!({"model_config": {"providers": [{"name": "a"}]},
        "persistence_handle": store(&dir)});
    let started = data(
        "session.start",
        json!({"agent": agent, "agent_host": opened["data"]["handle"]}),
    );
    let handle = started["handle"].clone();
    let set = set_model(&handle, json!("anthropic:x-chosen"));
    assert_eq!(set["ok"], true, "{set}");
    run_turn(handle.as_str().unwrap(), "hi");
    let request = asked.lock().unwrap().last().unwrap().clone();
    let request: Value = serde_json::from_str(&request).unwrap();
    assert_eq!(
        request["options"]["name"], "anthropic:x-chosen",
        "{request}"
    );
}

#[test]
fn a_session_with_a_valid_child_model_runs_a_turn_over_acp_and_http() {
    let model = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let mut agent = agent(&model, &persistence);
    let mut child = agent["model_config"].clone();
    child["max_output_tokens"] = json!(5.0);
    agent["subagents"] = json!([{"name": "c", "description": "d", "model": child}]);

    let prompt = json!({"prompt": [{"type": "text", "text": "hi"}]});
    let answer = ask_over_acp(&agent, "session/prompt", prompt);
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");

    let token = format!("t-{}", uuid::Uuid::new_v4().simple());
    let options = json!({"port": 0, "auth_token": token});
    let served = data(
        "session.serve_http",
        json!({"agent": agent, "options": options}),
    );
    let port = served["port"].as_u64().unwrap();
    let ask =
        |path: &str, body: &str| authorized_request(port, &token, "POST", path, body).unwrap();
    let created = ask("/api/sessions", "{}");
    let body = &created[created.find("\r\n\r\n").unwrap() + 4..];
    let id = serde_json::from_str::<Value>(body).unwrap()["session_id"].clone();
    let turn = ask(
        &format!("/api/sessions/{}/prompt", id.as_str().unwrap()),
        r#"{"text":"hi"}"#,
    );
    assert!(turn.starts_with("HTTP/1.1 200"), "{turn}");
    assert!(turn.contains("end_turn"), "{turn}");
    data("handle.close", json!({"handle": served["handle"]}));
}
