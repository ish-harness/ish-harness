//! A program's sign-in and a free-text config option, over the mock client: every message is
//! checked against the vendored schema.

use super::test_support::*;
use super::AcpServerConfig;
use crate::session::tests::{host_with, response, ScriptModel, TestFactory};
use crate::session::{
    SessionContext, SessionFactory, SessionHost, SignIn, TerminalAuth, TurnAgent, TurnBuild,
};
use ish_data_plane::events::{ConfigOption, UiError};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// Signed in or not; `gate` holds a look at the status up for as long as a test has it locked.
#[derive(Default)]
struct Fake {
    key: Mutex<bool>,
    gate: Mutex<()>,
    refuses_logout: bool,
}

impl SignIn for Fake {
    fn terminal(&self) -> TerminalAuth {
        TerminalAuth {
            id: "login".into(),
            name: "Sign in".into(),
            description: "Enter a key".into(),
            args: vec!["--login".into()],
        }
    }
    fn status(&self) -> Value {
        let _open = self.gate.lock();
        if *self.key.lock() {
            json!({"state": "authenticated", "accounts": [{"label": "a key"}]})
        } else {
            json!({"state": "unauthenticated", "accounts": []})
        }
    }
    fn logout(&self) -> Result<(), String> {
        if self.refuses_logout {
            return Err("the store is locked".into());
        }
        *self.key.lock() = false;
        Ok(())
    }
}

/// An agent whose `model` takes any text, as an SDK agent's does.
struct FreeModel(Arc<TestFactory>, Arc<Fake>);

impl SessionFactory for FreeModel {
    fn config_options(&self, _context: &SessionContext) -> Vec<ConfigOption> {
        vec![ConfigOption {
            key: "model".into(),
            name: "Model".into(),
            description: "The model".into(),
            value_type: "string".into(),
            value: json!("one"),
            allowed_values: vec![],
            category: Some("model".into()),
        }]
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.0.build_turn(build)
    }
    fn sign_in(&self) -> Option<Arc<dyn SignIn>> {
        Some(self.1.clone())
    }
    fn auth_env_names(&self) -> Vec<String> {
        vec!["ISH_TEST_KEY".into()]
    }
}

fn serve_sign_in(sign_in: &Arc<Fake>) -> (Arc<MockClient>, SessionHost) {
    let model = ScriptModel::new(vec![response(Some("done"), vec![])]);
    let (host, _) = host_with(Arc::new(FreeModel(
        TestFactory::new(model, vec![]),
        sign_in.clone(),
    )));
    let config = AcpServerConfig::new(host.clone()).with_env_lookup(lookup(HashMap::new()));
    (MockClient::start(config), host)
}

fn terminal() -> Value {
    json!({"auth": {"terminal": true}})
}

#[tokio::test]
async fn a_host_whose_program_has_no_sign_in_cannot_say_who_is_signed_in() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    assert_eq!(host.auth_status(), json!({"state": "unknown"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_of_the_sign_in_is_sent_once() {
    let sign_in = Arc::new(Fake::default());
    let (client, host) = serve_sign_in(&sign_in);
    client.initialize(terminal()).await;
    let status = client.request("auth/status", json!({})).await.unwrap();
    assert_eq!(host.auth_status(), status);
    assert_eq!(status["state"], "unauthenticated");
    let refused = client
        .request("authenticate", json!({"methodId": "login"}))
        .await
        .unwrap_err();
    assert_eq!(refused["code"], -32000, "{refused}");
    // asked again with nothing changed: no update
    client.request("auth/status", json!({})).await.unwrap();
    assert!(client.params_of("auth/status_update").is_empty());

    // a login in a terminal: the next request reports it, and the ones after it do not
    *sign_in.key.lock() = true;
    for _ in 0..3 {
        client
            .request("authenticate", json!({"methodId": "login"}))
            .await
            .unwrap();
    }
    client
        .request("logout", json!({}))
        .await
        .expect("the key is removed");
    client
        .wait_until("both updates", |_| {
            client.params_of("auth/status_update").len() >= 2
        })
        .await;
    client.finish().await;
    let states: Vec<Value> = client
        .params_of("auth/status_update")
        .iter()
        .map(|update| update["state"].clone())
        .collect();
    assert_eq!(states, ["authenticated", "unauthenticated"]);
}

/// A login elsewhere is also seen by a `session/load`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_load_reports_a_change_of_the_sign_in() {
    let sign_in = Arc::new(Fake::default());
    let (client, host) = serve_sign_in(&sign_in);
    client.initialize(terminal()).await;
    client.request("auth/status", json!({})).await.unwrap();
    let session = host.start_session(Default::default()).await.unwrap();
    *sign_in.key.lock() = true;
    assert!(client.params_of("auth/status_update").is_empty());
    let folder = super::test_support::workspace();
    client
        .request(
            "session/load",
            json!({"sessionId": session.id(), "cwd": folder, "mcpServers": []}),
        )
        .await
        .unwrap();
    client
        .wait_until("the update", |_| {
            client.params_of("auth/status_update").len() == 1
        })
        .await;
    client.finish().await;
}

/// A credential store may ask the person first: meanwhile the server serves everything else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_that_takes_its_time_holds_up_no_other_request() {
    let sign_in = Arc::new(Fake::default());
    let held = sign_in.clone();
    let (close, closed) = std::sync::mpsc::channel::<()>();
    let (open, opened) = tokio::sync::oneshot::channel();
    let holder = std::thread::spawn(move || {
        let _gate = held.gate.lock();
        open.send(()).unwrap();
        let _ = closed.recv();
    });
    opened.await.unwrap();
    let (client, _) = serve_sign_in(&sign_in);
    client.initialize(terminal()).await;
    let status = client.start_request("auth/status", json!({}));
    let id = client.new_session(json!([])).await;
    let done = client.prompt(&id, "go").await.unwrap();
    assert_eq!(done["stopReason"], "end_turn");
    drop(close);
    holder.join().unwrap();
    assert_eq!(status.wait().await.unwrap()["state"], "unauthenticated");
    client.finish().await;
}

#[tokio::test]
async fn a_logout_the_store_refuses_is_an_error_and_a_client_without_terminals_gets_no_terminal_method(
) {
    let sign_in = Arc::new(Fake {
        refuses_logout: true,
        ..Fake::default()
    });
    *sign_in.key.lock() = true;
    let (client, _) = serve_sign_in(&sign_in);
    let hello = client.initialize(json!({})).await;
    let methods = hello["authMethods"].as_array().unwrap();
    assert_eq!(methods.len(), 1, "{hello}");
    assert_eq!(methods[0]["id"], "env_var:ISH_TEST_KEY");
    let error = client.request("logout", json!({})).await.unwrap_err();
    assert!(error["message"].as_str().unwrap().contains("locked"));
    let status = client.request("auth/status", json!({})).await.unwrap();
    assert_eq!(status["state"], "authenticated");
    client.finish().await;
}

#[tokio::test]
async fn a_free_text_option_is_a_select_that_takes_other_text() {
    let (client, host) = serve_sign_in(&Arc::new(Fake::default()));
    client.initialize(json!({})).await;
    let id = client.new_session(json!([])).await;
    let set = json!({"sessionId": id, "configId": "model", "value": "two"});
    let answer = client
        .request("session/set_config_option", set)
        .await
        .unwrap();
    assert_eq!(
        answer["configOptions"],
        json!([{
            "id": "model", "name": "Model", "description": "The model", "category": "model",
            "type": "select", "currentValue": "two",
            "options": [{"value": "two", "name": "two"}],
            "_meta": {"ish": {"freeText": true}},
        }])
    );
    assert_eq!(host.session(&id).unwrap().config()[0].value, "two");
    client.finish().await;
}
