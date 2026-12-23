//! A step of a long session does not copy the conversation it goes on from. Every write replaces
//! the state by a changed copy, so a message that is the same allocation after a turn was not
//! copied by any write of it.

use super::store::{archive_texts, SessionState, SessionStore};
use super::tests::{call, host_with, response, text, FixedTool, ScriptModel, TestFactory};
use super::{Session, SessionHost, UiError};
use crate::types::ModelResponse;
use ish_data_plane::events::SessionOptions;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

const ARCHIVE: &str = "context_archive_1";

fn reads(id: &str) -> ModelResponse {
    response(None, vec![call(id, "read", json!({"path": "a.txt"}))])
}

fn says(words: &str) -> ModelResponse {
    response(Some(words), vec![])
}

async fn prompt(session: &Arc<Session>, words: &str) {
    let mut turn = session.prompt(text(words)).await.unwrap();
    while turn.next().await.is_some() {}
}

/// A session with one turn and an archive, and its state.
async fn begun(then: Vec<ModelResponse>) -> (SessionHost, Arc<Session>, SessionState) {
    let mut script = vec![reads("a"), says("first")];
    script.extend(then);
    let read = FixedTool::new("read", true, "contents");
    let factory = TestFactory::new(ScriptModel::new(script), vec![read]);
    let (host, _) = host_with(factory);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    prompt(&session, "one").await;
    let mut state = session.state.lock();
    let archives = &mut state.context_archives;
    archives.insert(ARCHIVE.into(), "archived".into());
    let before = state.clone();
    drop(state);
    (host, session, before)
}

#[tokio::test]
async fn a_turn_copies_no_message_and_no_archive_of_the_turns_before_it() {
    let (host, session, before) = begun(vec![reads("b"), reads("c"), says("second")]).await;
    prompt(&session, "two").await;
    session.save_state();
    let after = session.state.lock().clone();
    assert_eq!(after.history_epoch, before.history_epoch);
    // the prompt, two calls with their results, and the answer
    assert_eq!(after.history.len(), before.history.len() + 6);
    for (index, (old, new)) in before.history.iter().zip(&after.history).enumerate() {
        assert!(Arc::ptr_eq(old, new), "message {index} was copied");
    }
    let archive = |state: &SessionState| state.context_archives[ARCHIVE].clone();
    assert!(Arc::ptr_eq(&archive(&before), &archive(&after)));
    // and what is stored is all of it
    let stored = host.inner.store.load_state(session.id()).unwrap().unwrap();
    assert_eq!(stored.history, after.history);
    assert_eq!(stored.context_archives, after.context_archives);
}

#[tokio::test]
async fn a_refused_change_leaves_the_conversation_and_the_archives_as_they_were() {
    let (_host, session, before) = begun(vec![]).await;
    let refused = session.commit::<(), UiError>(|state, _| {
        state.rewrite_history(vec![Arc::new(json!({"role": "user", "content": "short"}))]);
        state.set_archives(&[("context_archive_2".to_string(), "new".to_string())].into());
        Err(UiError::turn_running())
    });
    assert!(refused.is_err());
    assert_eq!(*session.state.lock(), before);
}

#[test]
fn an_archive_that_stays_is_shared_and_one_that_went_is_dropped() {
    let mut state = SessionState::default();
    let given = |keys: &[&str]| {
        let texts = keys
            .iter()
            .map(|key| (key.to_string(), format!("text of {key}")));
        texts.collect::<BTreeMap<_, _>>()
    };
    state.set_archives(&given(&["a", "b"]));
    let kept = state.context_archives["b"].clone();
    state.set_archives(&given(&["b", "c"]));
    assert_eq!(archive_texts(&state.context_archives), given(&["b", "c"]));
    assert!(Arc::ptr_eq(&kept, &state.context_archives["b"]));
}

/// The state is written without a tree of values in between. What is stored is that tree.
#[test]
fn the_stored_state_holds_every_member_with_its_exact_value() {
    let mut state = SessionState {
        mode: "ask".into(),
        undone: vec![(u64::MAX - 1, u64::MAX)],
        history: vec![Arc::new(json!({"role": "user", "content": "kept in rows"}))],
        ..SessionState::default()
    };
    state.cost.known_usd = 0.1 + 0.2;
    assert_eq!(state.title, None);
    let store = SessionStore::open_in_memory().unwrap();
    store.create_session("s", &state).unwrap();
    let text: String = store
        .connection()
        .query_row("SELECT state_json FROM ui_sessions", [], |row| row.get(0))
        .unwrap();
    let stored: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(stored, serde_json::to_value(&state).unwrap());
    assert_eq!(stored["undone"][0][1].as_u64(), Some(u64::MAX));
    assert_eq!(stored["cost"]["usd"].as_f64(), Some(0.1 + 0.2));
    assert_eq!(stored.get("title"), Some(&Value::Null));
    assert_eq!(stored.get("history"), None);
    assert_eq!(store.load_state("s").unwrap().unwrap(), state);
}
