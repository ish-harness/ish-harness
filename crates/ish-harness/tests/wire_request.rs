//! What Rust receives: the request of a call, read from the core's ABI trace (`ISH_ABI_TRACE_FILE`, one `operation<TAB>json` line per call).

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::types::{
    AgentRunRequest, RemoteAgentRunRequest, ScratchpadSetRequest, SubagentDefinition,
};
use ish_harness::*;
use serde_json::json;

#[test]
fn the_request_rust_receives_holds_the_argument_and_the_class_not_the_requests_own_values() {
    // the core reads the variable once, at its first call: this binary has this one test
    let trace = std::env::temp_dir().join(format!("ish-wire-request-{}.trace", std::process::id()));
    let _ = std::fs::remove_file(&trace);
    unsafe { std::env::set_var("ISH_ABI_TRACE_FILE", &trace) };

    // a positional member set on the request is replaced by the argument
    let scratch = Scratchpad::new(ScratchpadOptions::new()).unwrap();
    let request = ScratchpadSetRequest::new().key("from-request");
    scratch
        .set_with("from-argument", json!(1), request)
        .unwrap();

    // a member the class carries is the class's, not the request's own
    let remote = RemoteAgent::new().url("http://class-url.invalid/");
    let request = RemoteAgentRunRequest::new().url("http://request-url.invalid/");
    let _ = remote.run_with("hello", request);

    // a native subagent definition reaches Rust under its wire key `subagents`
    let agent = Agent::new().subagent_definitions([SubagentDefinition::new()
        .name("helper")
        .instructions("Help.")]);
    let _ = agent.run("hello");

    // an empty list or map a call gives is the call's own value: it lies over the agent's, as in every SDK
    let carrying = Agent::new()
        .model_config(json!({"provider": "openai_chat", "name": "carrying", "base_url": "http://127.0.0.1:9/v1", "api_key": "fixture"}))
        .known_secrets(["agent-secret-1"])
        .initial_source_data([("note", "agent")]);
    let none = AgentRunRequest::new()
        .known_secrets(Vec::<String>::new())
        .initial_source_data(Vec::<(String, String)>::new());
    let _ = carrying.run_with("hello", none);
    let _ = carrying.run("hello");

    // a session, its load and a validation layer the agent's own members alone: no prompt and no run option
    let alone = Agent::new()
        .model_config(json!({"provider": "openai_chat", "name": "fixture", "base_url": "http://127.0.0.1:9/v1", "api_key": "fixture"}))
        .instructions("alone");
    alone.validate().unwrap();
    let session = alone.start_session().unwrap();
    let id = session.id().unwrap();
    session.close().unwrap();
    alone.load_session(&id).unwrap().close().unwrap();

    let seen = std::fs::read_to_string(&trace).expect("the core wrote its trace");
    let line = |operation: &str| {
        seen.lines()
            .find(|line| line.starts_with(&format!("{operation}\t")))
            .unwrap_or_else(|| panic!("no {operation} call in the trace:\n{seen}"))
            .to_string()
    };
    let set = line("scratchpad.set");
    assert!(set.contains("from-argument"), "{set}");
    assert!(!set.contains("from-request"), "{set}");
    let run = line("remote_agent.run");
    assert!(run.contains("class-url.invalid"), "{run}");
    assert!(!run.contains("request-url.invalid"), "{run}");
    let sent = seen
        .lines()
        .filter(|line| line.contains("\"helper\""))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        sent.contains("\"subagents\":[{"),
        "the definition did not reach Rust as `subagents`:\n{seen}"
    );
    assert!(!sent.contains("subagent_definitions"), "{sent}");
    let composed: Vec<serde_json::Value> = seen
        .lines()
        .filter_map(|line| line.strip_prefix("agent.request.compose\t"))
        .filter(|sent| sent.contains("\"carrying\""))
        .map(|sent| serde_json::from_str::<serde_json::Value>(sent).unwrap()["request"].take())
        .collect();
    let given = |run: usize| {
        (
            &composed[run]["known_secrets"],
            &composed[run]["initial_source_data"],
        )
    };
    assert_eq!(composed.len(), 2, "{seen}");
    assert_eq!(given(0), (&json!([]), &json!({})), "{seen}");
    // the trace writes no secret: the one that reached Rust is the agent's, as the call gave none
    assert_eq!(
        given(1),
        (&json!(["<redacted>"]), &json!({"note": "agent"})),
        "{seen}"
    );
    let layers: Vec<usize> = seen
        .lines()
        .filter_map(|line| line.strip_prefix("agent.request.layer\t"))
        .filter(|sent| sent.contains("\"instructions\":\"alone\""))
        .map(|sent| {
            let sent: serde_json::Value = serde_json::from_str(sent).unwrap();
            sent["layers"].as_array().unwrap().len()
        })
        .collect();
    assert_eq!(layers, [1, 1, 1], "{seen}");
    let _ = std::fs::remove_file(&trace);
}
