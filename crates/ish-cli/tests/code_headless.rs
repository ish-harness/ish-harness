//! `ish code` end to end against a stub model: configuration contract, exit statuses, JSON result, trajectory,
//! settings record, `--isolated`, version.

mod support;

use serde_json::{json, Value};
use std::io::Write;
use std::process::Stdio;
use support::*;

fn base_args<'a>(stub: &'a Stub, workspace: &'a Scratch) -> Vec<String> {
    vec![
        "code".into(),
        "run".into(),
        "do the task".into(),
        "--workspace".into(),
        workspace.path("ws").to_string_lossy().into_owned(),
        "--model".into(),
        "stub-model".into(),
        "--base-url".into(),
        stub.base_url.clone(),
        "--api-key-env".into(),
        "STUB_KEY".into(),
    ]
}

fn json_run(extra: &[&str]) -> (std::process::Output, Stub, Scratch) {
    let stub = Stub::start(vec![Reply::Text("all done".into())]);
    let dir = Scratch::new("json");
    let mut args = base_args(&stub, &dir);
    args.extend(["--output-format".into(), "json".into()]);
    args.extend(extra.iter().map(|s| s.to_string()));
    let output = ish(&dir.0).args(args).output().unwrap();
    (output, stub, dir)
}

#[test]
fn normal_run_exits_0_and_prints_one_json_line() {
    let (output, stub, _dir) = json_run(&[]);
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let stdout = text(&output.stdout);
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    let result: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(result["answer"], "all done");
    assert_eq!(result["stop_reason"], "end_turn");
    assert_eq!(result["turns"], 1);
    assert_eq!(result["usage"]["prompt_tokens"], 11);
    assert_eq!(result["exit_status"], 0);
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["model"], "stub-model");
    assert!(
        requests[0].path.ends_with("/chat/completions"),
        "{}",
        requests[0].path
    );
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer stub-secret")
    );
}

#[test]
fn default_request_carries_exactly_bash_read_edit_write() {
    let (output, stub, _dir) = json_run(&[]);
    assert_eq!(status(&output), 0);
    assert_eq!(
        stub.requests()[0].tool_names(),
        ["bash", "edit", "read", "write"]
    );
    let body = &stub.requests()[0].body;
    assert!(body.get("reasoning_effort").is_none(), "{body}");
    assert!(body.get("temperature").is_none(), "{body}");
    assert!(
        body.get("max_tokens").is_none() && body.get("max_completion_tokens").is_none(),
        "{body}"
    );
}

#[test]
fn readonly_mode_mounts_read_grep_glob() {
    let (output, stub, _dir) = json_run(&["--mode", "readonly"]);
    assert_eq!(status(&output), 0);
    assert_eq!(stub.requests()[0].tool_names(), ["glob", "grep", "read"]);
    assert!(
        stub.requests()[0].body.get("temperature").is_none(),
        "ish run sends no temperature"
    );
}

#[test]
fn text_mode_streams_answer_and_writes_result_json_to_the_log_dir() {
    let stub = Stub::start(vec![Reply::Text("streamed answer".into())]);
    let dir = Scratch::new("text");
    let logs = dir.path("logs");
    let mut args = base_args(&stub, &dir);
    args.extend(["--log-dir".into(), logs.to_string_lossy().into_owned()]);
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    assert!(text(&output.stdout).contains("streamed answer"));
    let result: Value = serde_json::from_str(
        std::fs::read_to_string(logs.join("result.json"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(result["answer"], "streamed answer");
    assert_eq!(result["stop_reason"], "end_turn");
    assert!(logs.join("ish-code.log").exists());
    // Not isolated and no log dir flag would have written nothing: nothing under /logs.
}

#[test]
fn text_mode_without_a_log_dir_ends_stderr_with_the_json_result() {
    let stub = Stub::start(vec![Reply::Text("hello".into())]);
    let dir = Scratch::new("stderr");
    let output = ish(&dir.0).args(base_args(&stub, &dir)).output().unwrap();
    assert_eq!(status(&output), 0);
    let result: Value = serde_json::from_str(&last_line(&output.stderr)).unwrap();
    assert_eq!(result["answer"], "hello");
}

#[test]
fn task_file_dash_reads_the_task_from_stdin_and_mentions_are_not_expanded() {
    let stub = Stub::start(vec![Reply::Text("ok".into())]);
    let dir = Scratch::new("stdin");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    std::fs::write(dir.path("ws/notes.txt"), "SECRET-NOTE-CONTENT").unwrap();
    let mut args = base_args(&stub, &dir);
    args.retain(|a| a != "do the task");
    args.retain(|a| a != "run");
    args.insert(1, "run".into());
    args.extend([
        "--task-file".into(),
        "-".into(),
        "--output-format".into(),
        "json".into(),
    ]);
    let mut child = ish(&dir.0)
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Read @notes.txt please\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let request = &stub.requests()[0];
    let messages = request.body["messages"].to_string();
    assert!(messages.contains("Read @notes.txt please"), "{messages}");
    assert!(!messages.contains("SECRET-NOTE-CONTENT"), "{messages}");
}

#[test]
fn flags_and_variables_reach_the_request_bytes_and_the_flag_wins() {
    let dir = Scratch::new("config");
    // Variables only.
    let stub = Stub::start(vec![Reply::Text("ok".into())]);
    let output = ish(&dir.0)
        .args([
            "code",
            "run",
            "x",
            "--workspace",
            &dir.path("ws").to_string_lossy(),
            "--output-format",
            "json",
        ])
        .env("ISH_MODEL", "env-model")
        .env("ISH_BASE_URL", &stub.base_url)
        .env("ISH_API_KEY_ENV", "OTHER_KEY")
        .env("OTHER_KEY", "other-secret")
        .env("ISH_PROVIDER_API", "chat-completions")
        .env("ISH_EFFORT", "high")
        .env("ISH_MAX_OUTPUT_TOKENS", "777")
        .env("ISH_CONTEXT_WINDOW", "50000")
        .env("ISH_IMAGES", "off")
        .output()
        .unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let request = &stub.requests()[0];
    assert_eq!(request.body["model"], "env-model");
    assert_eq!(request.header("authorization"), Some("Bearer other-secret"));
    assert_eq!(request.body["reasoning_effort"], "high");
    let limit = request
        .body
        .get("max_completion_tokens")
        .or_else(|| request.body.get("max_tokens"));
    assert_eq!(limit, Some(&json!(777)), "{}", request.body);
    // Flags over variables.
    let stub = Stub::start(vec![Reply::Text("ok".into())]);
    let output = ish(&dir.0)
        .args([
            "code",
            "run",
            "x",
            "--workspace",
            &dir.path("ws").to_string_lossy(),
            "--output-format",
            "json",
            "--model",
            "flag-model",
            "--effort",
            "low",
            "--base-url",
            &stub.base_url,
            "--api-key-env",
            "STUB_KEY",
        ])
        .env("ISH_MODEL", "env-model")
        .env("ISH_EFFORT", "high")
        .env("ISH_BASE_URL", "http://127.0.0.1:1/v1")
        .env("ISH_API_KEY_ENV", "OTHER_KEY")
        .output()
        .unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let request = &stub.requests()[0];
    assert_eq!(request.body["model"], "flag-model");
    assert_eq!(request.body["reasoning_effort"], "low");
    assert_eq!(request.header("authorization"), Some("Bearer stub-secret"));
}

#[test]
fn model_ids_are_passed_as_given_with_a_provider_api_set() {
    let dir = Scratch::new("prefix");
    let stub = Stub::start(vec![Reply::Text("ok".into())]);
    let output = ish(&dir.0)
        .args([
            "code",
            "run",
            "x",
            "--workspace",
            &dir.path("ws").to_string_lossy(),
            "--output-format",
            "json",
            "--model",
            "openai:org/model-x",
            "--provider-api",
            "chat-completions",
            "--base-url",
            &stub.base_url,
            "--api-key-env",
            "STUB_KEY",
        ])
        .output()
        .unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    assert_eq!(stub.requests()[0].body["model"], "openai:org/model-x");
}

#[test]
fn config_dir_set_reads_nothing_from_home() {
    let dir = Scratch::new("home");
    std::fs::create_dir_all(dir.path("home/.agents")).unwrap();
    std::fs::write(
        dir.path("home/.agents/AGENTS.md"),
        "HOME-INSTRUCTIONS-MARKER",
    )
    .unwrap();
    std::fs::write(dir.path("home/AGENTS.md"), "HOME-INSTRUCTIONS-MARKER").unwrap();
    let stub = Stub::start(vec![Reply::Text("ok".into())]);
    let config = dir.path("cfg");
    let mut args = base_args(&stub, &dir);
    args.extend([
        "--config-dir".into(),
        config.to_string_lossy().into_owned(),
        "--output-format".into(),
        "json".into(),
    ]);
    let output = ish(&dir.path("home")).args(args).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    assert!(!stub.requests()[0]
        .body
        .to_string()
        .contains("HOME-INSTRUCTIONS-MARKER"));
    assert!(config.exists());
}

#[test]
fn exit_2_for_bad_configuration_with_a_json_result_and_no_request() {
    let stub = Stub::start(vec![]);
    let dir = Scratch::new("badcfg");
    let mut args = base_args(&stub, &dir);
    args.extend([
        "--provider-api".into(),
        "anthropic".into(),
        "--effort".into(),
        "extreme".into(),
        "--output-format".into(),
        "json".into(),
    ]);
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 2, "{}", text(&output.stderr));
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    assert_eq!(result["error"]["code"], "configuration_error");
    assert!(result["error"]["message"]
        .as_str()
        .unwrap()
        .contains("extreme"));
    assert_eq!(result["exit_status"], 2);
    assert!(stub.requests().is_empty());
    // The same through the variable.
    let mut args = base_args(&stub, &dir);
    args.extend(["--provider-api".into(), "gemini".into()]);
    let output = ish(&dir.0)
        .args(args)
        .env("ISH_EFFORT", "extreme")
        .output()
        .unwrap();
    assert_eq!(status(&output), 2);
    assert!(stub.requests().is_empty());
}

#[test]
fn exit_2_for_usage_errors_and_headless_ask_mode() {
    let stub = Stub::start(vec![]);
    let dir = Scratch::new("usage");
    for extra in [
        vec!["--bogus-flag"],
        vec!["--mode", "ask"],
        vec!["--images", "maybe"],
        vec!["--context-window", "0"],
    ] {
        let mut args = base_args(&stub, &dir);
        args.extend(extra.iter().map(|s| s.to_string()));
        let output = ish(&dir.0).args(args).output().unwrap();
        assert_eq!(status(&output), 2, "{extra:?}: {}", text(&output.stderr));
    }
    let output = ish(&dir.0)
        .args(["code", "run", "--output-format", "json"])
        .output()
        .unwrap();
    assert_eq!(status(&output), 2);
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    assert_eq!(result["error"]["code"], "usage_error");
}

#[test]
fn exit_3_for_a_provider_failure() {
    let stub = Stub::start(vec![Reply::Status(
        401,
        json!({"error":{"message":"bad key"}}).to_string(),
    )]);
    let dir = Scratch::new("provider");
    let mut args = base_args(&stub, &dir);
    args.extend(["--output-format".into(), "json".into()]);
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 3, "{}", text(&output.stderr));
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    assert_eq!(result["error"]["code"], "provider_error");
    assert_eq!(result["exit_status"], 3);
}

#[cfg(unix)]
#[test]
fn exit_130_when_interrupted_and_the_trajectory_stays_parseable() {
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "bash".into(),
            args: json!({"command": "echo hi"}),
        },
        Reply::Hang,
    ]);
    let dir = Scratch::new("signal");
    let trajectory = dir.path("t.json");
    let mut args = base_args(&stub, &dir);
    args.extend([
        "--trajectory".into(),
        trajectory.to_string_lossy().into_owned(),
        "--output-format".into(),
        "json".into(),
    ]);
    let child = ish(&dir.0).args(args).spawn().unwrap();
    for _ in 0..200 {
        if stub.requests().len() >= 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(stub.requests().len() >= 2, "second request never arrived");
    let _ = std::process::Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let output = child.wait_with_output().unwrap();
    assert_eq!(status(&output), 130, "{}", text(&output.stderr));
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    assert_eq!(result["error"]["code"], "interrupted");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&trajectory).unwrap()).unwrap();
    assert_eq!(doc["schema_version"], "ATIF-v1.6");
    assert!(doc["steps"].as_array().unwrap().len() >= 2);
}

#[test]
fn trajectory_flag_and_variable_write_an_atif_file_with_the_calls() {
    let dir = Scratch::new("atif");
    for (via_env, name) in [(false, "flag.json"), (true, "env.json")] {
        let stub = Stub::start(vec![
            Reply::Tool {
                name: "bash".into(),
                args: json!({"command": "printf 'a\\xe2\\x80\\xa8b'"}),
            },
            Reply::Text("finished".into()),
        ]);
        let path = dir.path(name);
        let mut args = base_args(&stub, &dir);
        args.extend(["--output-format".into(), "json".into()]);
        let mut cmd = ish(&dir.0);
        if via_env {
            cmd.env("ISH_TRAJECTORY", &path);
        } else {
            args.extend(["--trajectory".into(), path.to_string_lossy().into_owned()]);
        }
        let output = cmd.args(args).output().unwrap();
        assert_eq!(status(&output), 0, "{}", text(&output.stderr));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains('\u{2028}'), "line separator must be escaped");
        let doc: Value = serde_json::from_str(&raw).unwrap();
        let steps = doc["steps"].as_array().unwrap();
        assert_eq!(steps[0]["source"], "user");
        let call_step = steps
            .iter()
            .find(|s| s.get("tool_calls").is_some())
            .expect("a step with the call");
        assert_eq!(call_step["tool_calls"][0]["function_name"], "bash");
        assert!(call_step["tool_calls"][0]["arguments"]["command"]
            .as_str()
            .unwrap()
            .contains("printf"));
        assert!(call_step["observation"]["results"][0]["content"]
            .as_str()
            .unwrap()
            .contains("a\u{2028}b"));
        assert_eq!(steps.last().unwrap()["message"], "finished");
        assert_eq!(doc["final_metrics"]["total_steps"], steps.len());
    }
}

#[test]
fn trajectory_and_log_dir_default_to_none_when_not_isolated() {
    let (output, _stub, dir) = json_run(&[]);
    assert_eq!(status(&output), 0);
    let found: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!found.iter().any(|n| n.ends_with(".json")), "{found:?}");
}

fn in_container() -> bool {
    std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
        || std::fs::read_to_string("/proc/1/cgroup")
            .map(|t| {
                ["docker", "containerd", "kubepods", "podman"]
                    .iter()
                    .any(|n| t.contains(n))
            })
            .unwrap_or(false)
}

#[test]
fn isolated_is_refused_without_a_marker() {
    if in_container() {
        return; // the marker exists here; the marker cases run in the config unit tests with a fake root
    }
    let (output, stub, _dir) = json_run(&["--isolated"]);
    assert_eq!(status(&output), 2, "{}", text(&output.stderr));
    assert!(stub.requests().is_empty());
}

#[test]
fn isolated_force_defaults_trajectory_and_log_dir_under_logs_agent() {
    // /logs/agent may not be writable here: the settings record shows the defaults without writing.
    let stub = Stub::start(vec![]);
    let dir = Scratch::new("force");
    let mut args = base_args(&stub, &dir);
    args[1] = "settings".into();
    args.remove(2);
    args.extend(["--isolated=force".into(), "--format".into(), "json".into()]);
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    let entry = |name: &str| {
        record["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(entry("isolated")["value"], true);
    assert_eq!(
        entry("trajectory")["value"]["path"],
        "/logs/agent/trajectory.json"
    );
    assert_eq!(entry("log_dir")["value"], "/logs/agent");
}

#[test]
fn version_prints_the_version_last() {
    let dir = Scratch::new("version");
    let version = env!("CARGO_PKG_VERSION");
    for args in [vec!["--version"], vec!["code", "--version"]] {
        let output = ish(&dir.0).args(&args).output().unwrap();
        assert_eq!(status(&output), 0);
        let out = text(&output.stdout);
        assert!(out.trim_end().ends_with(version), "{args:?}: {out}");
    }
}

#[test]
fn settings_record_matches_the_request_and_cites_file_and_line() {
    let stub = Stub::start(vec![Reply::Text("ok".into())]);
    let dir = Scratch::new("settings");
    let common = |mut args: Vec<String>| {
        args.extend([
            "--effort".into(),
            "medium".into(),
            "--max-output-tokens".into(),
            "999".into(),
            "--context-window".into(),
            "64000".into(),
        ]);
        args
    };
    let mut settings_args = base_args(&stub, &dir);
    settings_args[1] = "settings".into();
    settings_args.remove(2);
    settings_args.extend(["--format".into(), "json".into()]);
    let output = ish(&dir.0).args(common(settings_args)).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        stub.requests().is_empty(),
        "settings makes no model request"
    );
    let settings = record["settings"].as_array().unwrap();
    let get = |name: &str| {
        settings
            .iter()
            .find(|e| e["name"] == name)
            .unwrap_or_else(|| panic!("no entry {name}"))
            .clone()
    };

    // Run with the same flags and compare with the request bytes.
    let mut run_args = base_args(&stub, &dir);
    run_args.extend(["--output-format".into(), "json".into()]);
    let output = ish(&dir.0).args(common(run_args)).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let request = stub.requests().remove(0);
    assert_eq!(
        get("tools")["value"],
        json!(["bash", "edit", "read", "write"])
    );
    assert_eq!(request.tool_names(), ["bash", "edit", "read", "write"]);
    assert_eq!(get("effort")["value"], request.body["reasoning_effort"]);
    assert_eq!(get("max_output_tokens")["value"]["value"], 999);
    assert_eq!(get("context_window")["value"]["value"], 64000);
    assert_eq!(get("wire_api")["value"], "chat-completions");
    assert_eq!(get("model")["value"]["id"], request.body["model"]);
    let system = request.body["messages"][0]["content"].as_str().unwrap();
    assert_eq!(record["prompt"]["text"], system);
    assert_eq!(
        get("temperature")["value"].as_f64(),
        request.body["temperature"].as_f64()
    );
    assert_eq!(get("network")["value"]["telemetry"], false);
    assert_eq!(get("trajectory")["value"]["format"], "ATIF-v1.6");

    // Every entry names its place as file:line, and that line of this tree holds the entry's marker.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut unresolved = Vec::new();
    for entry in settings {
        let name = entry["name"].as_str().unwrap();
        let Some(source) = entry["source"].as_str() else {
            unresolved.push(name.to_string());
            continue;
        };
        let (file, line) = source.rsplit_once(':').expect("file:line");
        let line: usize = line.parse().unwrap();
        let text = std::fs::read_to_string(root.join(file)).unwrap();
        let line_text = text.lines().nth(line - 1).unwrap();
        let known = match name {
            "version" => "VERSION",
            "mode" => "mode:",
            "trajectory" => "SCHEMA_VERSION",
            "system_prompt_source" => "CODING_SYSTEM_PROMPT",
            "preset_tools" => "CODING_TOOLS",
            other => other,
        };
        assert!(line_text.contains(known), "{name} -> {source}: {line_text}");
    }
    assert!(
        unresolved.is_empty(),
        "entries without a source: {unresolved:?}"
    );
}

#[test]
fn ish_run_readonly_sends_exactly_read_grep_glob() {
    let stub = Stub::start(vec![Reply::Text("ok".into())]);
    let dir = Scratch::new("run-readonly");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let output = ish(&dir.0)
        .args([
            "run",
            "--task",
            "look around",
            "--workspace",
            &dir.path("ws").to_string_lossy(),
            "--model",
            "stub-model",
            "--mode",
            "readonly",
        ])
        .env("OPENAI_API_KEY", "k")
        .env("OPENAI_BASE_URL", &stub.base_url)
        .output()
        .unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    assert_eq!(stub.requests()[0].tool_names(), ["glob", "grep", "read"]);
    assert!(
        stub.requests()[0].body.get("temperature").is_none(),
        "ish run sends no temperature"
    );
}

/// Every nested subagent trajectory and a result over 1 MB reach the trajectory file through a real run.
#[test]
fn trajectory_nests_a_subagent_and_keeps_a_one_megabyte_result_whole() {
    let dir = Scratch::new("atif-full");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "task".into(),
            args: json!({"subagent_name": "explorer", "prompt": "look around"}),
        },
        Reply::Text("child says hello".into()),
        Reply::Tool {
            name: "bash".into(),
            args: json!({"command": "head -c 1000000 /dev/zero | tr '\\0' 'x'"}),
        },
        Reply::Text("parent finished".into()),
    ]);
    let path = dir.path("t.json");
    let mut args = base_args(&stub, &dir);
    args.extend([
        "--output-format".into(),
        "json".into(),
        "--subagents".into(),
    ]);
    args.extend(["--trajectory".into(), path.to_string_lossy().into_owned()]);
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let steps = doc["steps"].as_array().unwrap();
    // The subagent sits under the call that started it, with its own steps.
    let task_step = steps
        .iter()
        .find(|s| s["tool_calls"][0]["function_name"] == "task")
        .expect("the task call step");
    let nested =
        &task_step["observation"]["results"][0]["subagent_trajectory_ref"][0]["trajectory"];
    assert_eq!(nested["schema_version"], "ATIF-v1.6", "{task_step}");
    let child_steps = nested["steps"].as_array().unwrap();
    assert_eq!(child_steps[0]["source"], "user");
    assert!(child_steps[0]["message"]
        .as_str()
        .unwrap()
        .contains("look around"));
    assert_eq!(child_steps.last().unwrap()["message"], "child says hello");
    // The 1 MB result is stored whole, with the path of the full output beside it.
    let bash_step = steps
        .iter()
        .find(|s| s["tool_calls"][0]["function_name"] == "bash")
        .expect("the bash call step");
    let content = bash_step["observation"]["results"][0]["content"]
        .as_str()
        .unwrap();
    assert!(
        content.len() >= 1_000_000,
        "result is {} bytes",
        content.len()
    );
    let raw = bash_step["extra"]["raw_output_path"]
        .as_str()
        .expect("raw_output_path");
    assert!(std::path::Path::new(raw).exists(), "{raw}");
    assert_eq!(steps.last().unwrap()["message"], "parent finished");
}

#[test]
fn result_lists_background_jobs_and_a_plain_run_has_none() {
    let (output, _stub, _dir) = json_run(&[]);
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    assert_eq!(result["background_jobs"], json!([]));
    assert!(result["usage"]["cost_usd"].as_f64().unwrap() >= 0.0);
    assert_eq!(result["usage"]["cost_is_estimate"], true);
    assert!(result["usage"]["cost_estimate_complete"].is_boolean());

    let dir = Scratch::new("jobs");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "bash".into(),
            args: json!({"command": "sleep 300 >/dev/null 2>&1 & echo started"}),
        },
        Reply::Text("left a job".into()),
    ]);
    let mut args = base_args(&stub, &dir);
    args.extend(["--output-format".into(), "json".into()]);
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    let jobs = result["background_jobs"].as_array().unwrap();
    // A run that is not isolated ends its jobs when it finishes.
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0]["state"], "exited", "{}", jobs[0]);
    assert_eq!(jobs[0]["signal"], 9, "{}", jobs[0]);
}

#[test]
fn eval_answers_one_case() {
    let stub = Stub::start(vec![Reply::Text("eval answer".into())]);
    let dir = Scratch::new("eval");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let cases = dir.path("cases.jsonl");
    std::fs::write(&cases, "{\"input\": \"say something\"}\n").unwrap();
    let mut args = base_args(&stub, &dir);
    args[1] = "eval".into();
    args[2] = cases.to_string_lossy().into_owned();
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    assert!(
        text(&output.stdout).contains("eval answer"),
        "{}",
        text(&output.stdout)
    );
    assert_eq!(stub.requests().len(), 1);
}

#[test]
fn serve_mcp_answers_one_request() {
    let stub = Stub::start(vec![Reply::Text("mcp answer".into())]);
    let dir = Scratch::new("mcp");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let mut args = base_args(&stub, &dir);
    args.clear();
    args.extend(["code".into(), "serve-mcp".into()]);
    args.extend([
        "--workspace".into(),
        dir.path("ws").to_string_lossy().into_owned(),
        "--model".into(),
        "stub-model".into(),
        "--base-url".into(),
        stub.base_url.clone(),
        "--api-key-env".into(),
        "STUB_KEY".into(),
    ]);
    let mut child = ish(&dir.0)
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run","arguments":{"prompt":"hi"}}})
    )
    .unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let reply: Value = serde_json::from_str(text(&output.stdout).lines().next().unwrap()).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["result"]["content"][0]["text"], "mcp answer");
    assert_eq!(stub.requests().len(), 1);
}
