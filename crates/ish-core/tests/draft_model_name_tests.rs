//! A draft's and a sub-agent's model given as a string, through `agent.run`. A binary of its own: a string names no
//! endpoint, so the test points the provider's variables at its server.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

#[allow(dead_code)] // each test binary uses its own part
mod model_stub;

use serde_json::json;
use std::collections::BTreeSet;

#[test]
fn a_prefixed_model_string_names_the_provider_and_the_model() {
    let (named, asked) = model_stub::model(Vec::new());
    std::env::set_var("OPENAI_BASE_URL", &named);
    std::env::set_var("OPENAI_API_KEY", "k");
    let task = json!({"subagent_name": "c", "prompt": "work"});
    let (main, _) = model_stub::model(vec![("task", task)]);
    let out = model_stub::run(json!({
        "model_config": {"provider": "openai_chat", "name": "main-m", "base_url": main, "api_key": "k"},
        "speculative_draft_model": "openai:draft-x",
        "subagents": [{"name": "c", "model": "openai:child-x"}],
    }));
    assert_eq!(out["ok"], true, "{out}");
    // (the sub-agent's own run asks the draft as well)
    let asked: BTreeSet<String> = asked.lock().unwrap().iter().cloned().collect();
    assert_eq!(
        asked,
        ["child-x", "draft-x"].map(String::from).into(),
        "{out}"
    );
}
