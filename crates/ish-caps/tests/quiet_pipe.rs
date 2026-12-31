//! In a program of its own: it gives `SIGPIPE` its default, which ends the process, as a program that loads ish-core
//! and does not ignore the signal has it.
#![cfg(unix)]

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use std::io::Write;
use std::process::{Command, Stdio};

use ish_caps::quiet_pipe::without_sigpipe;

#[test]
fn a_write_to_a_child_that_has_ended_is_an_error_and_not_a_signal() {
    // Safety: this test program has this one test.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let mut child = Command::new("true").stdin(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    child.wait().unwrap();
    let written = without_sigpipe(&mut stdin, |pipe| pipe.write_all(b"unread"));
    assert_eq!(written.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
}
