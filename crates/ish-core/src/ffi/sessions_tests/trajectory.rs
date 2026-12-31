//! The trajectory of a run and of a session, through the operations the SDKs call.

use super::{agent, data, drain, failure, store, Model};
use serde_json::{json, Value};

fn messages(trajectory: &Value) -> Vec<(&str, &str)> {
    trajectory["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| {
            (
                step["source"].as_str().unwrap(),
                step["message"].as_str().unwrap(),
            )
        })
        .collect()
}

#[test]
fn a_sessions_log_is_exported_after_each_turn_and_after_a_reload() {
    let model = Model::new("hello from the stub");
    let dir = tempfile::tempdir().unwrap();
    let persistence = store(&dir);
    let agent = agent(&model, &persistence);
    let opened = data("session.start", json!({"agent": agent}));
    let handle = opened["handle"].as_str().unwrap();
    for text in ["one", "two"] {
        let turn = data("session.prompt", json!({"handle": handle, "text": text}));
        drain(turn["stream"].as_str().unwrap());
    }
    let path = dir.path().join("out/trajectory.json");
    let exported = data(
        "session.trajectory",
        json!({"handle": handle, "path": path}),
    )["trajectory"]
        .clone();
    assert_eq!(exported["schema_version"], "ATIF-v1.7");
    assert_eq!(exported["session_id"], opened["session_id"]);
    assert_eq!(exported["agent"]["model_name"], "fixture");
    assert_eq!(
        messages(&exported),
        [
            ("user", "one"),
            ("agent", "hello from the stub"),
            ("user", "two"),
            ("agent", "hello from the stub"),
        ]
    );
    // Two calls of three and two tokens each.
    assert_eq!(exported["final_metrics"]["total_prompt_tokens"], 6);
    assert_eq!(exported["final_metrics"]["total_completion_tokens"], 4);
    let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(written, exported);

    data("handle.close", json!({"handle": handle}));
    let again = data(
        "session.load",
        json!({"agent": agent, "session_id": opened["session_id"]}),
    );
    let reloaded = data("session.trajectory", json!({"handle": again["handle"]}));
    assert_eq!(reloaded["trajectory"], exported);
    data("handle.close", json!({"handle": again["handle"]}));
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn a_runs_result_is_exported() {
    let model = Model::new("hello from the stub");
    let dir = tempfile::tempdir().unwrap();
    let result = data(
        "agent.run",
        json!({
            "user_prompt": "say hello",
            "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": model.url,
                             "api_key": "fixture"},
        }),
    );
    let path = dir.path().join("run.json");
    let exported =
        data("trace.trajectory", json!({"run": result, "path": path}))["trajectory"].clone();
    assert_eq!(exported["session_id"], result["trace_id"]);
    assert_eq!(
        messages(&exported)[1..],
        [("user", "say hello"), ("agent", "hello from the stub")]
    );
    assert_eq!(
        exported["steps"][2]["metrics"]["prompt_tokens"], 3,
        "{exported}"
    );
    assert_eq!(exported["final_metrics"]["total_prompt_tokens"], 3);
    let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(written, exported);
    // As an SDK sends the typed result back: every optional member it did not set is null.
    let mut typed = result.clone();
    typed["data"] = Value::Null;
    typed["model_usages"][0]["cost_rate_provenance"] = Value::Null;
    typed["model_usages"][0]["provider"] = Value::Null;
    for message in typed["history"].as_array_mut().unwrap() {
        for member in ["name", "tool_calls", "tool_call_id"] {
            message[member] = Value::Null;
        }
    }
    // An assistant message that only calls tools has null content, a reply without readable reasoning a null text.
    typed["history"].as_array_mut().unwrap().insert(
        2,
        json!({"role": "assistant", "content": null, "name": null, "tool_call_id": null,
               "tool_calls": [{"id": "c", "name": "read", "arguments": {}}]}),
    );
    typed["history"][3]["content"].as_array_mut().unwrap().push(
        json!({"type": "reasoning", "text": null, "signature": "s", "encrypted": null, "provider_data": null}),
    );
    let nulls = data(
        "trace.trajectory",
        json!({"run": typed, "model": null, "path": null}),
    )["trajectory"]
        .clone();
    assert_eq!(
        messages(&nulls)[1..],
        [
            ("user", "say hello"),
            ("agent", ""),
            ("agent", "hello from the stub")
        ]
    );
    assert_eq!(nulls["final_metrics"]["total_prompt_tokens"], 3);
    // The members the run left unset are absent from the wire form too.
    let mut unset = typed.clone();
    unset
        .as_object_mut()
        .unwrap()
        .insert("model_usages".into(), Value::Null);
    data("trace.trajectory", json!({"run": unset}));
    let refused = failure("trace.trajectory", json!({"run": {"content": "x"}}));
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
}
