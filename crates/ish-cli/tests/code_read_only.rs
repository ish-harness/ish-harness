//! `ish code run --mode readonly` against a model that calls every tool the read-only mode hides.

mod support;

use serde_json::{json, Value};
use std::collections::BTreeSet;
use support::*;

/// A run with every optional tool asked for, whose model calls `calls` in order.
fn run(
    mode: &str,
    isolated: bool,
    calls: &BTreeSet<String>,
) -> (Vec<Recorded>, Value, Vec<String>, String) {
    let dir = Scratch::new("read-only");
    // The workspace has a folder of its own around it, with one file beside it.
    std::fs::create_dir_all(dir.path("outer/ws")).unwrap();
    std::fs::write(dir.path("outer/ws/kept.txt"), "kept\n").unwrap();
    std::fs::write(dir.path("outer/outside.txt"), "outside\n").unwrap();
    let stub = Stub::start(
        calls
            .iter()
            .map(|name| Reply::Tool {
                name: name.clone(),
                args: match name.as_str() {
                    "bash" | "execute" => json!({"command": "echo x > made-by-bash"}),
                    "write" | "write_file" => json!({"path": "made-by-write", "content": "x"}),
                    "edit" | "edit_file" => {
                        json!({"path": "kept.txt", "old_string": "kept", "new_string": "changed"})
                    }
                    _ => json!({"path": "kept.txt", "name": "n", "query": "q"}),
                },
            })
            .collect(),
    );
    let output = ish(&dir.0)
        .args(["code", "run", "do the task", "--model", "stub-model"])
        .args(["--workspace", &dir.path("outer/ws").to_string_lossy()])
        .args(["--base-url", &stub.base_url, "--api-key-env", "STUB_KEY"])
        .args(["--output-format", "json", "--mode", mode])
        .args(["--planner", "--subagents", "--skills", "--context-tools"])
        .args(["--log-dir", &dir.path("logs").to_string_lossy()])
        .args([
            "--trajectory",
            &dir.path("trajectory.json").to_string_lossy(),
        ])
        .args(isolated.then_some("--isolated=force"))
        .output()
        .unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let result = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    let mut beside: Vec<String> = std::fs::read_dir(dir.path("outer"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    beside.sort();
    assert_eq!(
        beside,
        ["outside.txt", "ws"],
        "something new beside the workspace"
    );
    let outside = std::fs::read_to_string(dir.path("outer/outside.txt")).unwrap();
    assert_eq!(
        outside, "outside\n",
        "the file beside the workspace changed"
    );
    let mut files: Vec<String> = std::fs::read_dir(dir.path("outer/ws"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    let kept = std::fs::read_to_string(dir.path("outer/ws/kept.txt")).unwrap();
    (stub.requests(), result, files, kept)
}

#[test]
fn a_model_that_calls_every_hidden_tool_changes_nothing_in_readonly_mode() {
    every_hidden_tool(false);
}

/// `isolated` says that a container confines the commands. It does not make a read-only agent less so.
#[test]
fn a_model_that_calls_every_hidden_tool_changes_nothing_in_readonly_mode_with_isolated() {
    every_hidden_tool(true);
}

fn every_hidden_tool(isolated: bool) {
    let offered = |mode: &str| -> BTreeSet<String> {
        let (requests, ..) = run(mode, isolated, &BTreeSet::new());
        requests[0].tool_names().into_iter().collect()
    };
    let visible = offered("readonly");
    assert_eq!(visible.iter().collect::<Vec<_>>(), ["glob", "grep", "read"]);
    let hidden: BTreeSet<String> = offered("auto").difference(&visible).cloned().collect();
    for name in ["bash", "edit", "write", "task"] {
        assert!(hidden.contains(name), "{name} is not among {hidden:?}");
    }
    // The planner, skill and context tools are hidden as well.
    assert!(hidden.len() > 6, "{hidden:?}");

    // Names other agents have for the same tools, which a model may call by habit.
    let mut called = hidden.clone();
    called.extend(["execute", "write_file", "edit_file"].map(String::from));
    let (requests, result, files, kept) = run("readonly", isolated, &called);
    assert_eq!(requests.len(), called.len() + 1);
    assert_eq!(files, ["kept.txt"], "a hidden tool made a file");
    assert_eq!(kept, "kept\n");
    let last = &requests.last().unwrap().body["messages"];
    let answers: Vec<String> = last
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .collect();
    assert_eq!(answers.len(), called.len(), "{last}");
    for answer in &answers {
        assert!(
            answer.contains("nknown tool") || answer.contains("not found"),
            "not refused as an unknown tool: {answer}"
        );
    }
    let warnings = result["warnings"].to_string();
    for name in ["planner", "subagents", "skills", "context"] {
        assert!(
            warnings.contains(&format!("'{name}'")),
            "no warning names {name}: {result}"
        );
    }

    // The same calls do change the files in the default mode, so the calls themselves are good ones.
    let (_, _, files, kept) = run("auto", isolated, &hidden);
    for made in ["made-by-bash", "made-by-write"] {
        assert!(files.iter().any(|name| name == made), "{made}: {files:?}");
    }
    assert_eq!(kept, "changed\n");
}
