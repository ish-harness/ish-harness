//! `ish code` end to end against a stub model: configuration contract, exit statuses, JSON result, trajectory,
//! settings record, `--isolated`, version.

mod support;

use serde_json::{json, Value};
use std::io::Write;
use std::process::Stdio;
use support::*;

/// A one-pixel PNG.
const PIXEL_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89\0\0\0\rIDATx\xdac\xfc\xcf\xc0P\x0f\0\x04\x85\x01\x80\x84\xa9\x8c!\0\0\0\0IEND\xaeB`\x82";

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

/// A run has no turn limit unless one is asked for: one of 60 turns ends like any other.
#[test]
fn a_run_of_60_turns_ends_normally() {
    let mut replies: Vec<Reply> = (0..59)
        .map(|turn| Reply::Tool {
            name: "bash".into(),
            args: json!({"command": format!("echo turn-{turn}")}),
        })
        .collect();
    replies.push(Reply::Text("done after all of them".into()));
    let stub = Stub::start(replies);
    let dir = Scratch::new("long");
    let mut args = base_args(&stub, &dir);
    args.extend(["--output-format".into(), "json".into()]);
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    assert_eq!(result["answer"], "done after all of them", "{result}");
    assert_eq!(result["stop_reason"], "end_turn", "{result}");
    assert_eq!(result["turns"], 60, "{result}");
    assert_eq!(result["tool_calls"], 59, "{result}");
    let requests = stub.requests();
    assert_eq!(requests.len(), 60);
    // The last request holds what the last command printed.
    assert!(requests[59].body["messages"]
        .to_string()
        .contains("turn-58"));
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

/// The files a run was asked for follow the umask, so another user can collect the results of a run in a container;
/// ish's own session database stays with its owner.
#[cfg(unix)]
#[test]
fn log_files_follow_the_umask_and_the_session_database_does_not() {
    use std::os::unix::fs::PermissionsExt;
    for (umask, expected) in [("022", 0o644), ("077", 0o600)] {
        let stub = Stub::start(vec![Reply::Text("all done".into())]);
        let dir = Scratch::new("umask");
        let (logs, db) = (dir.path("logs"), dir.path("own/sessions.db"));
        let mut args = base_args(&stub, &dir);
        for (flag, path) in [
            ("--log-dir", &logs),
            ("--trajectory", &logs.join("trajectory.json")),
            ("--db", &db),
        ] {
            args.extend([flag.to_string(), path.to_string_lossy().into_owned()]);
        }
        let ish = ish(&dir.0);
        let mut shell = std::process::Command::new("sh");
        shell.args(["-c", "umask \"$1\"; shift; exec \"$@\"", "sh", umask]);
        shell.arg(ish.get_program()).args(args);
        shell
            .env_clear()
            .current_dir(ish.get_current_dir().unwrap_or(&dir.0));
        shell.envs(
            ish.get_envs()
                .filter_map(|(name, value)| Some((name, value?))),
        );
        let output = shell.output().unwrap();
        assert_eq!(status(&output), 0, "{}", text(&output.stderr));
        let mode = |path: &std::path::Path| {
            let found =
                std::fs::metadata(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            found.permissions().mode() & 0o777
        };
        for name in ["trajectory.json", "result.json"] {
            assert_eq!(
                mode(&logs.join(name)),
                expected,
                "{name} under umask {umask}"
            );
        }
        assert_eq!(mode(&db), 0o600, "the database under umask {umask}");
    }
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
    // Variables only. The model reads an image, so that the request after it shows what `ISH_IMAGES` does: a model ish
    // does not know is sent none unless that says so.
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    std::fs::write(dir.path("ws/dot.png"), PIXEL_PNG).unwrap();
    let looks = || {
        Stub::start(vec![
            Reply::Tool {
                name: "read".into(),
                args: json!({"path": "dot.png"}),
            },
            Reply::Text("ok".into()),
        ])
    };
    let variables = |stub: &Stub| {
        let mut command = ish(&dir.0);
        command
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
            .env("ISH_MAX_OUTPUT_TOKENS", "777");
        command
    };
    let stub = looks();
    let output = variables(&stub)
        .env("ISH_CONTEXT_WINDOW", "8000")
        .env("ISH_IMAGES", "on")
        .output()
        .unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let shown = stub.requests()[1].body["messages"].to_string();
    assert!(shown.contains("image_url"), "{shown}");
    // `ISH_CONTEXT_WINDOW`: the run works by that window, and says that it is a small one.
    let warnings = |output: &std::process::Output| {
        let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
        result["warnings"].clone()
    };
    let said = warnings(&output);
    assert_eq!(said[0]["code"], "small_window", "{said}");
    assert!(
        said[0]["message"].as_str().unwrap().contains("8000 tokens"),
        "{said}"
    );
    let request = &stub.requests()[0];
    assert_eq!(request.body["model"], "env-model");
    assert_eq!(request.header("authorization"), Some("Bearer other-secret"));
    assert_eq!(request.body["reasoning_effort"], "high");
    let limit = request
        .body
        .get("max_completion_tokens")
        .or_else(|| request.body.get("max_tokens"));
    assert_eq!(limit, Some(&json!(777)), "{}", request.body);
    // Without `ISH_IMAGES` the model is told that there is an image it was not shown.
    let stub = looks();
    let output = variables(&stub).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let shown = stub.requests()[1].body["messages"].to_string();
    assert!(
        shown.contains("[image not shown: this model takes no images"),
        "{shown}"
    );
    assert!(!shown.contains("image_url"), "{shown}");
    assert_eq!(warnings(&output), json!([]));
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

/// The reply limit of a Chat Completions request.
fn reply_limit(body: &Value) -> Option<&Value> {
    body.get("max_completion_tokens")
        .or_else(|| body.get("max_tokens"))
}

#[test]
fn each_provider_api_reaches_its_endpoint_by_flag_and_by_variable() {
    let dir = Scratch::new("wire");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    for (api, endpoint, limit_at) in [
        ("responses", "/responses", "/max_output_tokens"),
        (
            "gemini",
            "GenerateContent",
            "/generationConfig/maxOutputTokens",
        ),
    ] {
        for by_flag in [true, false] {
            // The stub speaks Chat Completions only: it refuses the request, which it has recorded.
            let stub = Stub::start(vec![Reply::Status(400, "{}".into())]);
            let mut args = base_args(&stub, &dir);
            args.extend(["--max-output-tokens".into(), "321".into()]);
            let mut command = ish(&dir.0);
            if by_flag {
                args.extend(["--provider-api".into(), api.into()]);
                command.env("ISH_PROVIDER_API", "chat-completions");
            } else {
                command.env("ISH_PROVIDER_API", api);
            }
            let output = command.args(args).output().unwrap();
            assert_ne!(status(&output), 0, "{api}");
            let requests = stub.requests();
            let request = &requests[0];
            assert!(
                request.path.contains(endpoint),
                "{api}, by flag {by_flag}: {}",
                request.path
            );
            assert_eq!(
                request.body.pointer(limit_at),
                Some(&json!(321)),
                "{api}: {}",
                request.body
            );
            assert!(
                request.body.get("messages").is_none(),
                "{api}: {}",
                request.body
            );
        }
    }
}

#[test]
fn the_limit_window_and_image_flags_of_a_run_reach_the_request_over_their_variables() {
    let dir = Scratch::new("limits");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    std::fs::write(dir.path("ws/dot.png"), PIXEL_PNG).unwrap();
    let run = |flags: &[&str], variables: &[(&str, &str)]| {
        let stub = Stub::start(vec![
            Reply::Tool {
                name: "read".into(),
                args: json!({"path": "dot.png"}),
            },
            Reply::Text("ok".into()),
        ]);
        let mut args = base_args(&stub, &dir);
        args.extend(flags.iter().map(|flag| flag.to_string()));
        let output = ish(&dir.0)
            .envs(variables.iter().copied())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(status(&output), 0, "{}", text(&output.stderr));
        stub.requests()
    };
    let requests = run(
        &["--max-output-tokens", "555", "--images", "on"],
        &[("ISH_MAX_OUTPUT_TOKENS", "777"), ("ISH_IMAGES", "off")],
    );
    assert_eq!(reply_limit(&requests[0].body), Some(&json!(555)));
    let shown = requests[1].body["messages"].to_string();
    assert!(shown.contains("image_url"), "{shown}");
    // A first request asks for a quarter of the window at most.
    let requests = run(
        &[
            "--max-output-tokens",
            "5000",
            "--context-window",
            "8000",
            "--images",
            "off",
        ],
        &[("ISH_CONTEXT_WINDOW", "64000"), ("ISH_IMAGES", "on")],
    );
    assert_eq!(reply_limit(&requests[0].body), Some(&json!(2000)));
    let shown = requests[1].body["messages"].to_string();
    assert!(!shown.contains("image_url"), "{shown}");
}

#[test]
fn a_context_window_with_no_room_for_a_reply_is_a_configuration_error() {
    let (output, stub, _dir) = json_run(&["--context-window", "3"]);
    assert_eq!(status(&output), 2, "{}", text(&output.stderr));
    let said = text(&output.stderr) + &text(&output.stdout);
    assert!(
        said.contains("--context-window must be at least 4"),
        "{said}"
    );
    assert!(stub.requests().is_empty());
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

/// A secret reference that ish never gave out is not turned into anything: the run stops at the call, and the failure is
/// neither the configuration's nor the provider's.
#[test]
fn exit_1_when_the_run_fails_on_a_call_it_refuses_to_make() {
    let stub = Stub::start(vec![Reply::Tool {
        name: "bash".into(),
        args: json!({"command": "echo [SECRET:0a1b2c] > ran"}),
    }]);
    let dir = Scratch::new("run-failed");
    let mut args = base_args(&stub, &dir);
    args.extend(["--output-format".into(), "json".into()]);
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 1, "{}", text(&output.stderr));
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    assert_eq!(result["error"]["code"], "tool_error", "{result}");
    assert_eq!(result["stop_reason"], "tool_error");
    assert_eq!(result["exit_status"], 1);
    assert_eq!(stub.requests().len(), 1);
    assert!(!dir.path("ws/ran").exists());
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
        // A mode has one spelling: none of these is `ask` under another name, or any mode.
        vec!["--mode", "ASK"],
        vec!["--mode", "safe"],
        vec!["--mode", "allow"],
        vec!["--mode", " ask"],
        vec!["--images", "maybe"],
        vec!["--context-window", "0"],
    ] {
        let mut args = base_args(&stub, &dir);
        args.extend(extra.iter().map(|s| s.to_string()));
        let output = ish(&dir.0).args(args).output().unwrap();
        assert_eq!(status(&output), 2, "{extra:?}: {}", text(&output.stderr));
    }
    // Nothing above reached the model.
    assert!(stub.requests().is_empty());
    // An unknown command is a usage error before any key or model is looked at.
    let output = ish(&dir.0)
        .env_remove("STUB_KEY")
        .args(["code", "frobnicate"])
        .output()
        .unwrap();
    assert_eq!(status(&output), 2);
    assert!(
        last_line(&output.stderr).contains("unknown command: frobnicate"),
        "{}",
        text(&output.stderr)
    );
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

#[test]
fn exit_4_when_the_task_does_not_fit_the_context_window() {
    let refused = json!({"error": {"code": "context_length_exceeded", "type": "invalid_request_error",
        "message": "This model's maximum context length is 8192 tokens. Your messages resulted in 9000 tokens."}});
    let stub = Stub::start(vec![Reply::Status(400, refused.to_string()); 4]);
    let dir = Scratch::new("overflow");
    let mut args = base_args(&stub, &dir);
    args.extend(["--output-format".into(), "json".into()]);
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 4, "{}", text(&output.stderr));
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    assert_eq!(result["error"]["code"], "context_overflow");
    assert_eq!(result["exit_status"], 4);
}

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
    let child = interruptible(ish(&dir.0).args(args)).spawn().unwrap();
    wait_until("the second request arrived", || stub.requests().len() >= 2);
    interrupt(&child);
    let output = child.wait_with_output().unwrap();
    assert_eq!(status(&output), 130, "{}", text(&output.stderr));
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    assert_eq!(result["error"]["code"], "interrupted");
    // What the run used before the signal is reported, not zeros.
    assert_eq!(result["turns"], 1, "{result}");
    assert_eq!(result["tool_calls"], 1, "{result}");
    assert!(
        result["usage"]["prompt_tokens"].as_u64().unwrap() > 0,
        "{result}"
    );
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&trajectory).unwrap()).unwrap();
    assert_eq!(doc["schema_version"], "ATIF-v1.7");
    assert!(doc["steps"].as_array().unwrap().len() >= 2);
}

/// Ends the process when dropped, so a failed test leaves none behind.
struct Ended(std::process::Child);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A run that cannot end exits at once, with 130, on a second signal. Here the run has its answer
/// and is writing it to a pipe that nobody reads any further, so after the first signal it is
/// still there.
#[test]
fn a_second_signal_exits_at_once_with_130() {
    use std::io::{BufRead, Read};
    // More text than a pipe holds.
    let stub = Stub::start(vec![Reply::Text("word ".repeat(400_000))]);
    let dir = Scratch::new("second-signal");
    let args = base_args(&stub, &dir);
    // The run's temp folder is the test's own, so what the run leaves there is seen.
    let temp = dir.path("temp");
    std::fs::create_dir_all(&temp).unwrap();
    let mut command = ish(&dir.0);
    command
        .args(args)
        .env("TMPDIR", &temp)
        .env("TEMP", &temp)
        .env("TMP", &temp);
    let mut run = Ended(interruptible(&mut command).spawn().unwrap());
    // The start of the answer arrives: the model call is over. The rest is never read.
    let mut stdout = run.0.stdout.take().unwrap();
    let mut start = [0u8; 1000];
    stdout.read_exact(&mut start).unwrap();
    assert!(text(&start).starts_with("word word "), "{}", text(&start));
    // Given no --config-dir, the run made itself a config folder there.
    let config_folders = || -> Vec<String> {
        std::fs::read_dir(&temp)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("ish-config-"))
            .collect()
    };
    assert_eq!(config_folders().len(), 1, "{:?}", config_folders());
    let stderr = run.0.stderr.take().unwrap();
    let said = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let reader = {
        let said = said.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                said.lock().unwrap().push_str(&(line + "\n"));
            }
        })
    };
    interrupt(&run.0);
    wait_until("the first signal was noticed", || {
        said.lock()
            .unwrap()
            .contains("ish code: interrupted; ending the run (a second signal exits at once)")
    });
    // The first signal did not end it: it is still writing its answer.
    assert!(run.0.try_wait().unwrap().is_none());
    interrupt(&run.0);
    let mut exit = None;
    wait_until("the run exited on the second signal", || {
        exit = run.0.try_wait().unwrap();
        exit.is_some()
    });
    assert_eq!(exit.unwrap().code(), Some(130));
    // The exit took the run's config folder with it.
    assert_eq!(config_folders(), Vec::<String>::new());
    drop(stdout);
    reader.join().unwrap();
}

#[test]
fn an_interrupt_ends_the_command_the_run_was_waiting_for() {
    // The command appends a line every tenth of a second for as long as it lives.
    let stub = Stub::start(vec![Reply::Tool {
        name: "bash".into(),
        args: json!({"command": "while :; do echo tick >> ticks; sleep 0.1; done"}),
    }]);
    let dir = Scratch::new("signal-command");
    let mut args = base_args(&stub, &dir);
    args.extend(["--output-format".into(), "json".into()]);
    let child = interruptible(ish(&dir.0).args(args)).spawn().unwrap();
    let ticks = dir.path("ws").join("ticks");
    wait_until("the command started", || ticks.exists());
    interrupt(&child);
    let output = child.wait_with_output().unwrap();
    assert_eq!(status(&output), 130, "{}", text(&output.stderr));
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    assert_eq!(result["error"]["code"], "interrupted");
    assert_eq!(result["tool_calls"], 1, "{result}");
    wait_until_it_stops_growing(&ticks);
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

/// Output that is not UTF-8 is read as text with U+FFFD, and the file the step names keeps the bytes the command
/// printed.
#[test]
fn a_tool_output_that_is_not_utf_8_is_text_in_the_trajectory_and_bytes_in_its_file() {
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "bash".into(),
            args: json!({"command": "printf 'a\\377b\\342\\202c'"}),
        },
        Reply::Text("finished".into()),
    ]);
    let dir = Scratch::new("atif-bytes");
    let path = dir.path("t.json");
    let mut args = base_args(&stub, &dir);
    args.extend(["--trajectory".into(), path.to_string_lossy().into_owned()]);
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let call_step = doc["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s.get("tool_calls").is_some())
        .expect("a step with the call");
    assert_eq!(
        call_step["observation"]["results"][0]["content"],
        "a\u{fffd}b\u{fffd}c"
    );
    let stored = call_step["extra"]["raw_output_path"].as_str().unwrap();
    assert_eq!(std::fs::read(stored).unwrap(), b"a\xffb\xe2\x82c");
}

#[test]
fn log_dir_and_trajectory_come_from_their_variables_and_the_flags_win() {
    for flags_too in [false, true] {
        let stub = Stub::start(vec![Reply::Text("all done".into())]);
        let dir = Scratch::new("variables");
        let (env_logs, env_file) = (dir.path("env-logs"), dir.path("env.json"));
        let (flag_logs, flag_file) = (dir.path("flag-logs"), dir.path("flag.json"));
        let mut args = base_args(&stub, &dir);
        if flags_too {
            for (flag, path) in [("--log-dir", &flag_logs), ("--trajectory", &flag_file)] {
                args.extend([flag.to_string(), path.to_string_lossy().into_owned()]);
            }
        }
        let output = ish(&dir.0)
            .env("ISH_LOG_DIR", &env_logs)
            .env("ISH_TRAJECTORY", &env_file)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(status(&output), 0, "{}", text(&output.stderr));
        let (logs, file, other_logs, other_file) = match flags_too {
            false => (&env_logs, &env_file, &flag_logs, &flag_file),
            true => (&flag_logs, &flag_file, &env_logs, &env_file),
        };
        assert!(logs.join("result.json").exists(), "flags: {flags_too}");
        assert!(logs.join("ish-code.log").exists(), "flags: {flags_too}");
        assert!(file.exists(), "flags: {flags_too}");
        assert!(!other_logs.exists(), "flags: {flags_too}");
        assert!(!other_file.exists(), "flags: {flags_too}");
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
fn isolated_brings_no_trajectory_and_no_log_dir_of_its_own() {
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
    assert_eq!(entry("trajectory")["value"]["path"], Value::Null);
    assert_eq!(entry("log_dir")["value"], Value::Null);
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
            "20000".into(),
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
    // A first request asks for the limit, but for a quarter of the window at most.
    let limit = get("max_output_tokens")["value"]["value"].as_u64().unwrap();
    let window = get("context_window")["value"]["value"].as_u64().unwrap();
    assert!(window / 4 < limit, "{limit} of {window}");
    assert_eq!(reply_limit(&request.body), Some(&json!(window / 4)));
    assert_eq!(get("wire_api")["value"], "chat-completions");
    assert_eq!(get("model")["value"]["id"], request.body["model"]);
    let system = request.body["messages"][0]["content"].as_str().unwrap();
    assert_eq!(record["prompt"]["text"], system);
    assert_eq!(
        get("temperature")["value"].as_f64(),
        request.body["temperature"].as_f64()
    );
    assert_eq!(get("network")["value"]["telemetry"], false);
    assert_eq!(get("retries")["value"]["attempts"], 5);
    assert_eq!(
        get("timeouts")["value"],
        json!({"connect": 30.0, "headers": 300.0, "idle": 1800.0, "total": null})
    );
    assert_eq!(get("preserve_thinking")["value"], false);
    assert_eq!(
        get("parallel_tool_calls")["value"],
        request.body["parallel_tool_calls"]
    );
    assert_eq!(get("image_limits")["value"]["max_edge_px"], 2048);
    assert_eq!(get("trajectory")["value"]["format"], "ATIF-v1.7");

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
            "retries" => "RETRY_ATTEMPTS",
            "timeouts" => "TIMEOUT_SECONDS",
            other => other,
        };
        assert!(line_text.contains(known), "{name} -> {source}: {line_text}");
    }
    assert!(
        unresolved.is_empty(),
        "entries without a source: {unresolved:?}"
    );
}

/// A container is part of the record, asked for by the flag or by the variable: settings starts none, so it needs no
/// engine.
#[test]
fn settings_record_shows_the_container_that_was_asked_for() {
    let dir = Scratch::new("settings-container");
    let ws = dir.path("ws").to_string_lossy().into_owned();
    for mode in ["container", "container_network"] {
        for (by_flag, image) in [(true, "node:22"), (false, "python:3.13")] {
            let mut cmd = ish(&dir.0);
            cmd.env("PATH", "")
                .args(["code", "settings", "--workspace", &ws]);
            if by_flag {
                cmd.args(["--sandbox", mode, "--sandbox-image", image]);
            } else {
                cmd.env("ISH_SANDBOX", mode).env("ISH_SANDBOX_IMAGE", image);
            }
            let output = cmd.output().unwrap();
            assert_eq!(status(&output), 0, "{}", text(&output.stderr));
            let record: Value = serde_json::from_slice(&output.stdout).unwrap();
            let settings = record["settings"].as_array().unwrap();
            let sandbox = settings.iter().find(|e| e["name"] == "sandbox").unwrap();
            assert_eq!(
                sandbox["value"],
                json!({"mode": mode, "image": image, "enforced": true})
            );
        }
    }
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
    // The call that started the subagent refers to its trajectory, embedded with its own steps.
    let task_step = steps
        .iter()
        .find(|s| s["tool_calls"][0]["function_name"] == "task")
        .expect("the task call step");
    let id = task_step["observation"]["results"][0]["subagent_trajectory_ref"][0]["trajectory_id"]
        .as_str()
        .unwrap_or_else(|| panic!("a trajectory_id reference: {task_step}"));
    let nested = doc["subagent_trajectories"]
        .as_array()
        .expect("subagent_trajectories")
        .iter()
        .find(|t| t["trajectory_id"] == id)
        .expect("the referenced trajectory is embedded");
    assert_eq!(nested["schema_version"], "ATIF-v1.7", "{nested}");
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
    let printed = "x".repeat(1_000_000);
    assert!(content.contains(&printed), "{} bytes", content.len());
    let raw = bash_step["extra"]["raw_output_path"]
        .as_str()
        .expect("raw_output_path");
    assert!(std::fs::read(raw).unwrap() == printed.as_bytes(), "{raw}");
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

#[test]
fn the_settings_record_never_shows_credentials_of_the_base_url() {
    let dir = Scratch::new("settings-url");
    let output = ish(&dir.0)
        .args([
            "code",
            "settings",
            "--format",
            "json",
            "--workspace",
            &dir.path("ws").to_string_lossy(),
            "--model",
            "stub-model",
            "--base-url",
            "https://user:hunter2@models.example.invalid/v1?api-key=topsecret#frag",
            "--api-key-env",
            "STUB_KEY",
        ])
        .output()
        .unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let record = text(&output.stdout);
    for secret in ["hunter2", "topsecret", "user:", "frag"] {
        assert!(!record.contains(secret), "{secret} in {record}");
    }
    assert!(
        record.contains("https://models.example.invalid/v1"),
        "{record}"
    );
}

#[test]
fn a_closed_stdout_does_not_crash_a_finished_run() {
    let stub = Stub::start(vec![Reply::Text("all done".into())]);
    let dir = Scratch::new("closed-stdout");
    let mut args = base_args(&stub, &dir);
    args.extend([
        "--log-dir".into(),
        dir.path("logs").to_string_lossy().into_owned(),
    ]);
    let mut child = ish(&dir.0).args(args).spawn().unwrap();
    // The reader goes away before the answer is printed (`ish code run ... | head -0`).
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let result: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path("logs/result.json")).unwrap())
            .unwrap();
    assert_eq!(result["exit_status"], 0);
}

/// An isolated run keeps the services it started: one that the task launched goes on working after `ish` has ended.
#[cfg(unix)]
#[test]
fn a_service_started_in_an_isolated_run_outlives_the_run() {
    let dir = Scratch::new("isolated-service");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let log = dir.path("ws/beats");
    let pid_file = dir.path("ws/pid");
    /// Ends the service whatever the test finds.
    struct Service(std::path::PathBuf);
    impl Drop for Service {
        fn drop(&mut self) {
            if let Ok(pid) = std::fs::read_to_string(&self.0) {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", pid.trim()])
                    .status();
            }
        }
    }
    let _service = Service(pid_file.clone());
    let service = "while :; do echo beat >> beats; sleep 0.1; done";
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "bash".into(),
            args: json!({"command": format!("({service}) >/dev/null 2>&1 & echo $! > pid")}),
        },
        Reply::Text("the service is up".into()),
    ]);
    let mut args = base_args(&stub, &dir);
    let logs = dir.path("logs").to_string_lossy().into_owned();
    let trajectory = dir.path("t.json").to_string_lossy().into_owned();
    args.extend(
        [
            "--isolated=force",
            "--output-format",
            "json",
            "--log-dir",
            &logs,
            "--trajectory",
            &trajectory,
        ]
        .map(String::from),
    );
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let result: Value = serde_json::from_str(text(&output.stdout).trim()).unwrap();
    let jobs = result["background_jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0]["state"], "running", "{}", jobs[0]);
    // The run is over: `output()` waited for the process. The service goes on writing.
    let size = || std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
    let mut at_the_end = size();
    for more in 1..=5 {
        let before = at_the_end;
        wait_until(&format!("the service wrote again ({more} of 5)"), || {
            at_the_end = size();
            at_the_end > before
        });
    }
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let alive = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .unwrap();
    assert!(alive.success(), "the service (pid {}) is gone", pid.trim());
}

/// A run that starts a service and ends: the service still answers, and the trajectory is complete. A second run, killed
/// while the command of its second step is running, leaves a trajectory that parses and holds the first step.
#[cfg(unix)]
#[test]
fn a_service_answers_after_its_run_and_the_trajectories_of_finished_and_killed_runs_parse() {
    use std::io::Read;
    let dir = Scratch::new("service-trajectory");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let pids = [dir.path("ws/service-pid"), dir.path("ws/step-pid")];
    /// Ends what the runs started, whatever the test finds.
    struct Started([std::path::PathBuf; 2]);
    impl Drop for Started {
        fn drop(&mut self) {
            for file in &self.0 {
                if let Ok(pid) = std::fs::read_to_string(file) {
                    let _ = std::process::Command::new("kill")
                        .args(["-KILL", pid.trim()])
                        .status();
                }
            }
        }
    }
    let _started = Started(pids.clone());
    let flags = |trajectory: &std::path::Path| {
        [
            "--isolated=force".to_string(),
            "--output-format".into(),
            "json".into(),
            "--log-dir".into(),
            dir.path("logs").to_string_lossy().into_owned(),
            "--trajectory".into(),
            trajectory.to_string_lossy().into_owned(),
        ]
    };
    let read = |path: &std::path::Path| -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    };

    std::fs::write(
        dir.path("ws/service.py"),
        "import os, socket\n\
         listener = socket.create_server(('127.0.0.1', 0))\n\
         open('service-pid', 'w').write(str(os.getpid()))\n\
         open('port.new', 'w').write(str(listener.getsockname()[1]))\n\
         os.rename('port.new', 'port')\n\
         while True:\n    \
             client, _ = listener.accept()\n    \
             client.sendall(b'still here')\n    \
             client.close()\n",
    )
    .unwrap();
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "bash".into(),
            args: json!({
                "command": "python3 service.py >service.log 2>&1 & while [ ! -e port ]; do sleep 0.05; done; echo up"
            }),
        },
        Reply::Text("the service is up".into()),
    ]);
    let finished = dir.path("finished.json");
    let mut args = base_args(&stub, &dir);
    args.extend(flags(&finished));
    let output = ish(&dir.0).args(args).output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));

    // The run is over: `output()` waited for the process.
    let port: u16 = std::fs::read_to_string(dir.path("ws/port"))
        .unwrap()
        .parse()
        .unwrap();
    let mut answer = String::new();
    std::net::TcpStream::connect(("127.0.0.1", port))
        .expect("the service still listens")
        .read_to_string(&mut answer)
        .unwrap();
    assert_eq!(answer, "still here");

    let doc = read(&finished);
    let steps = doc["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 3, "{doc}");
    assert_eq!(steps[0]["source"], "user");
    assert_eq!(steps[1]["tool_calls"][0]["function_name"], "bash");
    let result = steps[1]["observation"]["results"][0]["content"].to_string();
    assert!(result.contains("up"), "{result}");
    assert_eq!(steps[2]["message"], "the service is up");
    assert_eq!(doc["final_metrics"]["total_steps"], 3, "{doc}");

    // The second run finishes one step and is killed in the next.
    let stub = Stub::start(
        [
            "echo first step",
            "echo $$ > step-pid.new; mv step-pid.new step-pid; exec sleep 600",
        ]
        .map(|command| Reply::Tool {
            name: "bash".into(),
            args: json!({"command": command}),
        })
        .into(),
    );
    let killed = dir.path("killed.json");
    let mut args = base_args(&stub, &dir);
    args.extend(flags(&killed));
    let mut run = Ended(ish(&dir.0).args(args).spawn().unwrap());
    wait_until("the step's command runs", || pids[1].exists());
    run.0.kill().unwrap();
    run.0.wait().unwrap();
    let doc = read(&killed);
    assert_eq!(doc["schema_version"], "ATIF-v1.7");
    let steps = doc["steps"].as_array().unwrap();
    assert_eq!(steps[0]["source"], "user", "{doc}");
    assert!(
        steps[0]["message"].to_string().contains("do the task"),
        "{doc}"
    );
    assert_eq!(steps[1]["tool_calls"][0]["function_name"], "bash", "{doc}");
    let result = steps[1]["observation"]["results"][0]["content"].to_string();
    assert!(result.contains("first step"), "{doc}");
}

/// `ish code serve-mcp` in the middle of a `run` call whose command never ends: the server, its input, the lines it
/// writes and the file the command appends to.
#[cfg(unix)]
struct BusyMcp {
    server: Ended,
    stdin: Option<std::process::ChildStdin>,
    replies: std::sync::mpsc::Receiver<Value>,
    ticks: std::path::PathBuf,
    _stub: Stub,
    _dir: Scratch,
}

#[cfg(unix)]
impl BusyMcp {
    fn start(name: &str) -> BusyMcp {
        use std::io::BufRead;
        let stub = Stub::start(vec![Reply::Tool {
            name: "bash".into(),
            args: json!({"command": "while :; do echo tick >> ticks; sleep 0.1; done"}),
        }]);
        let dir = Scratch::new(name);
        std::fs::create_dir_all(dir.path("ws")).unwrap();
        let mut args = base_args(&stub, &dir);
        args.drain(1..3);
        args.insert(1, "serve-mcp".into());
        let mut server = Ended(
            interruptible(ish(&dir.0).args(args))
                .stdin(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let stdin = server.0.stdin.take();
        let stdout = server.0.stdout.take().unwrap();
        let (send, replies) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let _ = send.send(serde_json::from_str(&line).unwrap());
            }
        });
        let ticks = dir.path("ws").join("ticks");
        let mut busy = BusyMcp {
            server,
            stdin,
            replies,
            ticks,
            _stub: stub,
            _dir: dir,
        };
        busy.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"run","arguments":{"prompt":"go"}}}));
        wait_until("the command started", || busy.ticks.exists());
        busy
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    fn reply(&self) -> Value {
        let wait = std::time::Duration::from_secs(60);
        self.replies.recv_timeout(wait).expect("a reply")
    }

    fn exit_status(&mut self) -> Option<i32> {
        let mut exit = None;
        wait_until("the server ended", || {
            exit = self.server.0.try_wait().unwrap();
            exit.is_some()
        });
        exit.unwrap().code()
    }
}

#[cfg(unix)]
#[test]
fn serve_mcp_ends_a_call_the_client_takes_back_and_goes_on() {
    let mut busy = BusyMcp::start("mcp-cancel");
    busy.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}));
    busy.send(json!({"jsonrpc":"2.0","id":2,"method":"ping"}));
    // The call that was taken back is not answered.
    assert_eq!(busy.reply()["id"], 2);
    wait_until_it_stops_growing(&busy.ticks);
    busy.stdin = None;
    assert_eq!(busy.exit_status(), Some(0));
}

#[cfg(unix)]
#[test]
fn serve_mcp_finishes_a_call_after_its_input_ended() {
    // Longer than the 5 seconds after which the call was once cancelled.
    let stub = Stub::start(vec![
        Reply::Tool {
            name: "bash".into(),
            args: json!({"command": "sleep 7"}),
        },
        Reply::Text("finished".into()),
    ]);
    let dir = Scratch::new("mcp-end");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let mut args = base_args(&stub, &dir);
    args.drain(1..3);
    args.insert(1, "serve-mcp".into());
    let mut server = ish(&dir.0)
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"run","arguments":{"prompt":"go"}}});
    writeln!(server.stdin.take().unwrap(), "{call}").unwrap();
    let output = server.wait_with_output().unwrap();
    assert_eq!(status(&output), 0, "{}", text(&output.stderr));
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(reply["result"]["content"][0]["text"], "finished");
}

#[cfg(unix)]
#[test]
fn serve_mcp_ends_a_running_call_and_itself_on_sigterm() {
    let mut busy = BusyMcp::start("mcp-signal");
    interrupt(&busy.server.0);
    assert_eq!(busy.reply()["result"]["isError"], true);
    assert_eq!(busy.exit_status(), Some(130));
    wait_until_it_stops_growing(&busy.ticks);
}

/// `ISH_CONFIG_DIR` is where the commands with sessions keep them, as `--config-dir` is: nothing goes to the user's
/// data folder.
#[test]
fn the_session_store_follows_the_config_folder_variable() {
    let stub = Stub::start(Vec::new());
    for (command, typed) in [("trust", "y\n"), ("code", "/exit\n"), ("serve-acp", "")] {
        let dir = Scratch::new("config-variable");
        let (home, config) = (dir.path("home"), dir.path("config"));
        std::fs::create_dir_all(dir.path("ws/.ish")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(dir.path("ws/.ish/settings.json"), r#"{"model": "other"}"#).unwrap();
        let mut args = base_args(&stub, &dir);
        args.drain(1..3);
        args.insert(1, command.into());
        let mut child = ish(&home)
            .args(args)
            .env("ISH_CONFIG_DIR", &config)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(typed.as_bytes()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert_eq!(status(&output), 0, "{command}: {}", text(&output.stderr));
        assert!(config.join("sessions.db").is_file(), "{command}");
        let kept: Vec<_> = std::fs::read_dir(&home).unwrap().collect();
        assert!(kept.is_empty(), "{command}: {kept:?}");
    }
}
