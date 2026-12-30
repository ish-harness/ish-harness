use super::super::store::{SessionOwner, SessionState};
use super::super::tests::{
    asking, call, host_with, response, text, FixedTool, ScriptModel, TestFactory,
};
use super::*;
use crate::session::{NoJobs, SessionHostConfig, SessionOptions};
use ish_data_plane::events::{Mode, UiErrorCode};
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
    let last = store.events_before("s", None, 3, &[]).unwrap();
    assert_eq!(sequences(&last), [5, 6, 7]);
    assert_eq!(last.next_before, Some(5));
    let middle = store.events_before("s", last.next_before, 3, &[]).unwrap();
    assert_eq!(sequences(&middle), [2, 3, 4]);
    let first = store
        .events_before("s", middle.next_before, 3, &[])
        .unwrap();
    assert_eq!(sequences(&first), [1]);
    assert_eq!(first.next_before, None);
    // a page that ends at the first event has nothing older either
    let whole = store.events_before("s", Some(4), 3, &[]).unwrap();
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
        let page = store.events_before("s", before, 50, &[]).unwrap();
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
        let page = store.events_before("s", Some(before), 10, &[]).unwrap();
        assert_eq!(page, EventPage::default());
    }
    for before in [5, 100, u64::MAX] {
        let page = store.events_before("s", Some(before), 2, &[]).unwrap();
        assert_eq!(sequences(&page), [3, 4], "before {before}");
    }
    assert_eq!(
        store.events_before("none", None, 10, &[]).unwrap(),
        EventPage::default()
    );
}

#[test]
fn a_page_holds_at_least_one_event_and_at_most_a_page_of_the_store() {
    let store = numbered(STORED_PAGE + 5);
    assert_eq!(
        store.events_before("s", None, 0, &[]).unwrap().events.len(),
        1
    );
    let page = store.events_before("s", None, usize::MAX, &[]).unwrap();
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
        let page = store.events_before("s", before, 100, &[]).unwrap();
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
    session.emit_made_up("compaction", json!({"summary": "so far"}));
    session.prompt(text("b")).await.unwrap().finish().await;
    let forward = host.stored_events(session.id(), 0).unwrap();
    assert!(forward.iter().any(|e| e.kind == "compaction"));
    for limit in 1..=forward.len() + 1 {
        let mut backward: Vec<CoreEvent> = Vec::new();
        let mut before = Some(forward.last().unwrap().sequence + 1);
        while before.is_some() {
            let ask = HistoryRequest {
                before,
                limit: Some(limit as u64),
            };
            let page = host.history(session.id(), ask).unwrap();
            session.emit_made_up("plan", json!({"entries": []}));
            before = page.first_sequence.filter(|_| page.has_more);
            backward.splice(0..0, page.events);
        }
        assert_eq!(backward, forward, "pages of {limit}");
    }
    let end = host
        .store()
        .events_before(session.id(), None, 1, &[])
        .unwrap();
    assert_eq!(sequences(&end), [session.last_sequence()]);
}

#[tokio::test]
async fn an_unknown_session_is_not_found() {
    let host = host_of(numbered(1));
    let ask = HistoryRequest::default();
    let error = host.history("nope", ask).unwrap_err();
    assert_eq!(error.code.as_str(), "session_not_found");
    // a session that is stored and not live is read
    assert_eq!(host.history("s", ask).unwrap().events.len(), 1);
}

#[tokio::test]
async fn the_operation_gives_pages_from_the_end_to_the_first_event() {
    let host = host_of(numbered(5));
    let page = |before, limit| {
        let page = host.history("s", HistoryRequest { before, limit }).unwrap();
        let events: Vec<u64> = page.events.iter().map(|event| event.sequence).collect();
        (events, page.first_sequence, page.has_more)
    };
    assert_eq!(page(None, Some(2)), (vec![4, 5], Some(4), true));
    assert_eq!(page(Some(4), Some(3)), (vec![1, 2, 3], Some(1), false));
    assert_eq!(page(Some(1), None), (vec![], None, false));
    assert_eq!(page(None, Some(u64::MAX)).0.len(), 5);
    for (before, limit) in [(None, Some(0)), (Some(0), None)] {
        let error = host.history("s", HistoryRequest { before, limit });
        assert_eq!(error.unwrap_err().code, UiErrorCode::InvalidArgument);
    }
    let long = host_of(numbered(300));
    let page = |limit| {
        let before = None;
        let page = long.history("s", HistoryRequest { before, limit });
        page.unwrap().events.len()
    };
    assert_eq!((page(None), page(Some(250))), (200, 250));
}

/// The pages, whatever their size, leave out what a retry in a later page superseded and what a restore
/// hides, also where a page ends in it: together they are the history of the session.
#[tokio::test]
async fn pages_leave_out_chunks_a_later_retry_superseded_and_what_a_restore_hides() {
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
    let hidden = events.len() as u64 + 1;
    events.extend((0..14).map(|n| ("plan", json!({"hidden": n}))));
    events.extend((0..7).map(|n| ("plan", json!({ "n": n }))));
    let store = stored(&events);
    let state = SessionState {
        undone: vec![(hidden, hidden + 13)],
        ..Default::default()
    };
    store.save_state("s", &state, "test").unwrap();
    let host = host_of(store);
    let view = host.stored_history("s").unwrap();
    let left_out = |e: &CoreEvent| e.payload["text"] == "wrong" || e.payload["hidden"].is_u64();
    assert!(
        view.len() == 14 && !view.iter().any(left_out),
        "{}",
        view.len()
    );
    for limit in [1, 7, 1_000] {
        let (mut pages, mut before) = (Vec::new(), None);
        loop {
            let limit = Some(limit);
            let page = host.history("s", HistoryRequest { before, limit });
            let page = page.unwrap();
            assert_eq!(page.first_sequence, page.events.first().map(|e| e.sequence));
            // a client goes on from the first event of a page
            assert!(page.first_sequence.is_some() || !page.has_more);
            before = page.first_sequence;
            pages.splice(0..0, page.events);
            if !page.has_more {
                break;
            }
        }
        assert_eq!(pages, view, "pages of {limit}");
    }
}

/// `session.info` tells a client that comes back without a replay what it needs.
#[tokio::test]
async fn a_running_turn_is_told_with_its_pending_permission_and_then_without() {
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
        settings: asking(),
        ..Default::default()
    };
    let session = host.start_session(options).await.unwrap();
    let info = || host.info(session.id()).unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    for tool_call in ["c1", "c2"] {
        let request = loop {
            let event = turn.next().await.unwrap();
            if event.kind == "permission_requested" {
                break event.payload["request_id"].as_str().unwrap().to_string();
            }
        };
        // the first request, answered by now, is not told again
        let told = info();
        assert!(told.turn_running);
        assert_eq!(told.pending.permissions.len(), 1);
        let pending = json!(told.pending.permissions[0]);
        assert_eq!(pending["tool_call_id"], tool_call);
        assert_eq!(pending["request_id"], json!(request));
        session.answer_permission(&request, "allow_once").unwrap();
        assert!(info().pending.permissions.is_empty());
    }
    turn.finish().await;
    assert!(!info().turn_running && info().pending.permissions.is_empty());
    assert_eq!(info().last_sequence, session.last_sequence());
}

/// After the process died in a turn, a load ends that turn: the client is told of no turn and no
/// request, and reads only what came after the last event it has.
#[tokio::test]
async fn a_session_is_told_as_it_was_after_a_restart_without_a_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let state = SessionState {
        mode: "ask".into(),
        title: Some("Mine".into()),
        ..Default::default()
    };
    {
        let store = SessionStore::open(&path).unwrap();
        store.create_session("s", &state).unwrap();
        store.claim("s", &owner(), |_| false).unwrap();
        let request = json!({"request_id": "r", "tool_call_id": "c"});
        for (sequence, kind, payload) in [
            (1, "turn_start", json!({"turn_id": "t", "prompt": []})),
            (2, "tool_start", json!({"id": "c", "name": "bash"})),
            (3, "permission_requested", request),
        ] {
            let event = event(sequence, kind, payload);
            store.append_event(&event, "test").unwrap();
        }
        store.release("s", &owner()).unwrap();
    }
    let host = host_of(Arc::new(SessionStore::open(&path).unwrap()));
    host.load_session("s", None).await.unwrap();
    let info = host.info("s").unwrap();
    assert_eq!(
        (info.mode, info.title.as_deref()),
        (Mode::Ask, Some("Mine"))
    );
    assert!(!info.turn_running && info.pending.permissions.is_empty());
    let mut events = host.session("s").unwrap().events(Some(3));
    let mut kinds = Vec::new();
    while kinds.last().is_none_or(|kind| kind != "turn_end") {
        let event = events.next().await.unwrap();
        assert!(event.sequence > 3 && event.sequence <= info.last_sequence);
        kinds.push(event.kind);
    }
}

/// What the session stored of its outputs is counted, in its folders and in no other.
#[tokio::test]
async fn the_size_of_the_stored_outputs_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = SessionStore::open(&path).unwrap();
    store.create_session("s", &SessionState::default()).unwrap();
    let host = host_of(Arc::new(store));
    assert_eq!(host.info("s").unwrap().outputs_bytes, 0);
    for (name, size) in [
        ("sessions.db.outputs/s/jobs/bash-1.log", 1),
        ("sessions.db.outputs/s/bash-1.out", 20),
        ("sessions.db.outputs/s/.ish-masked", 50_000),
        ("sessions.db.mcp/s/mcp-1.out", 300),
        ("sessions.db.outputs/other/bash-1.out", 4000),
    ] {
        let file = dir.path().join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "x".repeat(size)).unwrap();
    }
    assert_eq!(host.info("s").unwrap().outputs_bytes, 321);
}
