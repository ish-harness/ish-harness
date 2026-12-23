//! The handle of an agent's functions is closed when the call that opened it ends. When that close fails, the session the call made is
//! closed too before the error is raised. And a process that closes a session and exits at once ends cleanly: the closed notice of the
//! agent's functions may still be on its way.

use crate::errors::Error;
use crate::handlers::StorageHandler;
use crate::runtime::{closing, native_call, Held};
use crate::types::{ModelResponse, StorageRequest, WalMode};
use crate::{
    Agent, AgentSession, Cancellation, ModelChunks, Persistence, PersistenceOptions, Tool,
};
use serde_json::{json, Map, Value as Json};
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

fn session_open(id: &str) -> bool {
    native_call("session.config", &json!({"handle": id}).to_string()).is_ok()
}

/// A handle whose close fails in Rust: a store that still has a record its connector refuses to take.
fn failing_close() -> (Persistence, Held) {
    let storage = StorageHandler::blocking(|request: StorageRequest, _: &Cancellation| {
        let refused = matches!(
            request,
            StorageRequest::StoragePut(_) | StorageRequest::StoragePutIf(_)
        );
        if refused {
            return Err(Error::new("the store is down", None, Map::new(), None));
        }
        Ok(Json::Null)
    });
    let store = Persistence::new(PersistenceOptions {
        storage: Some(storage),
        mode: Some(WalMode::TIERED),
        ..PersistenceOptions::new()
    })
    .unwrap();
    store.save_session_message("s").unwrap();
    let id = store.handle_id().unwrap();
    (store, Held::open(id, Json::Null, "Agent"))
}

#[test]
fn a_session_whose_functions_handle_fails_to_close_is_closed_before_the_error() {
    let (_store, host) = failing_close();
    let made = std::cell::RefCell::new(None);
    let start = || -> Result<AgentSession, Error> {
        let session = agent().start_session()?;
        // Another reference to the session, so that dropping the one the helper has closes nothing.
        *made.borrow_mut() = Some((session.handle_id()?, session.clone()));
        Ok(session)
    };
    let Err(error) = closing(&host, start, |made| drop(made.close())) else {
        panic!("the close did not fail");
    };
    assert!(error.to_string().contains("the store is down"), "{error}");
    let (id, _session) = made.take().unwrap();
    assert!(!session_open(&id), "the session is still open");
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
