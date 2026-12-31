//! `ish code` exits with the same status for the same failure, whichever command it is: 2 for a bad configuration, 3 for
//! a provider failure.

mod support;

use std::io::Write;
use std::process::Stdio;
use support::*;

/// The exit status and the error output of `ish code <command>`, `input` on its standard input.
fn ends(command: &[&str], extra: &[&str], input: &str) -> (i32, String) {
    let stub = Stub::start(vec![Reply::Status(400, "refused".into())]);
    let dir = Scratch::new("exit-status");
    let (ws, home) = (dir.path("ws"), dir.path("home"));
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(ws.join("cases.jsonl"), "{\"input\":\"go\"}\n").unwrap();
    std::fs::write(ws.join("broken.jsonl"), "not json\n").unwrap();
    let mut child = ish(&home)
        .arg("code")
        .args(command)
        .args(["--model", "stub-model", "--base-url", &stub.base_url])
        .args(extra)
        .current_dir(&ws)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // (A command that has failed already reads nothing.)
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let output = child.wait_with_output().unwrap();
    (status(&output), text(&output.stderr))
}

const KEY: [&str; 2] = ["--api-key-env", "STUB_KEY"];
const NO_KEY: [&str; 2] = ["--api-key-env", "A_KEY_THAT_IS_NOT_SET"];

#[test]
fn a_bad_configuration_ends_every_command_with_2() {
    let commands: [&[&str]; 4] = [
        &["run", "go"],
        &["eval", "cases.jsonl"],
        &["serve-mcp"],
        &[],
    ];
    for command in commands {
        let (exit, said) = ends(command, &NO_KEY, "");
        assert_eq!(exit, 2, "{command:?}: {said}");
    }
    for file in ["broken.jsonl", "missing.jsonl"] {
        let (exit, said) = ends(&["eval", file], &KEY, "");
        assert_eq!(exit, 2, "{file}: {said}");
    }
}

#[test]
fn a_provider_failure_ends_run_and_eval_with_3() {
    let commands: [&[&str]; 2] = [&["run", "go"], &["eval", "cases.jsonl"]];
    for command in commands {
        let (exit, said) = ends(command, &KEY, "");
        assert_eq!(exit, 3, "{command:?}: {said}");
    }
}

/// A server and a session go on after a turn the provider failed, and end well.
#[test]
fn a_failed_turn_ends_neither_a_session_nor_a_server() {
    let (exit, said) = ends(&[], &KEY, "go\n/exit\n");
    assert_eq!(exit, 0, "{said}");
    assert!(said.contains("refused"), "{said}");
    let call = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run","arguments":{"prompt":"go"}}}"#;
    let (exit, said) = ends(&["serve-mcp"], &KEY, &format!("{call}\n"));
    assert_eq!(exit, 0, "{said}");
}
