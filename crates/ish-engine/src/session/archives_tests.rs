//! The archives of a session have rows of their own: each is written once, with the step that made
//! it, and the state only names them.

use super::store::{SessionState, SessionStore};
use super::tests::{call, response, text, FixedTool, ScriptModel, TestFactory};
use super::{ProcessJobs, Session, SessionHost, SessionHostConfig};
use crate::types::ModelResponse;
use ish_data_plane::events::SessionOptions;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

const HOST: &str = "h";

fn host(path: &Path, script: Vec<ModelResponse>) -> SessionHost {
    let read = FixedTool::new("read", true, "contents");
    SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(path).unwrap()),
        factory: TestFactory::new(ScriptModel::new(script), vec![read]),
        jobs: ProcessJobs::new(),
    })
}

async fn prompt(session: &Arc<Session>, words: &str) {
    let mut turn = session.prompt(text(words)).await.unwrap();
    while turn.next().await.is_some() {}
}

fn says(words: &str) -> ModelResponse {
    response(Some(words), vec![])
}

fn state_json(store: &SessionStore, id: &str) -> String {
    let conn = store.connection();
    let sql = "SELECT state_json FROM ui_sessions WHERE id=?1";
    conn.query_row(sql, [id], |row| row.get(0)).unwrap()
}

/// A stored session with the archive `k`.
fn stored(store: &SessionStore, id: &str) -> SessionState {
    let state = SessionState {
        mode: "ask".into(),
        context_archives: [("k".to_string(), "archived".into())].into(),
        ..SessionState::default()
    };
    store.create_session(id, &state).unwrap();
    let owner = super::store::SessionOwner {
        host: HOST.into(),
        pid: 1,
        start_token: None,
    };
    store.claim(id, &owner, |_| false).unwrap();
    state
}

#[tokio::test]
async fn a_compaction_stores_its_archive_once_and_not_in_the_state() {
    let dir = tempfile::tempdir().unwrap();
    let long = format!("{} the end", "alpha ".repeat(1_500));
    let mut last = says("beta");
    last.prompt_tokens = 4_000;
    let host = host(
        &dir.path().join("s.db"),
        vec![says(&long), last, says("Goal: port it.")],
    );
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    prompt(&session, "one").await;
    prompt(&session, "two").await;
    session.compact(None).await.unwrap();
    let store = &host.inner.store;
    let rows = store.archives(session.id());
    assert_eq!(rows.len(), 1);
    let (key, archive) = rows.first_key_value().unwrap();
    assert!(archive.contains(&long));
    let state = state_json(store, session.id());
    assert!(!state.contains("alpha"), "{state}");
    let state: Value = serde_json::from_str(&state).unwrap();
    assert_eq!(state["archive_keys"], json!([key]));
    // no later step writes it again
    store.execute_batch(
        "CREATE TRIGGER again BEFORE INSERT ON ui_archives BEGIN SELECT RAISE(ABORT, 'again'); END",
    );
    prompt(&session, "three").await;
    assert_eq!(session.log_failure(), None);
    assert_eq!(store.archives(session.id()), rows);
}

/// What a step writes does not grow with the archives: 20 MB of them, and under one of the log.
#[tokio::test]
async fn a_step_writes_none_of_the_archives_there_are() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let reads = response(None, vec![call("a", "read", json!({"path": "a.txt"}))]);
    let host = host(&path, vec![reads, says("done")]);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let archives = [("k".to_string(), "x".repeat(20_000_000))].into();
    let changed = session.commit::<_, super::UiError>(|state, _| {
        state.set_archives(&archives);
        Ok(())
    });
    changed.unwrap();
    let store = &host.inner.store;
    store.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    prompt(&session, "one").await;
    let written = std::fs::metadata(dir.path().join("s.db-wal"))
        .unwrap()
        .len();
    assert!((1..1_000_000).contains(&written), "{written} bytes");
    let state = state_json(store, session.id()).len();
    assert!(state < 16_000, "{state} bytes");
    assert_eq!(store.archives(session.id())["k"].len(), 20_000_000);
}

#[tokio::test]
async fn a_load_brings_the_archives_back_and_refuses_when_one_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let host = host(&dir.path().join("s.db"), vec![says("done")]);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    prompt(&session, "one").await;
    let changed = session.commit::<_, super::UiError>(|state, _| {
        state.set_archives(&[("k".to_string(), "archived".to_string())].into());
        Ok(())
    });
    changed.unwrap();
    let id = session.id().to_string();
    session.close().await;
    drop(session);
    let loaded = host.load_session(&id, None).await.unwrap().session;
    assert_eq!(&*loaded.state.lock().context_archives["k"], "archived");
    loaded.close().await;
    drop(loaded);

    host.inner.store.execute_batch("DELETE FROM ui_archives");
    let refused = host.load_session(&id, None).await.err().unwrap();
    assert!(refused.message.contains("the archive k"), "{refused:?}");
    host.delete_session(&id).await.unwrap();
    assert!(host.inner.store.load_state(&id).unwrap().is_none());
}

#[test]
fn every_way_to_delete_a_session_takes_its_archives() {
    let store = SessionStore::open_in_memory().unwrap();
    let other = stored(&store, "other").context_archives;
    for id in ["whole", "record", "stub"] {
        let state = stored(&store, id);
        assert_eq!(store.archives(id), state.context_archives);
        let deleted = match id {
            "whole" => store.delete(id, HOST),
            "record" => store.delete_record(id, HOST),
            _ => store.keep_stub(id, HOST, &[], true),
        };
        deleted.unwrap();
        assert!(store.archives(id).is_empty(), "{id}");
    }
    assert_eq!(store.archives("other"), other);
}
