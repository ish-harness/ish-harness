//! An ordinary run, stream and session, read to their end, closed unread and left early, warn of nothing.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::types::ModelResponse;
use ish_harness::*;
use std::process::Command;

const CHILD: &str = "ISH_TEST_QUIET_RUN_CHILD";

fn read_to_end(stream: AgentStream) {
    for event in stream.clone() {
        event.unwrap();
    }
    stream.result().unwrap();
    stream.close().unwrap();
}

fn left_early(stream: AgentStream) {
    stream.clone().next().unwrap().unwrap();
    stream.close().unwrap();
}

fn closed_unread(stream: AgentStream) {
    stream.close().unwrap();
}

/// The child's part: what it does in any other test run is nothing.
#[test]
fn quiet_run_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let agent =
        Agent::new().model_handler(|_request, _chunks| Ok(ModelResponse::new().content("done")));
    agent.run("x").unwrap();
    for turn in [read_to_end, left_early, closed_unread] {
        turn(agent.stream("x").unwrap());
        let session = agent.start_session().unwrap();
        turn(session.prompt("x").unwrap());
        session.close().unwrap();
    }
    println!("quiet run child ok");
}

#[test]
fn ordinary_runs_streams_and_sessions_print_no_warning() {
    // a child process, so that all of standard error is read, the library's own lines too
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "quiet_run_child", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr),
    );
    assert!(
        child.status.success() && stdout.contains("quiet run child ok"),
        "{stdout}{stderr}"
    );
    assert!(!stderr.contains("ish: warning"), "{stderr}");
}
