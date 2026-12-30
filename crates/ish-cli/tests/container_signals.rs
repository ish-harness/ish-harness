//! A signal that comes while the container engine is still making the container: the command ends, and the container is
//! removed after the engine has answered. A slow script stands in for `docker`; it isolates nothing.
#![cfg(unix)]

mod support;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use support::*;

/// Its `run` answers after two seconds, and only then is there a container, as with an engine that goes on with a
/// request whose caller has gone.
const DOCKER: &str = r#"#!/bin/sh
here=$(dirname "$0")
echo "$1" >>"$here/log"
case "$1" in
  info) echo '8 ["name=seccomp"]' ;;
  image) echo '' ;;
  run) sleep 2; : >"$here/container"; echo answered >>"$here/log" ;;
  rm) rm -f "$here/container" ;;
esac
"#;

struct Engine {
    folder: PathBuf,
}

impl Engine {
    fn in_folder(dir: &Scratch) -> Engine {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = dir.path("engine");
        std::fs::create_dir_all(&folder).unwrap();
        // (Written by another process: one this program holds open for writing cannot be run.)
        let text = folder.join("text");
        std::fs::write(&text, DOCKER).unwrap();
        let program = folder.join("docker");
        let copied = std::process::Command::new("cp")
            .args([&text, &program])
            .status()
            .unwrap();
        assert!(copied.success());
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        Engine { folder }
    }

    fn log(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.folder.join("log")).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }

    fn path(&self) -> std::ffi::OsString {
        let own = std::env::var_os("PATH").unwrap_or_default();
        let folders = std::iter::once(self.folder.clone()).chain(std::env::split_paths(&own));
        std::env::join_paths(folders).unwrap()
    }

    /// The container is gone, and it was removed after the engine had made it.
    fn assert_removed(&self, what: &str) {
        wait_until("the engine answered", || {
            self.log().iter().any(|line| line == "answered")
        });
        let log = self.log();
        let made = log.iter().position(|line| line == "answered").unwrap();
        assert!(
            log[made..].iter().any(|line| line == "rm"),
            "{what}: {log:?}"
        );
        assert!(!self.folder.join("container").exists(), "{what}: {log:?}");
    }
}

/// What a test sends the command, and reads of its answers.
type Drive = fn(&mut ChildStdin, &mut BufReader<ChildStdout>, &str);

/// Starts `ish code COMMAND` with a container, drives it with `drive` and, once the engine was asked to make it, `signal`; the
/// command then ends with status 130 and nothing is left.
fn interrupted(command: &[&str], drive: Drive, signals: &[&str]) {
    let what = format!("{command:?} {signals:?}");
    let stub = Stub::start(vec![Reply::Tool {
        name: "bash".into(),
        args: json!({"command": "echo hi"}),
    }]);
    let dir = Scratch::new("container-signal");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    std::fs::write(dir.path("ws/cases.jsonl"), "{\"prompt\":\"go\"}\n").unwrap();
    let engine = Engine::in_folder(&dir);
    let ws = dir.path("ws").to_string_lossy().into_owned();
    let home = dir.path("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut args = vec!["code".to_string()];
    args.extend(command.iter().map(|arg| arg.to_string()));
    for arg in [
        "--workspace",
        &ws,
        "--model",
        "stub-model",
        "--base-url",
        &stub.base_url,
        "--api-key-env",
        "STUB_KEY",
        "--sandbox",
        "container",
    ] {
        args.push(arg.to_string());
    }
    let mut child: Child = ish(&home)
        .args(args)
        .current_dir(&ws)
        .env("PATH", engine.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Held open: the signal, not the end of the input, ends the command.
    let mut stdin: ChildStdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    drive(&mut stdin, &mut stdout, &ws);
    // (What it goes on to say is read, so that writing it never holds it up.)
    std::thread::spawn(move || std::io::copy(&mut stdout, &mut std::io::sink()));
    wait_until("the container was asked for", || {
        engine.log().iter().any(|line| line == "run")
    });
    for (nth, signal) in signals.iter().enumerate() {
        if nth > 0 {
            // (The one before has been taken: the engine takes two seconds.)
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let sent = std::process::Command::new("kill")
            .args([&format!("-{signal}"), &child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    }
    let mut exit = None;
    wait_until("the command ended", || {
        exit = child.try_wait().unwrap();
        exit.is_some()
    });
    engine.assert_removed(&what);
    assert_eq!(exit.unwrap().code(), Some(130), "{what}");
}

fn nothing(_: &mut ChildStdin, _: &mut BufReader<ChildStdout>, _: &str) {}

fn a_typed_prompt(stdin: &mut ChildStdin, _: &mut BufReader<ChildStdout>, _: &str) {
    writeln!(stdin, "go").unwrap();
}

/// Opens a session over ACP and prompts it.
fn an_acp_prompt(stdin: &mut ChildStdin, stdout: &mut BufReader<ChildStdout>, ws: &str) {
    let mut ask = |id: u64, method: &str, params: Value| {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{request}").unwrap();
        if method == "session/prompt" {
            return Value::Null;
        }
        loop {
            let mut line = String::new();
            assert!(
                stdout.read_line(&mut line).unwrap() > 0,
                "no answer to {method}"
            );
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return reply["result"].clone();
            }
        }
    };
    ask(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    );
    let session = ask(2, "session/new", json!({"cwd": ws, "mcpServers": []}));
    let prompt =
        json!({"sessionId": session["sessionId"], "prompt": [{"type": "text", "text": "go"}]});
    ask(3, "session/prompt", prompt);
}

#[test]
fn a_run_interrupted_while_its_container_starts_removes_it() {
    for signal in ["INT", "TERM", "HUP"] {
        interrupted(&["run", "go"], nothing, &[signal]);
    }
}

#[test]
fn an_eval_interrupted_while_its_container_starts_removes_it() {
    interrupted(&["eval", "cases.jsonl"], nothing, &["TERM"]);
}

#[test]
fn serve_mcp_interrupted_while_its_container_starts_removes_it() {
    interrupted(&["serve-mcp"], nothing, &["TERM"]);
}

#[test]
fn serve_acp_interrupted_while_a_sessions_container_starts_removes_it() {
    interrupted(&["serve-acp"], an_acp_prompt, &["TERM"]);
}

#[test]
fn a_terminal_session_ended_while_its_container_starts_removes_it() {
    for signal in ["TERM", "HUP"] {
        interrupted(&[], a_typed_prompt, &[signal]);
    }
}

#[test]
fn a_second_signal_while_the_container_starts_still_removes_it() {
    interrupted(&["run", "go"], nothing, &["INT", "INT"]);
    interrupted(&["serve-mcp"], nothing, &["TERM", "TERM"]);
    interrupted(&[], a_typed_prompt, &["TERM", "HUP"]);
}

#[test]
fn a_run_whose_trajectory_cannot_begin_removes_its_container() {
    let stub = Stub::start(Vec::new());
    let dir = Scratch::new("container-trajectory");
    std::fs::create_dir_all(dir.path("ws")).unwrap();
    let engine = Engine::in_folder(&dir);
    // The engine notes a removal that comes after the run has reported how it ended.
    let program = dir.path("engine").join("docker");
    // Its container has a shell, so the run gets as far as the trajectory.
    let noting = DOCKER
        .replace(
            "rm) rm",
            "rm) [ -e \"$here/../logs/result.json\" ] && echo late >>\"$here/log\"; rm",
        )
        .replace(
            "esac",
            // every text it is given is answered as one that ran and printed nothing
            "  exec) text=$(cat); mark=$(printf '%s\\n' \"$text\" | grep -o '#ISH-[0-9A-Za-z_-]*' | head -n 1)\n \
             case \"$text\" in *' done $E'*) echo \"$mark done 0 0\" ;; esac\n echo \"$mark end\" ;;\nesac",
        );
    let text = dir.path("engine").join("text");
    std::fs::write(&text, noting).unwrap();
    let copied = std::process::Command::new("cp")
        .args([&text, &program])
        .status()
        .unwrap();
    assert!(copied.success());
    let home = dir.path("home");
    std::fs::create_dir_all(&home).unwrap();
    let ws = dir.path("ws").to_string_lossy().into_owned();
    // a folder cannot be written as the file
    let folder = dir.path("trajectory");
    std::fs::create_dir_all(&folder).unwrap();
    let status = ish(&home)
        .args([
            "code",
            "run",
            "go",
            "--workspace",
            &ws,
            "--model",
            "stub-model",
        ])
        .args(["--base-url", &stub.base_url, "--api-key-env", "STUB_KEY"])
        .args(["--sandbox", "container", "--trajectory"])
        .arg(&folder)
        .arg("--log-dir")
        .arg(dir.path("logs"))
        .current_dir(&ws)
        .env("PATH", engine.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
    engine.assert_removed("a trajectory that is a folder");
    let result = std::fs::read_to_string(dir.path("logs/result.json")).unwrap();
    assert!(
        result.contains("could not write the trajectory"),
        "{result}"
    );
    let log = engine.log();
    assert!(!log.iter().any(|line| line == "late"), "{log:?}");
}
