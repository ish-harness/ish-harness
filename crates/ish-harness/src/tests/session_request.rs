//! Starting and loading a session send what every other SDK sends: one `agent.request.layer` over the agent's own
//! members and nothing else, then the session operation. The operations are read from the core's trace, which a
//! process opens once, so they run in a child of this test.

use crate::Agent;

const CHILD: &str = "ISH_SESSION_REQUEST_CHILD";

#[test]
fn a_session_is_started_and_loaded_with_the_requests_every_sdk_sends() {
    if std::env::var_os(CHILD).is_some() {
        let mut agent = Agent::new();
        agent.session_id = Some("traced".into());
        let session = agent.start_session().expect("a session");
        session.close().expect("closed");
        let _ = agent.load_session("traced");
        return;
    }
    let trace = std::env::temp_dir().join(format!("ish-session-trace-{}", std::process::id()));
    let child = std::process::Command::new(std::env::current_exe().expect("this test"))
        .args([
            "--exact",
            "tests::session_request::a_session_is_started_and_loaded_with_the_requests_every_sdk_sends",
        ])
        .env(CHILD, "1")
        .env("ISH_ABI_TRACE_FILE", &trace)
        .status()
        .expect("the child runs");
    assert!(child.success());
    let lines = std::fs::read_to_string(&trace).expect("a trace");
    std::fs::remove_file(&trace).expect("removed");
    let layers: Vec<&str> = lines
        .lines()
        .filter_map(|line| line.strip_prefix("agent.request.layer\t"))
        .collect();
    assert_eq!(
        layers, [r#"{"layers":[{"session_id":"traced"}]}"#; 2],
        "{lines}"
    );
}
