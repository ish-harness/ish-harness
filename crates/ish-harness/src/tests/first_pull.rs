//! The first pull of a stream names no event (`after` is not sent), the next one the event handed out. The requests are read
//! from the core's trace, which a process opens once, so they are sent by a child of this test.

use crate::errors::Error;
use crate::types::{HostModelRequest, ModelResponse};
use crate::{Agent, ModelChunks};

const CHILD: &str = "ISH_FIRST_PULL_CHILD";

fn answer(_request: HostModelRequest, _chunks: ModelChunks) -> Result<ModelResponse, Error> {
    Ok(ModelResponse::new().content("done"))
}

#[test]
fn the_first_pull_of_a_stream_names_no_event() {
    if std::env::var_os(CHILD).is_some() {
        let stream = Agent::new()
            .model_handler(answer)
            .stream("x")
            .expect("a stream");
        while stream.next().expect("an event").is_some() {}
        return;
    }
    let trace = std::env::temp_dir().join(format!("ish-first-pull-{}", std::process::id()));
    let child = std::process::Command::new(std::env::current_exe().expect("this test"))
        .args([
            "--exact",
            "tests::first_pull::the_first_pull_of_a_stream_names_no_event",
        ])
        .env(CHILD, "1")
        .env("ISH_ABI_TRACE_FILE", &trace)
        .status()
        .expect("the child runs");
    assert!(child.success());
    let lines = std::fs::read_to_string(&trace).expect("a trace");
    std::fs::remove_file(&trace).expect("removed");
    let pulls: Vec<&str> = lines
        .lines()
        .filter(|line| line.starts_with("agent.stream.advance\t"))
        .collect();
    assert!(!pulls[0].contains("\"after\""), "{}", pulls[0]);
    assert!(pulls[1].contains("\"after\":"), "{}", pulls[1]);
}
