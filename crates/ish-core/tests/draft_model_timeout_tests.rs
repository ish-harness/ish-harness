//! The model of a draft or a sub-agent that sets no `timeout` takes the run's model's: an endpoint that never
//! answers does not hold the run.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

mod model_stub;

use serde_json::{json, Value};
use std::time::Duration;

/// A model configuration of the server at `url`, with `timeout` when one is given.
fn configured(url: &str, timeout: Option<u64>) -> Value {
    let mut config =
        json!({"provider": "openai_chat", "name": "m", "base_url": url, "api_key": "k"});
    if let Some(seconds) = timeout {
        config["timeout"] = json!(seconds);
    }
    config
}

#[test]
fn a_silent_draft_ends_with_the_runs_timeout_or_its_own() {
    let silent = model_stub::silent();
    let (main, _) = model_stub::model(Vec::new());
    let main = |timeout| configured(&main, timeout);
    let draft = |timeout| configured(&silent, timeout);
    for members in [
        // the request's timeout
        json!({"timeout": 3, "model_config": main(None), "speculative_draft_model": draft(None)}),
        // the run model's own
        json!({"model_config": main(Some(3)), "speculative_draft_model": draft(None)}),
        // the draft's own wins
        json!({"timeout": 600, "model_config": main(None), "speculative_draft_model": draft(Some(3))}),
        // a member of the draft's cascade
        json!({"timeout": 3, "model_config": main(None),
            "speculative_draft_model": {"providers": [draft(None)]}}),
    ] {
        let out = model_stub::run(members.clone());
        assert_eq!(out["ok"], false, "{members}: {out}");
    }
}

#[test]
fn a_silent_subagent_ends_with_the_runs_timeout() {
    let silent = model_stub::silent();
    let task = json!({"subagent_name": "c", "prompt": "work"});
    let (main, asked) = model_stub::model(vec![("task", task)]);
    let out = model_stub::run(json!({
        "timeout": 3,
        "model_config": configured(&main, None),
        "subagents": [{"name": "c", "model": configured(&silent, None)}],
    }));
    assert_eq!(out["ok"], true, "{out}");
    // the parent went on after the child's failure
    assert_eq!(asked.lock().unwrap().len(), 2, "{out}");
}

#[test]
fn a_runs_timeout_limits_each_member_of_a_cascade_that_sets_none() {
    let silent = model_stub::silent();
    let member = |timeout| configured(&silent, timeout);
    let members = json!([member(None), member(None)]);
    let out = model_stub::run(json!({"timeout": 3, "model_config": {"providers": members}}));
    assert_eq!(out["ok"], false, "{out}");

    // a member that sets one keeps it: it answers later than the run's, which ended the one before it
    let (slow, asked) = model_stub::slow(Duration::from_secs(3), Vec::new());
    let members = json!([member(None), configured(&slow, Some(30))]);
    let out = model_stub::run(json!({"timeout": 1, "model_config": {"providers": members}}));
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(asked.lock().unwrap().len(), 1, "{out}");
}
