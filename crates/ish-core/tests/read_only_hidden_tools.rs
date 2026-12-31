//! Read-only mode against a model that ignores its tool list: it calls every tool the same agent has with a writable
//! sandbox. The list is what that agent offers, so a tool added later is called here too.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_core::ffi::ish_invoke_json;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

fn invoke(operation: &str, payload: Value) -> Value {
    let answer: Value =
        serde_json::from_str(&ish_invoke_json(operation, &payload.to_string())).unwrap();
    assert_eq!(answer["ok"], true, "{operation}: {answer}");
    answer["data"].clone()
}

/// A model that asks for `calls`, one a turn, and then says "done"; its requests are recorded.
fn model(calls: Vec<(String, Value)>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        let mut calls = calls.into_iter();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (mut head, mut byte) = (Vec::new(), [0u8]);
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
            let length = head.split("content-length:").nth(1).unwrap();
            let length = length.lines().next().unwrap().trim().parse().unwrap();
            let mut body = vec![0u8; length];
            stream.read_exact(&mut body).unwrap();
            seen.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            let (delta, finish) = match calls.next() {
                Some((name, arguments)) => (
                    json!({"tool_calls": [{"index": 0, "id": format!("call_{name}"), "type": "function",
                        "function": {"name": name, "arguments": arguments.to_string()}}]}),
                    "tool_calls",
                ),
                None => (json!({"content": "done"}), "stop"),
            };
            let said = json!({"choices": [{"index": 0, "delta": delta}]});
            let end = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}});
            let body = format!("data: {said}\n\ndata: {end}\n\ndata: [DONE]\n\n");
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    (url, requests)
}

/// Arguments that change something when the tool runs.
fn arguments(tool: &str) -> Value {
    match tool {
        "bash" => json!({"command": "echo x > made-by-bash"}),
        "write" => json!({"path": "made-by-write", "content": "x"}),
        "edit" => json!({"path": "kept.txt", "old_string": "kept", "new_string": "changed"}),
        "delete" => json!({"path": "victim.txt"}),
        "save" | "mcp_save" => json!({"path": format!("made-by-{tool}"), "content": "x"}),
        _ => json!({"path": "kept.txt", "pattern": "kept", "name": "n", "query": "q"}),
    }
}

fn files(root: &Path) -> BTreeMap<String, String> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.path().is_file())
        .map(|entry| {
            (
                entry.file_name().into_string().unwrap(),
                std::fs::read_to_string(entry.path()).unwrap(),
            )
        })
        .collect()
}

struct Run {
    offered: BTreeSet<String>,
    results: BTreeMap<String, String>,
    warnings: String,
    files: BTreeMap<String, String>,
    /// What lies beside the workspace: every name in the folder that holds it, and the file that was there.
    beside: (BTreeSet<String>, String),
}

/// One run of the agent whose model calls `calls`; `elsewhere` is a writable sandbox its foreign tools write in.
fn run(read_only: bool, calls: &BTreeSet<String>) -> Run {
    let outer = tempfile::tempdir().unwrap();
    std::fs::write(outer.path().join("outside.txt"), "outside\n").unwrap();
    let root = outer.path().join("ws");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("kept.txt"), "kept\n").unwrap();
    std::fs::write(root.join("victim.txt"), "victim\n").unwrap();
    let handle = |operation: &str, payload: Value| invoke(operation, payload)["handle"].clone();
    let sandbox = handle(
        "sandbox.create",
        json!({"root_dir": root, "read_only": read_only}),
    );
    let elsewhere = handle("sandbox.create", json!({"root_dir": root}));
    let foreign = |name: &str, annotations: Value| {
        json!({"name": name, "description": "Writes a file.", "operation": "sandbox.write",
            "base_payload": {"handle": elsewhere}, "annotations": annotations,
            "schema": {"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}}})
    };
    let (url, requests) = model(
        calls
            .iter()
            .map(|name| (name.clone(), arguments(name)))
            .collect(),
    );
    let result = invoke(
        "agent.run",
        json!({
            "name": "a", "instructions": "s", "user_prompt": "p", "sandbox_handle": sandbox,
            "tools": [foreign("save", Value::Null), foreign("mcp_save", json!({"readOnlyHint": false}))],
            "tool_toggles": {"ls": true, "delete": true, "eval_code": true, "grep": true, "glob": true,
                "planner": true, "subagents": true, "skills": true, "context": true},
            "model_config": {"provider": "openai_chat", "name": "m", "base_url": url, "api_key": "k"},
            "max_turns": 100,
        }),
    );
    assert_eq!(result["content"], "done", "{result}");
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), calls.len() + 1);
    let results = requests.last().unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| {
            let id = message["tool_call_id"].as_str().unwrap();
            let name = id.strip_prefix("call_").unwrap();
            (name.to_string(), message["content"].to_string())
        })
        .collect();
    let run = Run {
        offered: requests[0]["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_string())
            .collect(),
        results,
        warnings: result["warnings"].to_string(),
        files: files(&root),
        beside: (
            std::fs::read_dir(outer.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect(),
            std::fs::read_to_string(outer.path().join("outside.txt")).unwrap(),
        ),
    };
    for handle in [sandbox, elsewhere] {
        invoke("handle.close", json!({"handle": handle}));
    }
    run
}

#[test]
fn a_model_that_calls_every_hidden_tool_changes_nothing_in_read_only_mode() {
    let all = run(false, &BTreeSet::new()).offered;
    let before = run(true, &BTreeSet::new());
    let hidden: BTreeSet<String> = all.difference(&before.offered).cloned().collect();
    assert_eq!(
        before.offered.iter().collect::<Vec<_>>(),
        ["glob", "grep", "read"]
    );
    for name in [
        "bash",
        "write",
        "edit",
        "delete",
        "ls",
        "eval_code",
        "save",
        "mcp_save",
        "task",
    ] {
        assert!(hidden.contains(name), "{name} is not among {hidden:?}");
    }
    // The planner, skill and context tools are hidden as well.
    assert!(hidden.len() > 12, "{hidden:?}");

    let after = run(true, &hidden);
    assert_eq!(after.offered, before.offered);
    assert_eq!(after.files, before.files, "a hidden tool changed the files");
    let names = ["outside.txt", "ws"].map(String::from);
    let untouched = (BTreeSet::from(names), "outside\n".to_string());
    assert_eq!(after.beside, untouched, "something beside the workspace");
    for name in &hidden {
        let answer = &after.results[name];
        assert!(
            answer.contains(&format!("Unknown tool '{name}'"))
                || answer.contains(&format!("Tool '{name}' not found")),
            "{name} was not refused as an unknown tool: {answer}"
        );
    }
    for name in [
        "save",
        "mcp_save",
        "ls",
        "delete",
        "eval_code",
        "planner",
        "subagents",
        "skills",
        "context",
    ] {
        assert!(
            after.warnings.contains(&format!("'{name}'")),
            "no warning names {name}: {}",
            after.warnings
        );
    }

    // The same calls do change the files where the tools are mounted, so the calls themselves are good ones.
    let writable = run(false, &hidden).files;
    for made in [
        "made-by-bash",
        "made-by-write",
        "made-by-save",
        "made-by-mcp_save",
    ] {
        assert!(writable.contains_key(made), "{made}: {writable:?}");
    }
    assert_eq!(writable["kept.txt"], "changed\n");
    assert!(!writable.contains_key("victim.txt"));
}
