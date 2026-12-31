//! The model of a sub-agent or of a draft, on every way it enters Rust, is judged as the run's model is there.

use super::ish_invoke_json_from_host;
use super::sessions_tests::{data, store, Model};
use serde_json::{json, Value};

/// The code and the words of a refusal; `None` when the value was taken.
type Refusal = Option<(String, String)>;

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json_from_host(op, &payload.to_string())).unwrap()
}

fn refusal(out: &Value) -> Refusal {
    (out["ok"] == false).then(|| {
        let code = out["code"].as_str().unwrap().to_string();
        (code, out["error"].as_str().unwrap().to_string())
    })
}

/// Where a model stands in an agent definition. The first is the run's own, which the others are compared with.
const PLACES: [&str; 7] = [
    "run",
    "subagent",
    "nested subagent",
    "draft",
    "subagent cascade member",
    "draft cascade member",
    "nested subagent cascade member",
];

/// The definition with `value` at `place`, the run's model being `main` elsewhere. `None` when the value cannot
/// stand there: a cascade member is an object, and the run's model cascade is the member's counterpart.
fn definition(place: &str, value: &Value, main: &Value) -> Option<Value> {
    let member = place.ends_with("member");
    if member && !value.is_object() {
        return None;
    }
    let model = if member {
        json!({"providers": [value]})
    } else {
        value.clone()
    };
    let child = |model: &Value| json!({"name": "c", "description": "d", "model": model});
    let mut definition = json!({"model_config": main});
    match place {
        "run" | "run cascade member" => {
            definition = if model.is_string() {
                json!({ "model": model })
            } else {
                json!({ "model_config": model })
            }
        }
        "subagent" | "subagent cascade member" => {
            definition["subagents"] = json!([child(&model)]);
        }
        "nested subagent" | "nested subagent cascade member" => {
            let mut parent = json!({"name": "p", "description": "d"});
            parent["subagents"] = json!([child(&model)]);
            definition["subagents"] = json!([parent]);
        }
        _ => definition["speculative_draft_model"] = model,
    }
    Some(definition)
}

/// The operations a definition enters by.
const ENTRANCES: [&str; 8] = [
    "agent.run",
    "agent.run (stream)",
    "agent.configuration",
    "agent.options.validate",
    "session.start and a turn",
    "session.load and a turn",
    "agent.host_runner.prepare and agent.run",
    "subagent.definition.normalize",
];

fn run(mut definition: Value) -> Refusal {
    definition["user_prompt"] = json!("hi");
    refusal(&call("agent.run", definition))
}

/// A turn of the session of `opened`; a failed turn says why in its events.
fn turn(opened: Value) -> Refusal {
    if let Some(refused) = refusal(&opened) {
        return Some(refused);
    }
    let handle = &opened["data"]["handle"];
    let started = call("session.prompt", json!({"handle": handle, "text": "hi"}));
    if let Some(refused) = refusal(&started) {
        return Some(refused);
    }
    let stream = started["data"]["stream"].as_str().unwrap().to_string();
    let mut failed = None;
    loop {
        let taken = data(
            "agent.stream.advance",
            crate::ffi::stream::behind(stream.as_str()),
        );
        let event = &taken["event"];
        if event.is_null() {
            return failed;
        }
        if event["event_type"] == "error" {
            let text = |key: &str| event["data"][key].as_str().unwrap().to_string();
            failed = Some((text("code"), text("message")));
        }
    }
}

/// What `entrance` says of `definition`; `main` is a model that answers.
fn enter(entrance: &str, mut definition: Value, main: &Value, persistence: &str) -> Refusal {
    match entrance {
        "agent.run" => run(definition),
        "agent.run (stream)" => {
            let stream = data("agent.stream.open", json!({}))["stream"].clone();
            definition["stream_handle"] = stream.clone();
            // The run starts at the first pull of its stream and ends once the stream is read.
            let running = std::thread::spawn(move || run(definition));
            let pull = || crate::ffi::stream::behind(stream.as_str().unwrap());
            while !data("agent.stream.advance", pull())["event"].is_null() {}
            data("agent.stream.close", json!({ "stream": stream }));
            running.join().unwrap()
        }
        "agent.configuration" => {
            refusal(&call("agent.configuration", json!({ "agent": definition })))
        }
        "agent.options.validate" => refusal(&call(
            "agent.options.validate",
            json!({ "options": definition }),
        )),
        "session.start and a turn" => {
            definition["persistence_handle"] = json!(persistence);
            turn(call("session.start", json!({ "agent": definition })))
        }
        "session.load and a turn" => {
            let agent = json!({"model_config": main, "persistence_handle": persistence});
            let opened = data("session.start", json!({ "agent": agent }));
            let id = opened["session_id"].clone();
            data("handle.close", json!({"handle": opened["handle"]}));
            definition["persistence_handle"] = json!(persistence);
            let load = json!({"agent": definition, "session_id": id});
            turn(call("session.load", load))
        }
        "agent.host_runner.prepare and agent.run" => {
            // what the host read off its model object, and the rest of its configuration
            let model = definition.as_object_mut().unwrap();
            let read = model
                .remove("model_config")
                .or_else(|| model.remove("model"))
                .unwrap();
            let prepare = json!({"config": definition, "model_config": read});
            let prepared = call("agent.host_runner.prepare", prepare);
            refusal(&prepared).or_else(|| run(prepared["data"]["request"].clone()))
        }
        _ => {
            let child = definition["subagents"][0].clone();
            refusal(&call(
                "subagent.definition.normalize",
                json!({ "definition": child }),
            ))
        }
    }
}

/// The words without the place they name: the two are compared by what is wrong, not by where.
fn placeless(refused: &Refusal) -> Refusal {
    const AT: [&str; 8] = [
        "request.definition.subagents[0].model",
        "request.definition.model",
        "definition.subagents[0].model",
        "definition.model",
        "subagents[0].subagents[0].model",
        "subagents[0].model",
        "speculative_draft_model",
        "model_config",
    ];
    refused.as_ref().map(|(code, words)| {
        let mut words = words.clone();
        for at in AT {
            words = words.replace(at, "MODEL");
        }
        (code.clone(), words.replace("request.MODEL", "MODEL"))
    })
}

/// A model that answers, and definitions of it with one member changed.
fn with(main: &Value, key: &str, value: Value) -> Value {
    let mut model = main.clone();
    model[key] = value;
    model
}

/// Every model value that a run of its own refuses.
fn wrong(main: &Value) -> Vec<Value> {
    let with = |key, value| with(main, key, value);
    vec![
        with("max_output_tokens", json!("many")),
        with("max_output_tokens", json!(0)),
        with("max_tokens", json!(1)),
        with("modle", json!(1)),
        with("timeout", json!("soon")),
        with("timeout", json!(-1)),
        with("retry_attempts", json!(-1)),
        with("extra", json!({"host": true})),
        with("extra", json!({"extra": {"host": true}})),
        with("extra", json!({"model": "x"})),
        with("extra", json!({"name": "x"})),
        with("extra", json!(5)),
        json!({"providers": []}),
        json!({"providers": "x"}),
        json!({"providers": [null]}),
        json!({"providers": ["x"]}),
        json!({"providers": [{"providers": []}]}),
        json!({"providers": [main], "timeout": 1}),
        json!("anthropic:"),
        with("provider", json!("nope")),
        with("context_window_tokens", json!(3)),
    ]
}

/// The run's own definition that `place` is compared with.
fn beside(place: &str, value: &Value, main: &Value) -> Value {
    if place.ends_with("member") {
        json!({"model_config": {"providers": [value]}})
    } else {
        definition("run", value, main).unwrap()
    }
}

/// Whether `subagent.definition.normalize`, which takes one definition, can hold `place`.
fn normalizes(place: &str) -> bool {
    place.contains("subagent")
}

#[test]
fn a_childs_model_is_judged_as_the_runs_is_on_every_way_in() {
    let stub = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let main =
        json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k"});
    let wrong = wrong(&main);
    let taken = [
        with(&main, "max_output_tokens", json!(5.0)),
        with(&main, "timeout", json!(3)),
        with(&main, "extra", json!({"x_vendor": 1})),
        // (a model configuration passes an effort on to its provider)
        with(&main, "reasoning_effort", json!("bogus")),
        json!("openai_chat:m"),
        json!(""),
        json!(null),
    ];
    let mut differs = Vec::new();
    for value in wrong.iter().chain(&taken) {
        let refused = wrong.contains(value);
        for entrance in ENTRANCES {
            for place in &PLACES[1..] {
                if entrance == "subagent.definition.normalize" && !normalizes(place) {
                    continue;
                }
                let Some(child) = definition(place, value, &main) else {
                    continue;
                };
                // a child is judged with the code and the words of `agent.run`: when the call that takes it is made,
                // by a session too. A string or a null that is taken as the run's own would call its provider.
                let run = if !refused && (value.is_string() || value.is_null()) {
                    None
                } else {
                    placeless(&enter(
                        "agent.run",
                        beside(place, value, &main),
                        &main,
                        &persistence,
                    ))
                };
                let got = placeless(&enter(entrance, child, &main, &persistence));
                // the comparison would pass for two values taken
                assert!(run.is_some() || !refused, "{place} {value}");
                if got != run {
                    differs.push(format!(
                        "{entrance} | {place} | {value}\n  run's: {run:?}\n  child: {got:?}"
                    ));
                }
            }
        }
    }
    assert!(differs.is_empty(), "{}", differs.join("\n"));
}

/// The calls that open or serve sessions refuse a bad child model themselves; those that call no model, or only put a
/// request together, leave it to the run.
#[test]
fn a_bad_child_model_is_refused_when_a_session_is_opened_or_served() {
    let stub = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let main =
        json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k"});
    let agent = json!({"model_config": main, "persistence_handle": persistence});
    let opened = data("session.start", json!({ "agent": agent }));
    let id = opened["session_id"].clone();
    data("handle.close", json!({"handle": opened["handle"]}));
    let mut wrong_at = Vec::new();
    for value in wrong(&main) {
        for place in &PLACES[1..] {
            let Some(mut child) = definition(place, &value, &main) else {
                continue;
            };
            let run = placeless(&enter("agent.run", child.clone(), &main, &persistence));
            child["persistence_handle"] = json!(persistence);
            for (op, mut request) in [
                ("session.start", json!({})),
                ("session.load", json!({ "session_id": id })),
                ("session.serve_acp", json!({})),
                ("session.serve_http", json!({})),
            ] {
                request["agent"] = child.clone();
                let got = placeless(&refusal(&call(op, request)));
                if got != run {
                    wrong_at.push(format!("{op} | {place} | {value}: {got:?}, run's {run:?}"));
                }
            }
            // What they do refuse is the definition's form, which the run refuses with the same code.
            let left = |got: Refusal| {
                got.is_none_or(|(code, _)| {
                    run.as_ref()
                        .is_some_and(|run| run.0 == code || code == "invalid_type")
                })
            };
            for (op, request) in [
                // (a definition of the wrong form is refused here as it is everywhere)
                ("session.list", json!({ "agent": child })),
                ("session.search", json!({"agent": child, "query": "x"})),
                ("agent.request.compose", json!({ "request": child })),
                ("agent.request.layer", json!({ "layers": [child] })),
                ("agent.host_runner.prepare", json!({ "config": child })),
            ] {
                let got = refusal(&call(op, request));
                if !left(got.clone()) {
                    wrong_at.push(format!("{op} | {place} | {value}: {got:?}"));
                }
            }
        }
    }
    assert!(wrong_at.is_empty(), "{}", wrong_at.join("\n"));
    let mut child = definition("subagent", &with(&main, "timeout", json!(-1)), &main).unwrap();
    child["persistence_handle"] = json!(persistence);
    let out = call("session.delete", json!({"agent": child, "session_id": id}));
    assert_eq!(out["ok"], true, "{out}");
}

/// Values of a child's model beyond those a run always refuses, and two valid ones; each with the places where
/// putting the request together refuses it.
fn beyond(main: &Value) -> Vec<(Value, &'static [&'static str])> {
    let set = |key, value| with(main, key, value);
    let url = main["base_url"].clone();
    const NONE: &[&str] = &[];
    const CHILD: &[&str] = &["subagent", "nested subagent"];
    const DRAFTS: &[&str] = &["draft", "draft cascade member"];
    const DRAFT: &[&str] = &["draft"];
    const MEMBER: &[&str] = &["draft cascade member"];
    // (an unknown provider and a too small context window are left out: the run's own code for them is not settled)
    vec![
        (set("model", json!(5)), MEMBER),
        (json!(5), CHILD),
        (json!(true), CHILD),
        (json!([]), CHILD),
        (json!({"host": false}), NONE),
        (json!({"host": null}), NONE),
        (json!({"host": true}), NONE),
        (set("extra", json!({"x_vendor": 1})), NONE),
        (set("extra", json!({"host": false})), NONE),
        (json!({"host": true, "extra": {"x": 1}}), NONE),
        (json!({"host": false, "extra": {"x": 1}}), NONE),
        (set("reasoning_display", json!("bogus")), NONE),
        (set("cost_rate_provenance", json!({"source": 5})), DRAFT),
        (set("prompt_cost_per_million_tokens", json!(-1)), NONE),
        (set("extra_headers", json!("bad")), NONE),
        (set("temperature", json!("hot")), DRAFTS),
        (set("connect_timeout", json!(0)), NONE),
        (set("headers_timeout", json!(-1)), NONE),
        (set("idle_timeout", json!(0)), NONE),
        (set("retry_backoff_base", json!(0)), NONE),
        (set("retry_backoff_max", json!(0)), NONE),
        (set("sse_max_line_bytes", json!(0)), NONE),
        (set("images", json!("yes")), DRAFTS),
        (set("preserve_thinking", json!("yes")), DRAFTS),
        // (a member of a cascade does not declare these three)
        (set("store", json!("yes")), DRAFT),
        (set("anthropic_prompt_caching", json!("yes")), DRAFT),
        (set("stream_options_include_usage", json!("yes")), DRAFT),
        (
            json!({"provider": "anthropic", "name": "n", "api_key": "k", "base_url": url,
                   "reasoning_effort": "bogus"}),
            NONE,
        ),
        (
            json!({"provider": "gemini", "name": "n", "api_key": "k", "base_url": url,
                   "reasoning_effort": "bogus"}),
            NONE,
        ),
        // a valid child, with a timeout it inherits and with one of its own
        (main.clone(), NONE),
        (set("timeout", json!(5)), NONE),
    ]
}

/// `agent.request.compose` and `agent.request.layer` only put a request together. They judge the form of what they
/// hold, by the request's types: a child's `model` is a string or an object, and a draft is a model configuration,
/// whose declared members have their kinds. Everything else is the run's to judge. Each value is listed with the
/// places where both answer `invalid_type`; at every other place both take it.
#[test]
fn a_request_is_put_together_around_a_child_model_and_the_run_judges_it() {
    let stub = Model::new("ok");
    let main =
        json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k"});
    let parent = with(&main, "timeout", json!(7));
    let mut wrong_at = Vec::new();
    for (value, refused_at) in &beyond(&main) {
        for place in &PLACES[1..] {
            let Some(child) = definition(place, value, &parent) else {
                continue;
            };
            let expected = refused_at.contains(place).then_some("invalid_type");
            for (op, request) in [
                ("agent.request.compose", json!({ "request": child })),
                ("agent.request.layer", json!({ "layers": [child] })),
            ] {
                let got = refusal(&call(op, request));
                if got.as_ref().map(|(code, _)| code.as_str()) != expected {
                    wrong_at.push(format!("{op} | {place} | {value}: {got:?}"));
                }
            }
        }
    }
    assert!(wrong_at.is_empty(), "{}", wrong_at.join("\n"));
}

#[test]
fn every_such_value_of_a_childs_model_is_judged_as_a_run_judges_it_on_every_way_in() {
    let stub = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let main =
        json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k"});
    let parent = with(&main, "timeout", json!(7));
    // A host draft that nothing serves is the one value the ways in answer differently, by design: an agent's options
    // do not say what a host serves, and a session says that its request names no host.
    let unnamed = placeless(&Some((
        "invalid_argument".to_string(),
        "speculative_draft_model: it runs in the host, and the request names no agent_host that serves it"
            .to_string(),
    )));
    let mut differs = Vec::new();
    for (value, _) in &beyond(&main) {
        for place in &PLACES[1..] {
            let Some(child) = definition(place, value, &parent) else {
                continue;
            };
            let run = placeless(&enter("agent.run", child.clone(), &parent, &persistence));
            // a `model` that is no name has one code, wherever the child's model stands
            if *value == with(&main, "model", json!(5)) {
                let code = run.as_ref().map(|(code, _)| code.as_str());
                assert_eq!(code, Some("invalid_type"), "{place}");
            }
            for entrance in &ENTRANCES[1..] {
                if *entrance == "subagent.definition.normalize" && !normalizes(place) {
                    continue;
                }
                let got = placeless(&enter(entrance, child.clone(), &parent, &persistence));
                let unserved = *place == "draft" && *value == json!({"host": true});
                let expected = match *entrance {
                    "agent.options.validate" if unserved => None,
                    "session.start and a turn" | "session.load and a turn" if unserved => {
                        unnamed.clone()
                    }
                    _ => run.clone(),
                };
                if got != expected {
                    differs.push(format!(
                        "{entrance} | {place} | {value}\n  run's: {run:?}\n  child: {got:?}"
                    ));
                }
            }
        }
    }
    assert!(differs.is_empty(), "{}", differs.join("\n"));
}

#[test]
fn a_subagent_has_no_host_draft() {
    let stub = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let main =
        json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k"});
    for place in ["subagent", "nested subagent", "subagent cascade member"] {
        for entrance in ENTRANCES {
            let child = definition(place, &json!({"host": true}), &main).unwrap();
            let got = enter(entrance, child, &main, &persistence);
            let fits = got.as_ref().is_some_and(|(code, words)| {
                code == "invalid_argument" && words.contains("unknown option 'host'")
            });
            assert!(fits, "{entrance} | {place}: {got:?}");
        }
    }
}

/// An agent host with a handler of each kind of `handlers` that no test calls.
fn agent_host(handlers: u32) -> Value {
    use std::ffi::{c_char, c_void, CStr, CString};
    // only told of things here: nothing asks one of its functions for an answer
    unsafe extern "C" fn ignore(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {}
    let options = CString::new(json!({ "handlers": handlers }).to_string()).unwrap();
    let out = unsafe {
        super::c_api::ish_ffi_agent_host_open_completion(
            options.as_ptr(),
            Some(ignore),
            std::ptr::null_mut(),
            0,
        )
    };
    let text = unsafe { CStr::from_ptr(out).to_string_lossy().into_owned() };
    unsafe { super::ish_ffi_free(out) };
    let out: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(out["ok"], true, "{out}");
    out["data"]["handle"].clone()
}

#[test]
fn a_host_model_providers_timeout_is_not_read_for_a_draft_or_a_subagent() {
    let host = agent_host(super::completion::HANDLER_MODEL);
    let child = json!({"name": "c", "description": "d", "model": {"name": "s"}});
    // read as seconds, it would be refused when the child's model is made
    let agent = json!({"model_config": {"timeout": -1},
        "speculative_draft_model": {"name": "d"}, "subagents": [child]});
    let out = call(
        "agent.configuration",
        json!({"agent": agent, "agent_host": host}),
    );
    assert_eq!(out["ok"], true, "{out}");
}

#[test]
fn a_host_draft_is_judged_the_same_on_every_way_in() {
    let stub = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let main =
        json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k"});
    let definition =
        |draft: &Value| json!({"model_config": main, "speculative_draft_model": draft});
    let mut wrong = Vec::new();
    for (draft, code, says) in [
        (
            json!({"host": "yes"}),
            "invalid_type",
            ".host must be a boolean",
        ),
        (
            json!({"host": 1, "name": "d"}),
            "invalid_type",
            ".host must be a boolean",
        ),
        (
            json!({"host": true, "modle": 1}),
            "invalid_argument",
            "unknown option 'modle'",
        ),
        (
            json!({"host": true, "name": "d"}),
            "invalid_argument",
            "unknown option 'name'",
        ),
        (
            json!({"host": true, "max_tokens": 1}),
            "invalid_argument",
            "unknown option 'max_tokens'",
        ),
        (
            json!({"host": true, "images": "yes"}),
            "invalid_type",
            ".images must be a boolean",
        ),
        (
            json!({"providers": [{"host": true}]}),
            "invalid_argument",
            "unknown option 'host'",
        ),
    ] {
        for entrance in &ENTRANCES[..6] {
            let got = enter(entrance, definition(&draft), &main, &persistence);
            let fits = got
                .as_ref()
                .is_some_and(|(got, words)| got == code && words.contains(says));
            if !fits {
                wrong.push(format!("{entrance} | {draft}: {got:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // false is as if it were not given
    let draft = json!({"host": false, "name": "d", "max_output_tokens": 5});
    for entrance in &ENTRANCES[..6] {
        let got = enter(entrance, definition(&draft), &main, &persistence);
        assert_eq!(got, None, "{entrance}");
    }
    // a draft nothing serves: a run and an agent's configuration say the same
    let unserved = definition(&json!({"host": true}));
    let ran = run(unserved.clone());
    assert!(ran.is_some(), "a host draft ran without its function");
    let configured = enter("agent.configuration", unserved.clone(), &main, &persistence);
    assert_eq!(configured, ran);
    let host = agent_host(super::completion::HANDLER_DRAFT_MODEL);
    let served = json!({"agent": unserved, "agent_host": host});
    let out = call("agent.configuration", served);
    assert_eq!(out["ok"], true, "{out}");
}

#[test]
fn a_normalized_definition_is_one_that_normalize_and_a_run_take() {
    let stub = Model::new("ok");
    let main =
        json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k"});
    let model =
        |limit: Value| json!({"name": "m", "max_output_tokens": limit, "extra": {"x_vendor": 1}});
    let definition = |limit: Value| {
        let member = model(limit.clone());
        json!({"name": "c", "description": "d", "model": model(limit),
            "subagents": [{"name": "n", "description": "d", "model": {"providers": [member]}}]})
    };
    let normalize = |definition: &Value| {
        let out = call(
            "subagent.definition.normalize",
            json!({ "definition": definition }),
        );
        out["data"]["definition"].clone()
    };
    let first = normalize(&definition(json!(5.0)));
    assert_eq!(first, definition(json!(5)));
    assert_eq!(normalize(&first), first);
    let agent = json!({"model_config": main, "subagents": [first]});
    assert_eq!(run(agent), None);
}

#[test]
fn a_timeout_a_run_refuses_is_refused_by_an_agents_configuration_with_a_host_model() {
    let host = agent_host(super::completion::HANDLER_MODEL);
    let out = call(
        "agent.configuration",
        json!({"agent": {"timeout": -1}, "agent_host": host}),
    );
    assert_eq!(out["code"], "invalid_argument", "{out}");
}

#[test]
fn a_host_draft_a_runners_configuration_writes_stays_as_written() {
    let prepare = |draft: Value| {
        let out = call(
            "agent.host_runner.prepare",
            json!({"config": {"speculative_draft_model": draft},
                "model_config": {"name": "m"}, "speculative_draft_model": true}),
        );
        out["data"]["request"]["speculative_draft_model"].clone()
    };
    let wrong = json!({"host": true, "modle": 1});
    assert_eq!(prepare(wrong.clone()), wrong);
    assert_eq!(prepare(json!({"host": false})), json!({"host": true}));
}

/// The entrances of the C ABI that run an agent, and the values a session is opened with.
#[test]
fn a_child_model_that_is_taken_opens_a_session_and_the_c_abi_refuses_a_bad_one() {
    use std::ffi::{CStr, CString};
    let stub = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let main =
        json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k"});
    // the v2, v3 and completion-mode entrances
    let by_c_abi = |mut definition: Value| {
        unsafe extern "C" fn ignore(
            _: u64,
            _: *const std::ffi::c_char,
            _: *const std::ffi::c_char,
            _: *mut std::ffi::c_void,
        ) {
        }
        definition["user_prompt"] = json!("hi");
        let payload = CString::new(definition.to_string()).unwrap();
        let read = |out: *mut std::ffi::c_char| unsafe {
            let text = CStr::from_ptr(out).to_string_lossy().into_owned();
            super::ish_ffi_free(out);
            refusal(&serde_json::from_str(&text).unwrap())
        };
        let none = std::ptr::null_mut;
        unsafe {
            [
                read(super::c_api::ish_ffi_agent_run_callbacks_v2(
                    payload.as_ptr(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    none(),
                )),
                read(super::c_api::ish_ffi_agent_run_callbacks_v3(
                    payload.as_ptr(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    none(),
                )),
                read(super::c_api::ish_ffi_agent_run_completion_v2(
                    payload.as_ptr(),
                    Some(ignore),
                    none(),
                    std::ptr::null(),
                    0,
                    0,
                )),
            ]
        }
    };
    for place in &PLACES[1..] {
        let bad = definition(place, &with(&main, "modle", json!(1)), &main).unwrap();
        let want = run(bad.clone());
        assert_eq!(by_c_abi(bad), [want.clone(), want.clone(), want], "{place}");
    }
    let id = {
        let agent = json!({"model_config": main, "persistence_handle": persistence});
        let opened = data("session.start", json!({ "agent": agent }));
        data("handle.close", json!({"handle": opened["handle"]}));
        opened["session_id"].clone()
    };
    for value in [
        with(&main, "extra", json!({"x_vendor": 1})),
        json!(""),
        json!(null),
        json!("openai_chat:m"),
    ] {
        for place in &PLACES[1..] {
            let Some(mut child) = definition(place, &value, &main) else {
                continue;
            };
            child["persistence_handle"] = json!(persistence);
            for (op, mut request) in [
                ("session.start", json!({})),
                ("session.load", json!({ "session_id": id })),
            ] {
                request["agent"] = child.clone();
                let opened = call(op, request);
                assert_eq!(opened["ok"], true, "{op} | {place} | {value}: {opened}");
                data("handle.close", json!({"handle": opened["data"]["handle"]}));
            }
        }
    }
    // `false` is as if it were not given, for a draft
    let draft = with(&main, "host", json!(false));
    let taken = by_c_abi(definition("draft", &draft, &main).unwrap());
    assert_eq!(taken, [None, None, None]);
}

#[test]
fn what_only_the_model_layer_refuses_of_the_runs_model_is_an_argument_on_every_way_in() {
    let stub = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let main =
        json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k"});
    let unknown = with(&main, "provider", json!("nope"));
    let small = with(&main, "context_window_tokens", json!(3));
    let provider = "Unsupported model provider 'nope'";
    let window = "context_window_tokens must be at least 4";
    for (value, says) in [
        (unknown.clone(), provider),
        (small.clone(), window),
        (json!({"providers": [unknown]}), provider),
        (json!({"providers": [main, small]}), window),
    ] {
        let mut answers = Vec::new();
        // (`agent.options.validate` reads no member of a model configuration; `subagent.definition.normalize`
        // has no model of a run)
        for entrance in ENTRANCES {
            // a provider Rust does not run is one the host serves: `prepare` takes it
            let host_serves = entrance == "agent.host_runner.prepare and agent.run"
                && value["provider"] == "nope";
            if host_serves {
                let prepare = json!({"config": {}, "model_config": value});
                data("agent.host_runner.prepare", prepare);
            } else if !["agent.options.validate", "subagent.definition.normalize"]
                .contains(&entrance)
            {
                let definition = definition("run", &value, &main).unwrap();
                answers.push((entrance, enter(entrance, definition, &main, &persistence)));
            }
        }
        let generate = json!({"model_config": value, "prompt": "hi"});
        answers.push(("model.generate", refusal(&call("model.generate", generate))));
        for (entrance, answer) in answers {
            let (code, words) = answer.unwrap_or_else(|| panic!("{entrance} takes {value}"));
            assert_eq!(code, "invalid_argument", "{entrance} {value}: {words}");
            assert!(words.contains(says), "{entrance} {value}: {words}");
        }
    }
}

/// Some SDKs leave an empty text out and the others send it: `model: ""` beside `model_config` is no second model.
#[test]
fn an_empty_model_beside_a_model_configuration_is_not_given_on_every_way_in() {
    let stub = Model::new("ok");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let main =
        json!({"name": "m", "provider": "openai_chat", "base_url": stub.url, "api_key": "k"});
    let both = json!({"model": "", "model_config": main});
    let mut refused = Vec::new();
    for entrance in ENTRANCES {
        let answer = match entrance {
            // (the one definition it takes is a sub-agent's, which has no `model_config`)
            "subagent.definition.normalize" => continue,
            // the harness's way in passes one of the two on
            "agent.host_runner.prepare and agent.run" => {
                let prepare = json!({"config": {"model": ""}, "model_config": main});
                let prepared = call("agent.host_runner.prepare", prepare);
                refusal(&prepared).or_else(|| run(prepared["data"]["request"].clone()))
            }
            _ => enter(entrance, both.clone(), &main, &persistence),
        };
        if let Some(refused_as) = answer {
            refused.push(format!("{entrance}: {refused_as:?}"));
        }
    }
    // through the core's own entrance too, whose request no walk has read
    let mut core = both.clone();
    core["user_prompt"] = json!("hi");
    let answer: Value =
        serde_json::from_str(&super::ish_invoke_json("agent.run", &core.to_string())).unwrap();
    if let Some(refused_as) = refusal(&answer) {
        refused.push(format!("the core's own agent.run: {refused_as:?}"));
    }
    assert!(refused.is_empty(), "{}", refused.join("\n"));
}
