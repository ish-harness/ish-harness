//! What a console event does to the interactive session on Windows.
#![cfg(windows)]

mod support;

use std::process::Stdio;
use support::*;

/// Ctrl-Break ends the session, while a turn runs: with Ctrl-C left to the turns, it is still listened to.
#[test]
fn ctrl_break_ends_an_interactive_session() {
    let stub = Stub::start(vec![Reply::Hang]);
    let dir = Scratch::new("console-events");
    let (ws, home) = (dir.path("ws"), dir.path("home"));
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let mut command = ish(&home);
    command
        .args(["code", "--model", "stub-model", "--base-url"])
        .args([&stub.base_url, "--api-key-env", "STUB_KEY"])
        .current_dir(&ws)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = interruptible(&mut command).spawn().unwrap();
    // Held open: the event, not the end of the input, ends the session.
    let mut stdin = child.stdin.take().unwrap();
    std::io::Write::write_all(&mut stdin, b"go\n").unwrap();
    wait_until("the model was asked", || !stub.requests().is_empty());
    interrupt(&child);
    let mut exit = None;
    wait_until("the session ended", || {
        exit = child.try_wait().unwrap();
        exit.is_some()
    });
    assert_eq!(exit.unwrap().code(), Some(130));
}
