//! A process that closes a session and exits at once ends cleanly: the closed notice of the agent's functions may still be on
//! its way.

use crate::errors::Error;
use crate::types::ModelResponse;
use crate::{Agent, Cancellation, ModelChunks, Tool};
use serde_json::{Map, Value as Json};
use std::process::{Command, Stdio};

fn agent() -> Agent {
    let echo = |arguments: Map<String, Json>, _: Cancellation| -> Result<Json, Error> {
        Ok(Json::Object(arguments))
    };
    let model = |_request: crate::types::HostModelRequest,
                 _chunks: ModelChunks|
     -> Result<ModelResponse, Error> { Ok(ModelResponse::new().content("done")) };
    Agent::new()
        .model_handler(model)
        .tools([Tool::new("echo", "Echoes.", "text: string", echo)])
}

const EXIT_CHILD: &str = "ISH_TEST_CLOSE_THEN_EXIT_CHILD";

/// The child of the next test: the process exits right after the close.
#[test]
fn close_then_exit_child() {
    if std::env::var_os(EXIT_CHILD).is_some() {
        agent().start_session().unwrap().close().unwrap();
        std::process::exit(0);
    }
}

#[test]
fn a_process_that_closes_a_session_and_exits_at_once_ends_cleanly() {
    for _ in 0..10 {
        let children = [(); 5].map(|()| {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::agent_host_close::close_then_exit_child"])
                .env(EXIT_CHILD, "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        });
        for child in children {
            let output = child.wait_with_output().unwrap();
            let shown = String::from_utf8_lossy(&output.stdout);
            // libtest would name the result of a test that returned: this one ended the process.
            assert!(!shown.contains("test result"), "{shown}");
            assert!(output.status.success(), "{:?}", output);
            assert!(output.stderr.is_empty(), "{:?}", output);
        }
    }
}
