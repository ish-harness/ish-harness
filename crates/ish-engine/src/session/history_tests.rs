use super::super::store::{SessionOwner, SessionState};
use super::super::tests::{call, host_with, response, text, FixedTool, ScriptModel, TestFactory};
use super::*;
use crate::session::{NoJobs, SessionHostConfig, SessionOptions};
use serde_json::{json, Value};
use std::sync::Arc;

fn owner() -> SessionOwner {
    SessionOwner {
        host: "test".into(),
        pid: 1,
        start_token: None,
    }
}

fn event(sequence: u64, kind: &str, payload: Value) -> CoreEvent {
    CoreEvent {
        event_id: CoreEvent::event_id_for("s", sequence),
        session_id: "s".into(),
        sequence,
        kind: kind.into(),
        payload,
        time_ms: sequence as i64,
        parent_tool_call_id: None,
        child_sequence: None,
    }
}

/// A store with session `s` holding these events, numbered from 1.
fn stored(events: &[(&str, Value)]) -> Arc<SessionStore> {
    let store = SessionStore::open_in_memory().unwrap();
    store.create_session("s", &SessionState::default()).unwrap();
    store.claim("s", &owner(), |_| false).unwrap();
    for (n, (kind, payload)) in events.iter().enumerate() {
        store
            .append_event(&event(n as u64 + 1, kind, payload.clone()), "test")
            .unwrap();
    }
    Arc::new(store)
}

fn host_of(store: Arc<SessionStore>) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store,
        factory: TestFactory::new(ScriptModel::new(vec![]), vec![]),
        jobs: Arc::new(NoJobs),
    })
}

fn sequences(page: &EventPage) -> Vec<u64> {
    page.events.iter().map(|e| e.sequence).collect()
}

fn numbered(count: usize) -> Arc<SessionStore> {
    let events: Vec<(&str, Value)> = (0..count).map(|n| ("plan", json!({ "n": n }))).collect();
    stored(&events)
}

#[test]
fn a_log_is_read_backwards_from_its_end_to_its_beginning() {
    let store = numbered(7);
    let last = store.events_before("s", None, 3).unwrap();
    assert_eq!(sequences(&last), [5, 6, 7]);
    assert_eq!(last.next_before, Some(5));
    let middle = store.events_before("s", last.next_before, 3).unwrap();
    assert_eq!(sequences(&middle), [2, 3, 4]);
    let first = store.events_before("s", middle.next_before, 3).unwrap();
    assert_eq!(sequences(&first), [1]);
    assert!(!first.has_more());
    // a page that ends at the first event has nothing older either
    let whole = store.events_before("s", Some(4), 3).unwrap();
    assert_eq!(
        (sequences(&whole), whole.next_before),
        (vec![1, 2, 3], None)
    );
}

/// Wherever a page lies, the store walks the rows of the page and no newer ones.
#[test]
fn a_page_costs_the_same_at_both_ends_of_a_long_log() {
    let store = stored(&[]);
    store.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100000) \
         INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms) \
         SELECT 's', i, 'e' || i, 'plan', '{}', i FROM n;",
    );
    // the steps SQLite's machine took for a page; one row is a dozen or so
    let steps = |before| {
        let status = |store: &SessionStore| {
            let conn = store.conn.lock();
            let statement = conn.prepare_cached(EVENTS_BEFORE).unwrap();
            statement.reset_status(rusqlite::StatementStatus::VmStep)
        };
        status(&store);
        let page = store.events_before("s", before, 50).unwrap();
        assert_eq!(page.events.len(), 50);
        status(&store)
    };
    let (newest, oldest) = (steps(None), steps(Some(51)));
    assert!(newest > 50, "{newest}: the page was not counted");
    assert!(newest < 2_000, "{newest} steps for the newest page");
    assert!(oldest < 2_000, "{oldest} steps for the oldest page");
}

#[test]
fn before_the_first_event_is_nothing_and_past_the_last_is_the_end() {
    let store = numbered(4);
    for before in [0, 1] {
        let page = store.events_before("s", Some(before), 10).unwrap();
        assert_eq!(page, EventPage::default());
    }
    for before in [5, 100, u64::MAX] {
        let page = store.events_before("s", Some(before), 2).unwrap();
        assert_eq!(sequences(&page), [3, 4], "before {before}");
    }
    assert_eq!(
        store.events_before("none", None, 10).unwrap(),
        EventPage::default()
    );
}

#[test]
fn a_page_holds_at_least_one_event_and_at_most_a_page_of_the_store() {
    let store = numbered(STORED_PAGE + 5);
    assert_eq!(store.events_before("s", None, 0).unwrap().events.len(), 1);
    let page = store.events_before("s", None, usize::MAX).unwrap();
    assert_eq!(page.events.len(), STORED_PAGE);
    assert_eq!(page.next_before, Some(6));
}

#[test]
fn a_page_is_bounded_by_its_bytes() {
    let text = "x".repeat(PAGE_BYTES / 2);
    let large = || json!({ "text": text });
    let store = stored(&[
        ("plan", large()),
        ("plan", json!({"text": "x".repeat(PAGE_BYTES + 1)})),
        ("plan", large()),
        ("plan", json!({})),
    ]);
    let mut pages = Vec::new();
    let mut before = None;
    loop {
        let page = store.events_before("s", before, 100).unwrap();
        pages.push(sequences(&page));
        before = page.next_before;
        if before.is_none() {
            break;
        }
    }
    assert_eq!(pages, [vec![3, 4], vec![2], vec![1]]);
}

/// Pages read backwards, put together, are the log read forwards: across turns, a compaction and
/// the events appended while they are read.
#[tokio::test]
async fn backward_pages_together_are_the_log_while_it_grows() {
    let model = ScriptModel::new(vec![
        response(Some("one"), vec![call("c1", "look", json!({}))]),
        response(Some("two"), vec![]),
        response(Some("three"), vec![]),
        response(Some("four"), vec![]),
    ]);
    let look = FixedTool::new("look", true, "seen");
    let (host, _) = host_with(TestFactory::new(model, vec![look]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.prompt(text("a")).await.unwrap().finish().await;
    session.emit("compaction", json!({"summary": "so far"}));
    session.prompt(text("b")).await.unwrap().finish().await;
    let forward = host.stored_events(session.id(), 0).unwrap();
    assert!(forward.iter().any(|e| e.kind == "compaction"));
    for limit in 1..=forward.len() + 1 {
        let mut backward: Vec<CoreEvent> = Vec::new();
        let mut before = Some(forward.last().unwrap().sequence + 1);
        while before.is_some() {
            let page = host.events_before(session.id(), before, limit).unwrap();
            session.emit("plan", json!({"entries": []}));
            before = page.next_before;
            backward.splice(0..0, page.events);
        }
        assert_eq!(backward, forward, "pages of {limit}");
    }
    let end = host.events_before(session.id(), None, 1).unwrap();
    assert_eq!(sequences(&end), [session.last_sequence()]);
}

#[tokio::test]
async fn an_unknown_session_is_not_found() {
    let host = host_of(numbered(1));
    for error in [
        host.events_before("nope", None, 5).unwrap_err(),
        host.history_before("nope", None, 5).unwrap_err(),
    ] {
        assert_eq!(error.code.as_str(), "session_not_found");
    }
    // a session that is stored and not live is read
    assert_eq!(host.events_before("s", None, 5).unwrap().events.len(), 1);
}

/// The pages of the history view, whatever their size, leave out what a retry in a later page
/// superseded: together they are the history view of the log.
#[tokio::test]
async fn history_pages_leave_out_chunks_a_later_retry_superseded() {
    let token = |text: &str, attempt: u64| ("token", json!({"text": text, "attempt": attempt}));
    let mut events = vec![("turn_start", json!({"turn_id": "t", "prompt": []}))];
    // longer than what is read ahead at a time
    events.extend((0..AHEAD * 2).map(|_| token("wrong", 1)));
    events.push(("stream_retry", json!({"attempt": 2})));
    events.push(token("right", 2));
    events.push(("tool_start", json!({"id": "c", "name": "look"})));
    events.push(("tool_end", json!({"id": "c", "result": "seen"})));
    events.push(token("done", 1));
    events.push(("turn_end", json!({"turn_id": "t"})));
    let host = host_of(stored(&events));
    let view = host.stored_history("s").unwrap();
    assert!(view.iter().all(|e| e.payload["text"] != "wrong"));
    for limit in [1, 3, 64, 100, STORED_PAGE] {
        let mut pages = Vec::new();
        let mut before = None;
        loop {
            let page = host.history_before("s", before, limit).unwrap();
            pages.splice(0..0, page.events);
            before = page.next_before;
            if before.is_none() {
                break;
            }
        }
        assert_eq!(pages, view, "pages of {limit}");
    }
}

#[tokio::test]
async fn an_idle_session_is_resumed_with_its_settings_and_no_turn() {
    let model = ScriptModel::new(vec![response(Some("ok"), vec![])]);
    let (host, _) = host_with(TestFactory::new(model, vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let new = session.resume_state().unwrap();
    assert_eq!((new.title, new.turn), (None, None));
    session.prompt(text("fix it")).await.unwrap().finish().await;
    session.set_mode("readonly").unwrap();
    let state = session.resume_state().unwrap();
    assert_eq!(state.title, Some(("fix it".into(), TitleSource::Prompt)));
    assert_eq!(state.mode, Mode::Readonly);
    assert_eq!(
        serde_json::to_value(&state.config).unwrap(),
        serde_json::to_value(session.config()).unwrap()
    );
    assert!(!state.config.is_empty());
    assert_eq!(state.last_sequence, session.last_sequence());
    assert_eq!((state.turn, state.permissions.len()), (None, 0));
}

#[tokio::test]
async fn a_running_turn_is_resumed_with_its_pending_permission_and_then_without() {
    let look = |id: &str| call(id, "bash", json!({"command": "ls"}));
    let model = ScriptModel::new(vec![
        response(None, vec![look("c1")]),
        response(None, vec![look("c2")]),
        response(Some("ok"), vec![]),
    ]);
    let bash = FixedTool::new("bash", false, "ran");
    let (host, _) = host_with(TestFactory::new(model, vec![bash]));
    let options = SessionOptions {
        mode: Some("ask".into()),
        ..Default::default()
    };
    let session = host.start_session(options).await.unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let start = turn.next().await.unwrap();
    let running = Some(RunningTurn {
        turn_id: start.payload["turn_id"].as_str().unwrap().into(),
        sequence: start.sequence,
    });
    for tool_call in ["c1", "c2"] {
        let request = loop {
            let event = turn.next().await.unwrap();
            if event.kind == "permission_requested" {
                break event;
            }
        };
        // the first request, answered by now, is not told again
        let state = session.resume_state().unwrap();
        assert_eq!(state.permissions, std::slice::from_ref(&request));
        assert_eq!(request.payload["tool_call_id"], tool_call);
        assert_eq!((state.turn, state.turn_running), (running.clone(), true));
        let id = request.payload["request_id"].as_str().unwrap();
        session.answer_permission(id, "allow_once").unwrap();
        assert!(session.resume_state().unwrap().permissions.is_empty());
    }
    turn.finish().await;
    let state = session.resume_state().unwrap();
    assert!(!state.turn_running);
    assert_eq!((state.turn, state.permissions.len()), (None, 0));
}

/// After the process died in a turn, a load ends that turn: the client is told of no turn and no
/// request, and reads only what came after the last event it has.
#[tokio::test]
async fn a_session_is_resumed_after_a_restart_without_a_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let state = SessionState {
        mode: "ask".into(),
        title: Some("Mine".into()),
        title_source: Some(TitleSource::User),
        ..Default::default()
    };
    {
        let store = SessionStore::open(&path).unwrap();
        store.create_session("s", &state).unwrap();
        store.claim("s", &owner(), |_| false).unwrap();
        for (n, (kind, payload)) in [
            ("turn_start", json!({"turn_id": "t", "prompt": []})),
            ("tool_start", json!({"id": "c", "name": "bash"})),
            (
                "permission_requested",
                json!({"request_id": "r", "tool_call_id": "c"}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            store
                .append_event(&event(n as u64 + 1, kind, payload), "test")
                .unwrap();
        }
        store.release("s", &owner()).unwrap();
    }
    let host = host_of(Arc::new(SessionStore::open(&path).unwrap()));
    host.load_session("s", None).await.unwrap();
    let session = host.session("s").unwrap();
    let resumed = session.resume_state().unwrap();
    assert_eq!(resumed.mode, Mode::Ask);
    assert_eq!(resumed.title, Some(("Mine".into(), TitleSource::User)));
    assert_eq!((resumed.turn, resumed.permissions.len()), (None, 0));
    let mut events = session.events(Some(3));
    let mut kinds = Vec::new();
    while kinds.last().is_none_or(|kind| kind != "turn_end") {
        let event = events.next().await.unwrap();
        assert!(event.sequence > 3 && event.sequence <= resumed.last_sequence);
        kinds.push(event.kind);
    }
    assert_eq!(kinds[..2], ["permission_resolved", "tool_end"]);
}
