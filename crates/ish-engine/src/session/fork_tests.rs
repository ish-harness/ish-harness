use super::super::tests::{call, host_with, response, text, FixedTool, ScriptModel, TestFactory};
use super::super::{
    ConfigOption, Session, SessionContext, SessionFactory, SessionHost, SessionHostConfig,
    SessionOptions, TurnAgent, TurnBuild, TurnHandle, UiError,
};
use super::*;
use crate::context_archive::CONTEXT_ARCHIVE_KEY_PREFIX;
use crate::models::ModelBackend;
use crate::session::store::{archive_texts, ClientSet, JobRecord, SessionOwner};
use ish_caps::output_mask::{CallOutput, Reach};
use ish_data_plane::events::{ForkedFiles, McpServerSpec, NameValue, TitleSource};
use ish_data_plane::redact::Redactor;
use serde_json::json;
use std::borrow::Borrow;
use std::sync::Arc;

const HOST: &str = "test";

/// Who the copies of the tests that call the store are made for.
pub(super) fn forker() -> SessionOwner {
    SessionOwner {
        host: "forker".into(),
        pid: 1,
        start_token: None,
    }
}

/// A store with a session `s` whose log the test writes.
struct Log {
    store: SessionStore,
    last: u64,
}

impl Log {
    fn new(state: &SessionState) -> Self {
        let store = SessionStore::open_in_memory().unwrap();
        store.create_session("s", state).unwrap();
        let owner = SessionOwner {
            host: HOST.into(),
            pid: 1,
            start_token: None,
        };
        store.claim("s", &owner, |_| false).unwrap();
        Self { store, last: 0 }
    }

    fn put(&mut self, kind: &str, payload: Value) -> u64 {
        self.put_for(kind, payload, None)
    }

    fn put_for(&mut self, kind: &str, payload: Value, parent: Option<&str>) -> u64 {
        self.last += 1;
        let event = CoreEvent {
            event_id: CoreEvent::event_id_for("s", self.last),
            session_id: "s".into(),
            sequence: self.last,
            kind: kind.into(),
            payload,
            time_ms: 1_000 + self.last as i64,
            parent_tool_call_id: parent.map(str::to_string),
            child_sequence: parent.map(|_| 1),
        };
        self.store.append_event(&event, HOST).unwrap();
        self.last
    }

    fn prompt(&mut self, words: &str) -> u64 {
        self.put("turn_start", json!({"turn_id": "t", "prompt": text(words)}))
    }

    fn end(&mut self, reason: &str, content: &str) {
        self.put(
            "turn_end",
            json!({"turn_id": "t", "stop_reason": reason, "result": {"content": content}}),
        );
    }

    /// The checkpoint of the prompt at `sequence`, before which there were `messages` messages.
    fn checkpoint(&self, sequence: u64, messages: usize) {
        checkpoint(&self.store, "s", sequence, (0, messages));
    }

    /// What the copy at the checkpoint of the prompt at `sequence` holds.
    fn before(&self, sequence: u64) -> SessionState {
        let point = format!("c{sequence}");
        let forked = self.store.fork("s", "copy", ForkPoint::Checkpoint(&point));
        assert_eq!(forked.unwrap(), Copied::Made);
        self.store.load_state("copy").unwrap().unwrap()
    }
}

/// Checkpoint `c<sequence>` of session `id`, as the turn whose prompt is at `sequence` makes it.
fn checkpoint(store: &SessionStore, id: &str, sequence: u64, (epoch, messages): (i64, usize)) {
    store.execute_batch(&format!(
        "INSERT INTO ui_checkpoints(session_id, checkpoint_id, number, source, turn_id, created_ms, before_sequence, history_epoch, history_len, undone_json, prompt_json, files_json) \
         VALUES ('{id}', 'c{sequence}', {sequence}, 'turn', 't', 1, {sequence}, {epoch}, {messages}, '[]', '[]', '{{}}')"
    ));
}

fn messages<M: Borrow<Value>>(history: &[M]) -> Vec<ChatMessage> {
    history
        .iter()
        .map(|message| serde_json::from_value(message.borrow().clone()).unwrap())
        .collect()
}

/// `role: text` of each message, with the ids of its calls or of the call it answers.
fn told<M: Borrow<Value>>(history: &[M]) -> Vec<String> {
    messages(history)
        .iter()
        .map(|m| {
            let mut line = format!("{}: {}", m.role, m.text());
            for call in m.tool_calls.iter().flatten() {
                line.push_str(&format!(" +{}({})", call.name, call.id));
            }
            if let Some(id) = &m.tool_call_id {
                line.push_str(&format!(" <{id}"));
            }
            line
        })
        .collect()
}

fn values(texts: &[&str]) -> Vec<Arc<Value>> {
    texts
        .iter()
        .map(|text| match text.split_once(':') {
            Some((role, text)) => {
                Arc::new(json!({"role": role, "content": [{"type": "text", "text": text}]}))
            }
            None => unreachable!(),
        })
        .collect()
}

// ----- what goes along -----

#[test]
fn settings_go_along_and_jobs_and_archives_nothing_names_do_not() {
    let key = |c: &str| format!("context_archive_{}", c.repeat(64));
    let mut state = SessionState {
        mode: "ask".into(),
        cwd: Some("/w".into()),
        agent: Some(json!({"model": "m"})),
        agent_name: Some("a".into()),
        title: Some("Mine".into()),
        title_source: Some(TitleSource::User),
        client_set: ClientSet {
            mcp_servers: true,
            cwd: true,
            ..Default::default()
        },
        mcp_servers: vec![serde_json::from_value(
            json!({"name": "docs", "transport": "http", "url": "http://docs"}),
        )
        .unwrap()],
        ..Default::default()
    };
    state.config.insert("effort".into(), json!("low"));
    state.config_set.insert("effort".into());
    state.jobs.push(JobRecord {
        job_id: "j1".into(),
        pid: 1,
        command: "sleep".into(),
        started_at: 0,
        start_token: None,
        state: "running".into(),
        exit_code: None,
        signal: None,
        tracking: None,
        control: None,
        procs: Vec::new(),
        log_path: None,
    });
    // the history names a, a names b; c is only named after the prompt
    state.context_archives = [
        (key("a"), format!("see {}", key("b")).into()),
        (key("b"), "old".into()),
        (key("c"), "newer".into()),
    ]
    .into();
    let head = values(&[&format!("user:kept in {}", key("a"))]);
    state.history = head.clone();
    (state.history).extend(values(&["user:one", &format!("assistant:{}", key("c"))]));
    state.context.used = Some(9);
    state.cost.known_usd = 1.5;

    let mut log = Log::new(&state);
    let first = log.prompt("one");
    log.end("end_turn", "x");
    log.checkpoint(first, 1);
    let copy = log.before(first);
    let title = Some("Mine (fork)".to_string());
    let title_source = Some(TitleSource::Auto);
    let from = |checkpoint: Option<&str>| {
        Some(ForkedFrom {
            session_id: "s".into(),
            checkpoint_id: checkpoint.map(str::to_string),
        })
    };
    // the rows of the copy are those its conversation names; the source keeps its own
    assert_eq!(log.store.archives("s"), state.context_archives);
    let expected = SessionState {
        jobs: Vec::new(),
        title: title.clone(),
        title_source,
        forked_from: from(Some("c1")),
        context: Default::default(),
        cost: Default::default(),
        history: head,
        context_archives: [
            (key("a"), format!("see {}", key("b")).into()),
            (key("b"), "old".into()),
        ]
        .into(),
        ..state.clone()
    };
    assert_eq!(copy, expected);
    // the source is as it was
    assert_eq!(log.store.load_state("s").unwrap().unwrap(), state);
    assert_eq!(log.store.last_sequence("s").unwrap(), 2);
    // a whole copy leaves only the job, which runs
    log.store.fork("s", "whole", ForkPoint::Whole).unwrap();
    assert_eq!(
        log.store.load_state("whole").unwrap().unwrap(),
        SessionState {
            jobs: Vec::new(),
            title,
            title_source,
            forked_from: from(None),
            cost: Default::default(),
            ..state
        }
    );
}

#[test]
fn a_copys_title_says_that_it_is_one_within_the_bound_of_a_title() {
    assert_eq!(fork_title("Fix it"), "Fix it (fork)");
    let longest = fork_title(&"word ".repeat(40));
    assert!(longest.chars().count() <= limits::TITLE_CHARS);
    assert!(longest.ends_with(" (fork)"), "{longest}");
    let mut log = Log::new(&SessionState::default());
    log.prompt("one");
    log.end("end_turn", "x");
    log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
    let copy = log.store.load_state("copy").unwrap().unwrap();
    assert_eq!(copy.title, None, "one without a title has none");
}

#[test]
fn the_copy_has_the_events_before_the_prompt_under_ids_of_its_own() {
    let mut log = Log::new(&SessionState {
        closed_reason: Some("closed".into()),
        ..Default::default()
    });
    log.prompt("one");
    log.put_for("token", json!({"text": "child"}), Some("c1"));
    log.end("end_turn", "x");
    let second = log.prompt("two");
    log.end("end_turn", "y");
    log.checkpoint(second, 0);
    log.before(second);
    let source = log.store.all_events("s").unwrap();
    let copy = log.store.all_events("copy").unwrap();
    assert_eq!(copy.len(), 4);
    let first = &copy[3];
    assert_eq!((first.kind.as_str(), first.sequence), ("session_forked", 4));
    assert_eq!(
        first.payload,
        json!({"from_session_id": "s", "checkpoint_id": "c4"})
    );
    assert_eq!(first.event_id, CoreEvent::event_id_for("copy", 4));
    for (copied, event) in copy.iter().zip(&source[..3]) {
        let expected = CoreEvent {
            event_id: CoreEvent::event_id_for("copy", event.sequence),
            session_id: "copy".into(),
            ..event.clone()
        };
        assert_eq!(copied.to_json(), expected.to_json());
    }
    // open again, and no host's
    let state = log.store.load_state("copy").unwrap().unwrap();
    assert_eq!(state.closed_reason, None);
    assert!(log.store.holder("copy").unwrap().is_none());
}

#[test]
fn an_unknown_checkpoint_or_session_is_not_copied() {
    let mut log = Log::new(&SessionState::default());
    log.prompt("one");
    log.end("end_turn", "x");
    log.checkpoint(1, 0);
    // that of another session
    checkpoint(&log.store, "other", 7, (0, 0));
    for (id, point, answer) in [
        ("s", ForkPoint::Checkpoint("c2"), Copied::NoCheckpoint),
        ("s", ForkPoint::Checkpoint("c7"), Copied::NoCheckpoint),
        ("nope", ForkPoint::Checkpoint("c1"), Copied::NoSession),
        ("nope", ForkPoint::Whole, Copied::NoSession),
    ] {
        assert_eq!(log.store.fork(id, "copy", point).unwrap(), answer);
        assert!(!log.store.exists("copy").unwrap());
    }
}

/// A copy made while an `/undo` runs is one from before it: what that hid already is shown.
#[test]
fn a_whole_copy_during_an_undo_hides_what_was_hidden_before_it() {
    let mut state = SessionState::default();
    let mut log = Log::new(&state);
    log.prompt("one");
    log.end("end_turn", "1");
    log.prompt("/undo");
    state.prompt_mark = Some(PromptMark {
        turn_id: "t".into(),
        epoch: 0,
        messages: 0,
        undone: Vec::new(),
    });
    state.undone = vec![(1, 2)];
    log.store.save_state("s", &state, HOST).unwrap();
    let copied = log.store.fork("s", "copy", ForkPoint::Whole);
    assert_eq!(copied.unwrap(), Copied::Made);
    let copy = log.store.load_state("copy").unwrap().unwrap();
    assert!(copy.undone.is_empty(), "{:?}", copy.undone);
}

/// The conversation of a checkpoint is that of its time, also when it was rewritten since.
#[test]
fn a_copy_at_a_checkpoint_has_the_conversation_from_before_a_compaction() {
    let mut state = SessionState {
        history: values(&["system:s", "user:one", "assistant:1"]),
        ..Default::default()
    };
    let mut log = Log::new(&state);
    log.prompt("one");
    log.end("end_turn", "1");
    let second = log.prompt("two");
    log.checkpoint(second, 3);
    (state.history).extend(values(&["user:two", "assistant:2"]));
    log.store.save_state("s", &state, HOST).unwrap();
    log.end("end_turn", "2");
    state.rewrite_history(values(&["system:s", "user:one", "user:summary"]));
    log.store.save_state("s", &state, HOST).unwrap();
    let third = log.prompt("three");
    checkpoint(&log.store, "s", third, (1, 3));
    let copy = log.before(second);
    assert_eq!(
        told(&copy.history),
        ["system: s", "user: one", "assistant: 1"]
    );
    assert_eq!(log.store.last_sequence("copy").unwrap(), second);
    log.store.delete_record("copy", HOST).unwrap();
    let point = format!("c{third}");
    let point = ForkPoint::Checkpoint(&point);
    log.store.fork("s", "later", point).unwrap();
    let copy = log.store.load_state("later").unwrap().unwrap();
    assert_eq!(copy.history, state.history);
    assert_eq!(copy.history_epoch, 0, "its rows are its own");
}

/// A log longer than what is copied at a time is copied whole.
#[test]
fn a_log_longer_than_a_page_is_copied_whole() {
    let mut log = Log::new(&SessionState::default());
    log.prompt("one");
    for _ in 0..FORK_PAGE + 5 {
        log.put("token", json!({"text": "x", "attempt": 1}));
    }
    log.end("end_turn", "");
    let second = log.prompt("two");
    log.checkpoint(second, 0);
    log.before(second);
    assert_eq!(log.store.last_sequence("copy").unwrap(), second);
    let copied = log.store.all_events("copy").unwrap();
    assert_eq!(copied.len() as u64, second);
}

#[test]
fn a_copy_that_fails_half_way_leaves_nothing() {
    let mut log = Log::new(&SessionState::default());
    log.prompt("one");
    log.put("token", json!({"text": "x"}));
    log.end("end_turn", "x");
    let second = log.prompt("two");
    log.checkpoint(second, 0);
    log.store.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON ui_events WHEN NEW.session_id='copy' AND NEW.sequence=3 \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    let point = format!("c{second}");
    let point = ForkPoint::Checkpoint(&point);
    assert!(log.store.fork("s", "copy", point).is_err());
    assert!(!log.store.exists("copy").unwrap());
    assert!(log.store.all_events("copy").unwrap().is_empty());
    log.store.execute_batch("DROP TRIGGER refuse");
    assert_eq!(log.store.fork("s", "copy", point).unwrap(), Copied::Made);
}

/// The copy has the source's checkpoints as far as it goes: copied at one of them, it is the source copied
/// there. One whose conversation the copy does not hold keeps its number and is marked so.
#[test]
fn a_copy_can_be_copied_at_its_checkpoints() {
    let mut state = SessionState {
        history: values(&["system:s", "user:old"]),
        ..Default::default()
    };
    let mut log = Log::new(&state);
    let old = log.prompt("old");
    log.checkpoint(old, 1);
    log.end("end_turn", "");
    state.rewrite_history(values(&["system:s", "user:summary"]));
    let first = log.prompt("one");
    checkpoint(&log.store, "s", first, (1, 2));
    state.history.extend(values(&["user:one", "assistant:1"]));
    log.end("end_turn", "1");
    let second = log.prompt("two");
    checkpoint(&log.store, "s", second, (1, 4));
    state.history.extend(values(&["user:two", "assistant:2"]));
    log.end("end_turn", "2");
    log.store.save_state("s", &state, HOST).unwrap();
    let points = |id: &str| -> Vec<(String, i64, String)> {
        let conn = log.store.conn.lock();
        let sql = "SELECT checkpoint_id, history_epoch, files_json FROM ui_checkpoints WHERE session_id=?1 ORDER BY number";
        let mut rows = conn.prepare(sql).unwrap();
        let rows = rows.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
        rows.unwrap().collect::<Result<_, _>>().unwrap()
    };
    let fork = |from: &str, to: &str, point: ForkPoint<'_>| {
        assert_eq!(log.store.fork(from, to, point).unwrap(), Copied::Made);
        log.store.load_state(to).unwrap().unwrap().history
    };
    let (one, two) = (format!("c{first}"), format!("c{second}"));
    let mark = |id: &str, epoch: i64| {
        (
            id.to_string(),
            epoch,
            json!({"unavailable": "forked"}).to_string(),
        )
    };
    fork("s", "whole", ForkPoint::Whole);
    let gone = mark(&format!("c{old}"), -1);
    assert_eq!(
        points("whole"),
        [gone.clone(), mark(&one, 0), mark(&two, 0)]
    );
    fork("s", "part", ForkPoint::Checkpoint(&two));
    assert_eq!(points("part"), [gone.clone(), mark(&one, 0)]);
    let at_first = fork("s", "at first", ForkPoint::Checkpoint(&one));
    assert_eq!(told(&at_first), ["system: s", "user: summary"]);
    let refused = format!("c{old}");
    let answer = log
        .store
        .fork("whole", "no", ForkPoint::Checkpoint(&refused));
    assert_eq!(answer.unwrap(), Copied::NoConversation);
    for (from, to) in [("whole", "of whole"), ("part", "of part")] {
        assert_eq!(
            fork(from, to, ForkPoint::Checkpoint(&one)),
            at_first,
            "{from}"
        );
        let last = |id: &str| log.store.last_sequence(id).unwrap();
        assert_eq!(last(to), last("at first"));
        assert_eq!(points(to), std::slice::from_ref(&gone));
    }
}

/// What a restore hides in the source is hidden in the copy: in its pages, in a search and in what the
/// model is sent; at a checkpoint it is what was hidden then.
#[tokio::test]
async fn a_copy_hides_what_a_restore_hid() {
    let mut state = SessionState {
        history: values(&["system:s", "user:needle one", "assistant:1"]),
        ..Default::default()
    };
    let mut log = Log::new(&state);
    log.prompt("needle one");
    log.end("end_turn", "1");
    let first = log.prompt("needle two");
    log.end("end_turn", "2");
    let hidden = (first, log.last);
    // the prompt that took the place of the second: its checkpoint knows of that restore, and not of the later one
    let third = log.prompt("needle three");
    checkpoint(&log.store, "s", third, (0, 3));
    let undone = format!(
        "UPDATE ui_checkpoints SET undone_json='[[{},{}]]'",
        hidden.0, hidden.1
    );
    log.store.execute_batch(&undone);
    log.end("end_turn", "3");
    let later = log.prompt("needle five");
    log.end("end_turn", "5");
    state.undone = vec![hidden, (later, log.last)];
    let last = log.prompt("needle four");
    log.end("end_turn", "4");
    state.history.extend(values(&[
        "user:needle three",
        "assistant:3",
        "user:needle four",
        "assistant:4",
    ]));
    log.store.save_state("s", &state, HOST).unwrap();
    let model = ScriptModel::new(vec![]);
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(log.store),
        factory: TestFactory::new(model.clone(), vec![]),
        jobs: Arc::new(super::super::NoJobs),
    });
    let owner = host.factory().agent_info().0;
    let sql = format!("UPDATE ui_sessions SET state_json=json_set(state_json, '$.agent_name', '{owner}'), updated_ms=updated_ms+1");
    host.store().execute_batch(&sql);
    let prompts = |id: &str| -> Vec<u64> {
        let page = host.history(id, Default::default()).unwrap();
        let prompts = page.events.iter().filter(|e| e.kind == "turn_start");
        prompts.map(|e| e.sequence).collect()
    };
    let point = format!("c{third}");
    for (point, shown, sent) in [
        (
            None,
            vec![1, third, last],
            vec!["needle one", "needle three", "needle four"],
        ),
        (Some(point.as_str()), vec![1], vec!["needle one"]),
    ] {
        let copy = host.fork("s", point).await.unwrap().session_id;
        assert_eq!(prompts(&copy), shown);
        let ask = ish_data_plane::events::SearchRequest {
            query: "needle".into(),
            ..Default::default()
        };
        let found = host.search(ask).await.unwrap().results;
        let found = found.iter().find(|result| result.session_id == copy);
        let mut found: Vec<_> = (found.unwrap().matches.iter())
            .filter_map(|found| found.sequence)
            .collect();
        found.sort_unstable();
        assert_eq!(found, shown);
        let loaded = host.load_session(&copy, None).await.unwrap().session;
        turn(&loaded, "go on").await;
        // what a later restore hides in the source are other events in the copy
        assert_eq!(prompts(&copy).len(), shown.len() + 1);
        let page = host.history(&copy, Default::default()).unwrap();
        assert!(page.events.iter().any(|e| e.kind == "session_forked"));
        let seen = model.seen.lock().last().unwrap().history.clone();
        for text in [
            "needle one",
            "needle two",
            "needle three",
            "needle four",
            "needle five",
        ] {
            assert_eq!(seen.contains(text), sent.contains(&text), "{text}: {seen}");
        }
    }
}

/// A compaction that runs has changed nothing yet, and will not end in the copy.
#[test]
fn a_whole_copy_stops_before_a_compaction_that_runs() {
    let mut log = Log::new(&SessionState::default());
    log.put("compaction_started", json!({"compaction_id": "a"}));
    log.put("compaction", json!({"compaction_id": "a"}));
    let ended = log.last;
    log.put("compaction_started", json!({"compaction_id": "b"}));
    log.put("usage", json!({}));
    log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
    let kinds: Vec<_> = (log.store.all_events("copy").unwrap().into_iter())
        .map(|event| event.kind)
        .collect();
    assert_eq!(
        kinds,
        ["compaction_started", "compaction", "session_forked"]
    );
    assert_eq!(log.store.last_sequence("copy").unwrap(), ended + 1);
}

// ----- long logs -----

/// A store in a file with a session `s` of `events` chunks of a reply, each about `bytes` long.
fn long_log(path: &std::path::Path, events: usize, bytes: usize) -> Log {
    let store = SessionStore::open(path).unwrap();
    store.create_session("s", &SessionState::default()).unwrap();
    let owner = SessionOwner {
        host: HOST.into(),
        pid: 1,
        start_token: None,
    };
    store.claim("s", &owner, |_| false).unwrap();
    let mut log = Log { store, last: 0 };
    log.prompt("needle");
    for _ in 0..events {
        log.put("token", json!({"text": "x".repeat(bytes)}));
    }
    log.end("end_turn", "answer");
    log
}

/// The rows that a session id has in the tables a copy writes.
fn rows(path: &std::path::Path, id: &str) -> i64 {
    let conn = rusqlite::Connection::open(path).unwrap();
    [
        "ui_sessions WHERE id",
        "ui_events WHERE session_id",
        "ui_history WHERE session_id",
        "ui_checkpoints WHERE session_id",
        "ui_search_docs WHERE session_id",
        "ui_search_sessions WHERE session_id",
    ]
    .into_iter()
    .map(|of| {
        let count = format!("SELECT COUNT(*) FROM {of}=?1");
        conn.query_row(&count, [id], |row| row.get::<_, i64>(0))
            .unwrap()
    })
    .sum()
}

/// Between its pieces a copy holds no lock: another process writes without waiting, also in the source,
/// and the copy ends where the source did when it began.
#[test]
fn a_long_copy_is_written_in_pieces_between_which_others_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 40, 100_000);
    let last = log.last;
    let other = rusqlite::Connection::open(&path).unwrap();
    other.busy_timeout(std::time::Duration::ZERO).unwrap();
    let written = std::rc::Rc::new(std::cell::Cell::new(Vec::new()));
    let seen = written.clone();
    BETWEEN.set(Some(Box::new(move |store, copy| {
        let tx = "BEGIN IMMEDIATE;
            INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms)
            SELECT 's', MAX(sequence) + 1, 'later' || MAX(sequence), 'usage', '{}', 1 FROM ui_events WHERE session_id='s';
            COMMIT;";
        let mut pieces = seen.take();
        // (an end: a copy that follows its source would follow these for ever)
        if pieces.len() < 8 {
            other.execute_batch(tx).expect("a second writer does not wait");
        }
        pieces.push(store.last_sequence(copy).unwrap());
        seen.set(pieces);
        Ok(())
    })));
    assert_eq!(
        log.store.fork("s", "copy", ForkPoint::Whole).unwrap(),
        Copied::Made
    );
    BETWEEN.set(None);
    let pieces = written.take();
    // a megabyte of chunks, the chunk that passes it and the short prompt
    let piece = (FORK_PIECE_BYTES / 100_000 + 2) as u64;
    let mut reached = 0;
    for sequence in pieces.iter().copied().take_while(|sequence| *sequence > 0) {
        assert!(sequence - reached <= piece, "{pieces:?}");
        reached = sequence;
    }
    assert!(pieces.len() >= 4, "{pieces:?}");
    assert!(log.store.last_sequence("s").unwrap() >= last + 4);
    assert_eq!(log.store.last_sequence("copy").unwrap(), last + 1);
    let kinds = log.store.all_events("copy").unwrap();
    assert_eq!(kinds.last().unwrap().kind, "session_forked");
    assert!(kinds.iter().all(|event| event.kind != "usage"));
}

/// A copy that stops in the middle is no session: nothing of it is listed, searched or loaded, and no
/// row of it stays. What a dead process left goes with the unfinished deletes.
#[tokio::test]
async fn a_copy_stopped_in_the_middle_leaves_nothing() {
    // stopped while the events are copied, and once all of them and the searched texts are
    for (abandoned, late) in [(false, false), (true, false), (false, true), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let log = long_log(&path, 40, 100_000);
        let mut pieces = 0;
        let stopped = path.clone();
        BETWEEN.set(Some(Box::new(move |_, copy| {
            pieces += 1;
            let stored = rows(&stopped, copy);
            let conn = rusqlite::Connection::open(&stopped).unwrap();
            let texts = "SELECT COUNT(*) FROM ui_search_docs WHERE session_id=?1";
            let texts: i64 = conn.query_row(texts, [copy], |row| row.get(0)).unwrap();
            if (!late && pieces == 2) || (late && texts > 0) {
                assert!(stored > 0);
                // another process that looks for leftovers leaves a copy that runs alone
                let other = host_at(&stopped, ScriptModel::new(Vec::new()));
                assert!(other.inner.unfinished(None).unwrap().is_empty());
                std::thread::sleep(std::time::Duration::from_millis(300));
                assert_eq!(rows(&stopped, copy), stored, "the running copy was removed");
                return Err(stop());
            }
            Ok(())
        })));
        ABANDON.set(abandoned);
        let failed = log.store.fork("s", "copy", ForkPoint::Whole);
        ABANDON.set(false);
        BETWEEN.set(None);
        assert!(failed.is_err());
        assert!(!log.store.exists("copy").unwrap());
        assert_eq!(rows(&path, "copy") > 0, abandoned);
        let host = host_at(&path, ScriptModel::new(Vec::new()));
        let listed = host.list_sessions().unwrap();
        assert!(listed.iter().all(|s| s.session_id != "copy"));
        assert!(host.load_session("copy", None).await.is_err());
        for _ in 0..200 {
            if rows(&path, "copy") == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            rows(&path, "copy"),
            0,
            "abandoned: {abandoned}, late: {late}"
        );
    }
}

/// A source deleted while it is copied gives no copy.
#[test]
fn a_source_deleted_while_it_is_copied_gives_no_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 40, 100_000);
    let mut once = false;
    BETWEEN.set(Some(Box::new(move |store, _| {
        if !std::mem::replace(&mut once, true) {
            store.delete_record("s", HOST).unwrap();
        }
        Ok(())
    })));
    let answer = log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
    BETWEEN.set(None);
    assert_eq!(answer, Copied::NoSession);
    assert_eq!(rows(&path, "copy"), 0);
}

/// Without a mark, another process takes the pieces of a copy for the leftovers of a delete. The copy
/// then fails; it does not become a session without its first events.
#[test]
fn a_copy_that_lost_rows_while_it_was_made_is_not_stored() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 40, 100_000);
    // the folder of the marks cannot be made
    let marks = dir.path().join("sessions.db.open");
    std::fs::write(&marks, "").unwrap();
    let mut pieces = 0;
    let other = path.clone();
    BETWEEN.set(Some(Box::new(move |_, copy| {
        pieces += 1;
        if pieces == 2 {
            assert!(OpenMark::take(&SessionStore::open(&other).unwrap(), copy)
                .is_ok_and(|mark| mark.is_none()));
            let finisher = SessionStore::open(&other).unwrap();
            finisher.delete_events(copy).unwrap();
        }
        Ok(())
    })));
    let answer = log.store.fork("s", "copy", ForkPoint::Whole);
    BETWEEN.set(None);
    assert!(answer.is_err(), "{answer:?}");
    assert!(!log.store.exists("copy").unwrap());
    assert_eq!(rows(&path, "copy"), 0);
}

#[test]
fn a_copy_nobody_waits_for_stops_between_two_pieces() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 40, 100_000);
    let stop = tokio_util::sync::CancellationToken::new();
    let (gone, pieces) = (stop.clone(), std::rc::Rc::new(std::cell::Cell::new(0)));
    let seen = pieces.clone();
    BETWEEN.set(Some(Box::new(move |_, _| {
        seen.set(seen.get() + 1);
        gone.cancel();
        Ok(())
    })));
    let answer = log.store.fork_until(
        "s",
        "copy",
        ForkPoint::Whole,
        &stop,
        Redactor::default(),
        &forker(),
    );
    BETWEEN.set(None);
    assert!(answer.is_err(), "{answer:?}");
    assert_eq!((pieces.get(), rows(&path, "copy")), (1, 0));
}

/// One that is given up when all of it is copied, and before its session row is written, leaves none.
#[test]
fn a_copy_given_up_after_its_last_piece_is_not_stored() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 4, 10);
    let stop = tokio_util::sync::CancellationToken::new();
    let gone = stop.clone();
    ALL_COPIED.set(Some(Box::new(move || gone.cancel())));
    let answer = log.store.fork_until(
        "s",
        "copy",
        ForkPoint::Whole,
        &stop,
        Redactor::default(),
        &forker(),
    );
    ALL_COPIED.set(None);
    assert!(answer.is_err(), "{answer:?}");
    assert_eq!(rows(&path, "copy"), 0);
}

/// Without a file lock, another process can take a copy that was just stored for leftovers: what has
/// a session keeps its events.
#[test]
fn the_events_of_a_stored_copy_are_not_removed_as_leftovers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 4, 10);
    log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
    let before = rows(&path, "copy");
    log.store.delete_events("copy").unwrap();
    assert_eq!(rows(&path, "copy"), before);
}

/// A source whose files a delete removed while the copy brought them is a source that is not there.
#[test]
fn a_source_whose_files_a_delete_took_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 1, 10);
    let folders = Folders::beside(&path);
    log.store
        .create_session(&folders.id, &SessionState::default())
        .unwrap();
    folders.put(false, "bash-1.out", "x");
    let named = folders.path(&folders.id).join("bash-1.out");
    let conn = rusqlite::Connection::open(&path).unwrap();
    let event = json!({"output": named.to_string_lossy()}).to_string();
    let insert = "INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms) VALUES (?1, 1, 'e', 'plan', ?2, 1)";
    conn.execute(insert, [folders.id.as_str(), &event]).unwrap();
    let (gone, id) = (path.clone(), folders.id.clone());
    let folder = folders.path(&folders.id);
    FILES_AHEAD.set(Some(Box::new(move || {
        // what stands there now is no folder to read from
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, "").unwrap();
        let conn = rusqlite::Connection::open(&gone).unwrap();
        conn.execute("DELETE FROM ui_sessions WHERE id=?1", [&id])
            .unwrap();
    })));
    let answer = log.store.fork(&folders.id, "copy", ForkPoint::Whole);
    FILES_AHEAD.set(None);
    // for the folders to be cleared away behind the test
    std::fs::remove_file(folders.path(&folders.id)).unwrap();
    std::fs::create_dir(folders.path(&folders.id)).unwrap();
    assert_eq!(answer.unwrap(), Copied::NoSession);
}

/// The operation that is dropped while its copy is written leaves none.
#[tokio::test]
async fn a_dropped_fork_leaves_no_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    drop(long_log(&path, 60, 200_000));
    let host = host_at(&path, ScriptModel::new(Vec::new()));
    let other = rusqlite::Connection::open(&path).unwrap();
    let count = |sql: &str| -> i64 { other.query_row(sql, [], |row| row.get(0)).unwrap() };
    let events = "SELECT COUNT(*) FROM ui_events WHERE session_id<>'s'";
    // The source is read before the first piece is written, which takes as long as the machine is slow: only a
    // copy that hangs is given up.
    let hangs = Instant::now() + Duration::from_secs(120);
    // the copy stops after its first piece until the operation is dropped
    let (held, mut is_held) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (go_on, gate) = std::sync::mpsc::channel::<()>();
    *host.store().on_fork_piece.lock() = Some(Box::new(move || {
        let _ = held.send(());
        let _ = gate.recv();
    }));
    {
        let fork = host.fork("s", None);
        tokio::pin!(fork);
        tokio::select! {
            answer = &mut fork => panic!("the copy was not held: {answer:?}"),
            piece = tokio::time::timeout_at(hangs.into(), is_held.recv()) => {
                piece.expect("the copy writes nothing");
            }
        }
        assert!(count(events) > 0);
    }
    drop(go_on);
    while count(events) > 0 {
        assert!(Instant::now() < hangs, "the rows of the dropped copy stay");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(count(events), 0);
    assert_eq!(count("SELECT COUNT(*) FROM ui_sessions"), 1);
}

/// A search while a copy is written finds the source alone.
#[test]
fn a_search_during_a_copy_does_not_find_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 40, 100_000);
    let agent = SessionState {
        agent_name: Some("a".into()),
        ..Default::default()
    };
    log.store.save_state("s", &agent, HOST).unwrap();
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let kept = seen.clone();
    BETWEEN.set(Some(Box::new(move |store, copy| {
        let conn = rusqlite::Connection::open(store.path().unwrap()).unwrap();
        let texts = "SELECT COUNT(*) FROM ui_search_docs WHERE session_id=?1";
        let texts: i64 = conn.query_row(texts, [copy], |row| row.get(0)).unwrap();
        let query = crate::session::search::SearchQuery {
            text: "needle".into(),
            ..Default::default()
        };
        let page = store.search("a", &query, &str::to_string).unwrap().unwrap();
        let found: Vec<String> = page.hits.into_iter().map(|hit| hit.session_id).collect();
        kept.borrow_mut().push((texts, found));
        Ok(())
    })));
    let made = log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
    BETWEEN.set(None);
    assert_eq!(made, Copied::Made);
    let seen = seen.take();
    assert!(seen.iter().any(|(texts, _)| *texts > 0), "{seen:?}");
    assert!(seen.iter().all(|(_, found)| found == &["s"]), "{seen:?}");
}

/// A source indexed anew while its texts were copied leaves the copy to be indexed from its own log.
#[test]
fn a_copy_of_a_source_whose_index_changed_is_indexed_from_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 40, 100_000);
    let agent = SessionState {
        agent_name: Some("a".into()),
        ..Default::default()
    };
    log.store.save_state("s", &agent, HOST).unwrap();
    let gone = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = gone.clone();
    BETWEEN.set(Some(Box::new(move |store, copy| {
        let conn = rusqlite::Connection::open(store.path().unwrap()).unwrap();
        let texts = "SELECT COUNT(*) FROM ui_search_docs WHERE session_id=?1";
        if conn
            .query_row(texts, [copy], |row| row.get::<_, i64>(0))
            .unwrap()
            > 0
            && !seen.get()
        {
            // as if the source had been indexed anew between two pieces: the copy missed a text, and
            // the source has another number of them
            let missed = "DELETE FROM ui_search_docs WHERE session_id=?1 AND sequence=1";
            assert_eq!(conn.execute(missed, [copy]).unwrap(), 1);
            let other = "DELETE FROM ui_search_docs WHERE session_id='s' AND sequence=2";
            assert_eq!(conn.execute(other, []).unwrap(), 1);
            seen.set(true);
        }
        Ok(())
    })));
    let made = log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
    BETWEEN.set(None);
    assert_eq!((made, gone.get()), (Copied::Made, true));
    let query = crate::session::search::SearchQuery {
        text: "needle".into(),
        ..Default::default()
    };
    let page = log.store.search("a", &query, &str::to_string);
    let hits = page.unwrap().unwrap().hits;
    assert!(
        hits.iter()
            .any(|hit| hit.session_id == "copy" && hit.sequence == Some(1)),
        "{:?}",
        hits.iter()
            .map(|hit| (&hit.session_id, hit.sequence))
            .collect::<Vec<_>>()
    );
}

/// A source that is only the row of a delete that was not finished is no session to copy.
#[test]
fn what_is_left_of_a_deleted_session_is_not_copied() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 1, 10);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let stub = "UPDATE ui_sessions SET closed_reason='deleted', state_json='{\"closed_reason\":\"deleted\"}' WHERE id='s'";
    assert_eq!(conn.execute(stub, []).unwrap(), 1);
    let answer = log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
    assert_eq!(answer, Copied::NoSession);
    assert_eq!(rows(&path, "copy"), 0);
}

/// What compacts and takes back the source's conversation while it is copied is not the copy's.
#[test]
fn a_compaction_and_a_restore_between_two_pieces_stay_the_sources() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let log = long_log(&path, 40, 100_000);
    let last = log.last;
    let done = std::rc::Rc::new(std::cell::Cell::new(false));
    let once = done.clone();
    BETWEEN.set(Some(Box::new(move |store, _| {
        if !once.replace(true) {
            let conn = rusqlite::Connection::open(store.path().unwrap()).unwrap();
            let next = "INSERT INTO ui_events(session_id, sequence, event_id, kind, payload_json, time_ms)
                SELECT 's', MAX(sequence) + 1, 'compacted', 'compaction', '{}', 1 FROM ui_events WHERE session_id='s'";
            conn.execute(next, []).unwrap();
            let restored = "UPDATE ui_sessions SET state_json=json_set(state_json, '$.history_epoch', 1, '$.undone', json('[[0,2]]')) WHERE id='s'";
            assert_eq!(conn.execute(restored, []).unwrap(), 1);
        }
        Ok(())
    })));
    let made = log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
    BETWEEN.set(None);
    assert_eq!((made, done.get()), (Copied::Made, true));
    let copy = log.store.load_state("copy").unwrap().unwrap();
    assert_eq!((copy.history_epoch, copy.undone.len()), (0, 0));
    let events = log.store.all_events("copy").unwrap();
    assert_eq!(events.len() as u64, last + 1);
    assert!(events.iter().all(|event| event.kind != "compaction"));
}

// ----- sessions -----

fn host_at(path: &std::path::Path, model: Arc<dyn ModelBackend>) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(path).unwrap()),
        factory: TestFactory::new(model, vec![FixedTool::new("read", true, "contents")]),
        jobs: Arc::new(super::super::NoJobs),
    })
}

/// Run a turn; the sequence of its prompt.
async fn turn(session: &Arc<Session>, prompt: &str) -> u64 {
    let mut handle: TurnHandle = session.prompt(text(prompt)).await.unwrap();
    let start = handle.next().await.unwrap();
    assert_eq!(start.kind, "turn_start");
    handle.finish().await.unwrap();
    start.sequence
}

/// A copy, after a restart of both, holds what the model was sent with the next prompt of the
/// source, and takes its own turns from there.
#[tokio::test]
async fn a_copy_goes_on_from_where_the_source_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "read", json!({"path": "a"}))]),
        response(Some("first"), vec![]),
        response(Some("second"), vec![]),
    ]);
    let host = host_at(&path, model.clone());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    turn(&session, "one").await;
    let copy = host.fork(&id, None).await.unwrap();
    assert_eq!(copy.title.as_deref(), Some("one (fork)"));
    assert_eq!(copy.files, ForkedFiles::Unchanged);
    turn(&session, "two").await;
    let sent = |model: &ScriptModel| {
        let seen = model.seen.lock().last().unwrap().history.clone();
        let mut sent: Vec<Value> = serde_json::from_str(&seen).unwrap();
        (sent.pop().unwrap()["content"][0]["text"].clone(), sent)
    };
    let (_, before) = sent(&model);
    host.close_session(&id).await.unwrap();
    drop((session, host));

    let model = ScriptModel::new(vec![]);
    let host = host_at(&path, model.clone());
    let loaded = host.load_session(&copy.session_id, None).await.unwrap();
    let last = loaded.session.last_sequence();
    assert_eq!(turn(&loaded.session, "another way").await, last + 1);
    assert_eq!(sent(&model), (json!("another way"), before));
    let stored = host.store().load_state(&id).unwrap().unwrap();
    assert_eq!(messages(&stored.history).len(), 7);
    // and it can be copied in turn
    let again = host.fork(&copy.session_id, None).await.unwrap();
    let state = host.store().load_state(&again.session_id).unwrap().unwrap();
    assert_eq!(json!(state.history), json!(loaded.session.history()));
    let refused = host.fork(&id, Some("nope")).await.unwrap_err();
    assert_eq!(refused.code.as_str(), "item_not_found");
    assert_eq!(refused.details["kind"], "checkpoint");
    let refused = host.fork("nope", None).await.unwrap_err();
    assert_eq!(refused.code.as_str(), "session_not_found");
}

#[tokio::test]
async fn a_session_with_a_turn_running_can_be_forked_before_it() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (host, _) = host_with(TestFactory::new(
        ScriptModel::new(vec![
            response(Some("first"), vec![]),
            response(None, vec![call("c1", "bash", json!({}))]),
        ]),
        vec![Arc::new(super::super::tests::WaitTool {
            started: started.clone(),
            release: release.clone(),
        })],
    ));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    turn(&session, "one").await;
    let waiting = started.notified();
    let mut running = session.prompt(text("two")).await.unwrap();
    let at = running.next().await.unwrap().sequence;
    waiting.await;
    // the copy ends before the turn, and takes the next prompt there
    let whole = host.fork(session.id(), None).await.unwrap().session_id;
    let state = host.store().load_state(&whole).unwrap().unwrap();
    assert_eq!(
        told(&state.history),
        ["system: test agent", "user: one", "assistant: first"]
    );
    let events = host.store().all_events(&whole).unwrap();
    let last = events.last().unwrap();
    assert_eq!((last.kind.as_str(), last.sequence), ("session_forked", at));
    let loaded = host.load_session(&whole, None).await.unwrap().session;
    assert_eq!(loaded.last_sequence(), at, "nothing was interrupted");
    release.notify_one();
    running.finish().await;
}

#[tokio::test]
async fn a_turns_end_and_its_history_are_stored_together_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let host = host_at(&path, ScriptModel::new(vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    turn(&session, "one").await;
    let mut kept = session.history();
    host.store().execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON ui_events WHEN NEW.kind='turn_end' \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    session.prompt(text("two")).await.unwrap().finish().await;
    session.close().await;
    host.store().execute_batch("DROP TRIGGER refuse");
    drop((session, host));

    let host = host_at(&path, ScriptModel::new(vec![]));
    let loaded = host.load_session(&id, None).await.unwrap().session;
    let end = host.store().all_events(&id).unwrap().pop().unwrap();
    assert_eq!(end.payload["stop_reason"], "interrupted");
    // the prompt was stored as its turn started
    kept.push(json!(ChatMessage::user("two")));
    assert_eq!(loaded.history(), kept);
}

#[test]
fn a_job_that_has_not_ended_in_the_copy_never_started_there() {
    let mut log = Log::new(&SessionState::default());
    log.prompt("one");
    let ended = log.put("background_job_started", json!({"job_id": "j1"}));
    let open = log.put("background_job_started", json!({"job_id": "j2"}));
    log.put("background_job_ended", json!({"job_id": "j1"}));
    log.end("end_turn", "x");
    let second = log.prompt("two");
    log.end("end_turn", "y");
    log.checkpoint(second, 0);
    let point = format!("c{second}");
    let jobs = |id: &str| -> Vec<u64> {
        let events = log.store.all_events(id).unwrap();
        let jobs = events.iter().filter(|e| e.kind.contains("job"));
        jobs.map(|e| e.sequence).collect()
    };
    assert_eq!(jobs("s"), [ended, open, open + 1]);
    for (copy, point) in [
        ("whole", ForkPoint::Whole),
        ("before", ForkPoint::Checkpoint(&point)),
    ] {
        log.store.fork("s", copy, point).unwrap();
        assert_eq!(jobs(copy), [ended, open + 1], "{copy}");
    }
    assert_eq!(log.store.last_sequence("before").unwrap(), second);
}

/// The one thread of the runtime is free while a copy waits for the store: what frees the store
/// runs on it.
#[tokio::test]
async fn a_copy_does_not_hold_up_the_runtime() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let (held_tx, held) = std::sync::mpsc::channel();
    let (free, freed) = std::sync::mpsc::channel::<()>();
    let store = host.store().clone();
    let holder = std::thread::spawn(move || {
        let mut in_time = false;
        store.with_connection_busy(|| {
            held_tx.send(()).unwrap();
            in_time = freed
                .recv_timeout(std::time::Duration::from_secs(10))
                .is_ok();
        });
        in_time
    });
    held.recv().unwrap();
    let (copy, ()) = tokio::join!(host.fork(session.id(), None), async {
        let _ = free.send(());
    });
    copy.unwrap();
    assert!(holder.join().unwrap(), "the copy blocked the runtime");
}

// ----- the files the history names -----

/// The two output folders of a session, removed when the test ends.
struct Folders {
    id: String,
    /// Where a store on disk keeps the outputs.
    root: Option<std::path::PathBuf>,
}

impl Folders {
    fn new() -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        Self { id, root: None }
    }

    /// Those of a session in the store at `db`.
    fn beside(db: &std::path::Path) -> Self {
        let root = db.with_file_name("sessions.db.outputs");
        assert!(db.ends_with("sessions.db"));
        Self {
            root: Some(root),
            id: uuid::Uuid::new_v4().to_string(),
        }
    }

    fn path(&self, id: &str) -> std::path::PathBuf {
        let sandbox = ish_caps::LocalSandbox::new(&std::env::temp_dir().to_string_lossy());
        let outputs = ish_caps::session_outputs::SessionOutputs::new(self.root.clone(), id);
        outputs.sandbox(sandbox).output_dir
    }

    /// Store `text` in the folder of the outputs, or of the MCP results; its path.
    fn put(&self, mcp: bool, name: &str, text: &str) -> String {
        let folder = match mcp {
            true => self.path(&format!("mcp/{}", self.id)),
            false => self.path(&self.id),
        };
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(name);
        std::fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn remove(&self) {
        ish_caps::session_outputs::SessionOutputs::new(self.root.clone(), &self.id)
            .remove()
            .unwrap();
        ish_caps::mcp::McpOutputStore::for_session(None, &self.id)
            .remove()
            .unwrap();
    }
}

impl Drop for Folders {
    fn drop(&mut self) {
        self.remove();
    }
}

fn archive(messages: &[ChatMessage]) -> (String, String) {
    let text = serde_json::to_string(messages).unwrap();
    let key = crate::crypto::hash_sha256(text.as_bytes());
    (format!("{CONTEXT_ARCHIVE_KEY_PREFIX}{key}"), text)
}

/// The path that ends with `name` in `text`.
fn path_in(text: &str, name: &str) -> String {
    let end = text.find(name).unwrap() + name.len();
    let start = text[..end].rfind(['"', ' ']).unwrap() + 1;
    serde_json::from_str(&format!("\"{}\"", &text[start..end])).unwrap()
}

#[test]
fn a_copy_reads_the_outputs_its_history_names_when_the_source_is_deleted() {
    let (source, copy) = (Folders::new(), Folders::new());
    let output = source.put(false, "bash-1.out", "the output");
    let result = source.put(true, "mcp-1.out", "the result");
    let (inner, inner_text) = archive(&[ChatMessage::user(format!("in {output}"))]);
    let (outer, outer_text) = archive(&[ChatMessage::user(format!("see {inner}"))]);
    let store = SessionStore::open_in_memory().unwrap();
    let history = [
        ChatMessage::user(format!("see {outer}")),
        ChatMessage::assistant(format!("both: {output} {result}")),
    ];
    let state = SessionState {
        history: history
            .iter()
            .map(|message| json!(message).into())
            .collect(),
        context_archives: [
            (inner, inner_text.into()),
            (outer.clone(), outer_text.into()),
        ]
        .into(),
        ..Default::default()
    };
    store.create_session(&source.id, &state).unwrap();
    let owner = SessionOwner {
        host: HOST.into(),
        pid: 1,
        start_token: None,
    };
    store.claim(&source.id, &owner, |_| false).unwrap();
    let event = CoreEvent {
        event_id: CoreEvent::event_id_for(&source.id, 1),
        session_id: source.id.clone(),
        sequence: 1,
        kind: "tool_end".into(),
        payload: json!({"id": "c", "raw_output_path": output}),
        time_ms: 1,
        parent_tool_call_id: None,
        child_sequence: None,
    };
    store.append_event(&event, HOST).unwrap();
    store.fork(&source.id, &copy.id, ForkPoint::Whole).unwrap();
    assert_eq!(store.archives(&source.id), state.context_archives);
    store.delete(&source.id, HOST).unwrap();
    source.remove();

    let state = store.load_state(&copy.id).unwrap().unwrap();
    assert_eq!(state.context_archives.len(), 2);
    assert_eq!(store.archives(&copy.id), state.context_archives);
    let events = store.all_events(&copy.id).unwrap();
    let everything = format!(
        "{}{}{}",
        json!(state.history),
        json!(state.context_archives),
        events[0].payload
    );
    assert!(!everything.contains(&source.id) && !everything.contains(&outer));
    let told = json!(state.history).to_string();
    let read = |path: String| std::fs::read_to_string(path).unwrap();
    assert_eq!(read(path_in(&told, "bash-1.out")), "the output");
    assert_eq!(read(path_in(&told, "mcp-1.out")), "the result");
    let raw = events[0].payload["raw_output_path"].as_str().unwrap();
    assert_eq!(read(raw.to_string()), "the output");
    // and the archives, one in the other, are read by the keys the copy names
    let archives = archive_texts(&state.context_archives).into_iter().collect();
    let mut text = told;
    for _ in 0..2 {
        let at = text.find(CONTEXT_ARCHIVE_KEY_PREFIX).unwrap();
        let key = &text[at..at + CONTEXT_ARCHIVE_KEY_PREFIX.len() + 64];
        let page =
            crate::context_archive::read_context_archive(&json!({ "archive_id": key }), &archives);
        let mut page: Value = serde_json::from_str(&page.unwrap()).unwrap();
        text = page["messages"].take().to_string();
    }
    assert_eq!(read(path_in(&text, "bash-1.out")), "the output");
}

/// The test factory, whose agents were given a secret.
struct Given(Arc<TestFactory>);

const GIVEN: &str = "correct-horse-of-the-host";

impl SessionFactory for Given {
    fn config_options(&self, context: &SessionContext) -> Vec<ConfigOption> {
        self.0.config_options(context)
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.0.build_turn(build)
    }
    fn secrets(&self) -> Vec<String> {
        vec![GIVEN.into()]
    }
}

/// Nobody may ever open the copy: its files hide at once what the host and the open source know.
#[tokio::test]
async fn the_files_of_a_copy_hide_what_the_source_knows_before_it_is_opened() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let model = ScriptModel::new(vec![response(Some("ok"), vec![])]);
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&db).unwrap()),
        jobs: Arc::new(super::super::NoJobs),
        factory: Arc::new(Given(TestFactory::new(model, vec![]))),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session
        .redactor()
        .learn(["learnt-by-the-source".to_string()]);
    let mut source = Folders::beside(&db);
    source.id = session.id().to_string();
    let named = source.put(false, "bash-1.out", "");
    turn(&session, &format!("see {named}")).await;
    // Written after the turn, whose end masks what is there.
    let text = format!("a {GIVEN} b learnt-by-the-source c\n");
    source.put(false, "bash-1.out", &text);
    let copy = host.fork(session.id(), None).await.unwrap().session_id;
    let copied = std::fs::read_to_string(source.path(&copy).join("bash-1.out")).unwrap();
    let stars = |hidden: &str| "*".repeat(hidden.len());
    let hidden = format!("a {} b {} c\n", stars(GIVEN), stars("learnt-by-the-source"));
    assert_eq!(copied, hidden);
    session.close().await;
}

/// A file a process before this one marked is read again, with what the session's agent knows, when the
/// session is opened.
#[tokio::test]
async fn a_marked_file_of_an_earlier_process_is_masked_when_its_session_is_opened() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let model = ScriptModel::new(vec![response(Some("ok"), vec![])]);
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&db).unwrap()),
        jobs: Arc::new(super::super::NoJobs),
        factory: Arc::new(Given(TestFactory::new(model, vec![]))),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let mut source = Folders::beside(&db);
    source.id = session.id().to_string();
    source.put(false, "bash-1.out", GIVEN);
    let marks = format!("s {} bash-1.out\n", GIVEN.len());
    source.put(false, ".ish-masked", &marks);
    turn(&session, "go").await;
    let masking = session.hidden_in_files.lock().1.take();
    masking.expect("masked").join().unwrap();
    let file = source.path(&source.id).join("bash-1.out");
    assert_eq!(
        std::fs::read_to_string(file).unwrap(),
        "*".repeat(GIVEN.len())
    );
    session.close().await;
}

/// The look at what was left, which a host takes as it opens the store, may mask a file of the
/// source before the copy: its mark says nothing of what only the source knows.
#[tokio::test]
async fn a_copy_hides_what_the_source_knows_in_a_file_that_was_masked_with_less() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let model = ScriptModel::new(vec![response(Some("ok"), vec![])]);
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&db).unwrap()),
        jobs: Arc::new(super::super::NoJobs),
        factory: Arc::new(Given(TestFactory::new(model, vec![]))),
    });
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session
        .redactor()
        .learn(["learnt-by-the-source".to_string()]);
    let mut source = Folders::beside(&db);
    source.id = session.id().to_string();
    let named = source.put(false, "bash-1.out", "");
    turn(&session, &format!("see {named}")).await;
    // Written after the turn, whose end masks what is there.
    let text = format!("a {GIVEN} b learnt-by-the-source c\n");
    source.put(false, "bash-1.out", &text);
    let out = source.path(&source.id).join("bash-1.out");
    let less = Redactor::new([GIVEN.to_string()]);
    CallOutput::of_out(&out)
        .unwrap()
        .mask(&less, Reach::Forms)
        .unwrap();
    let copy = host.fork(session.id(), None).await.unwrap().session_id;
    let copied = std::fs::read_to_string(source.path(&copy).join("bash-1.out")).unwrap();
    let stars = |hidden: &str| "*".repeat(hidden.len());
    let hidden = format!("a {} b {} c\n", stars(GIVEN), stars("learnt-by-the-source"));
    assert_eq!(copied, hidden);
    session.close().await;
}

/// A process that dies once its copy is stored does nothing more to it: the files are masked before,
/// whatever the marks that came along say.
#[test]
fn a_copy_is_stored_only_with_its_files_masked() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let store = SessionStore::open(&db).unwrap();
    let mut source = Folders::beside(&db);
    source.id = "source".into();
    let secret = "learnt-by-the-source";
    let named = source.put(false, "bash-1.out", secret);
    let marks = format!("s {} bash-1.out\n", secret.len());
    source.put(false, ".ish-masked", &marks);
    let state = SessionState {
        history: vec![json!(ChatMessage::user(named)).into()],
        ..SessionState::default()
    };
    store.create_session("source", &state).unwrap();
    let file = source.path("copy").join("bash-1.out");
    let seen = Arc::new(parking_lot::Mutex::new(String::new()));
    let at_commit = seen.clone();
    ALL_COPIED.set(Some(Box::new(move || {
        *at_commit.lock() = std::fs::read_to_string(file).unwrap();
    })));
    let hides = Redactor::new([secret.to_string()]);
    let copied = store.fork_until(
        "source",
        "copy",
        ForkPoint::Whole,
        &Default::default(),
        hides,
        &forker(),
    );
    assert_eq!(copied.unwrap(), Copied::Made);
    assert_eq!(*seen.lock(), "*".repeat(secret.len()));
}

/// A secret that comes with a server added to a live session is hidden in the files already there.
#[tokio::test]
async fn a_server_added_later_has_its_secrets_hidden_in_the_files_there() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let model = ScriptModel::new(vec![response(Some("ok"), vec![])]);
    let host = host_at(&db, model);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let mut source = Folders::beside(&db);
    source.id = session.id().to_string();
    turn(&session, "go").await;
    let token = "token-of-the-later-server";
    source.put(false, "bash-1.out", token);
    let server = McpServerSpec {
        name: "later".into(),
        transport: "http".into(),
        command: None,
        args: vec![],
        env: vec![],
        url: Some("http://127.0.0.1:9/mcp".into()),
        headers: vec![NameValue {
            name: "X-Key".into(),
            value: token.into(),
        }],
        timeout: None,
    };
    session.replace_mcp_servers(vec![server], None).await;
    let masking = session.hidden_in_files.lock().1.take();
    masking.expect("masked anew").join().unwrap();
    let file = source.path(&source.id).join("bash-1.out");
    assert_eq!(
        std::fs::read_to_string(file).unwrap(),
        "*".repeat(token.len())
    );
    session.close().await;
}

/// Nobody may ever open the session of a process that died: a host that opens the store hides what it knows.
#[tokio::test]
async fn the_files_a_crash_left_hide_what_the_host_knows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let store = Arc::new(SessionStore::open(&db).unwrap());
    let left = Folders::beside(&db);
    left.put(false, "bash-1.out", &format!("a {GIVEN}\n"));
    let _host = SessionHost::new(SessionHostConfig {
        store,
        jobs: Arc::new(super::super::NoJobs),
        factory: Arc::new(Given(TestFactory::new(ScriptModel::new(vec![]), vec![]))),
    });
    let file = left.path(&left.id).join("bash-1.out");
    let hidden = format!("a {}\n", "*".repeat(GIVEN.len()));
    for _ in 0..500 {
        if std::fs::read_to_string(&file).unwrap() == hidden {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("{}", std::fs::read_to_string(&file).unwrap());
}

#[test]
fn a_copy_that_fails_leaves_neither_rows_nor_folders() {
    let (source, copy) = (Folders::new(), Folders::new());
    source.put(false, "bash-1.out", "the output");
    let store = SessionStore::open_in_memory().unwrap();
    store
        .create_session(&source.id, &SessionState::default())
        .unwrap();
    // the rows are refused
    store.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON ui_sessions BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    assert!(store.fork(&source.id, &copy.id, ForkPoint::Whole).is_err());
    assert!(!copy.path(&copy.id).exists());
    store.execute_batch("DROP TRIGGER refuse");
    // the folder is refused: one is there
    copy.put(false, "mine", "mine");
    assert!(store.fork(&source.id, &copy.id, ForkPoint::Whole).is_err());
    assert!(!store.exists(&copy.id).unwrap());
    assert!(copy.path(&copy.id).join("mine").exists());
}

type Work = Box<dyn FnOnce(&SessionStore)>;

thread_local! {
    /// What a test does while a copy, its files brought, does not hold the store yet.
    static MEANWHILE: std::cell::RefCell<Option<Work>> =
        const { std::cell::RefCell::new(None) };
}

type Once = std::cell::RefCell<Option<Box<dyn FnOnce()>>>;

thread_local! {
    /// What a test does once the files of a copy are named and before they are brought.
    static FILES_AHEAD: Once = const { std::cell::RefCell::new(None) };
    /// What a test does when all of a copy is there and before its session row is written.
    static ALL_COPIED: Once = const { std::cell::RefCell::new(None) };
}

pub(super) fn files_ahead() {
    if let Some(work) = FILES_AHEAD.take() {
        work();
    }
}

pub(super) fn all_copied() {
    if let Some(work) = ALL_COPIED.take() {
        work();
    }
}

pub(super) fn files_brought(store: &SessionStore) {
    if let Some(work) = MEANWHILE.take() {
        work(store);
    }
}

/// What a test does between two pieces of a copy; an error stops the copy there.
type Between = Box<dyn FnMut(&SessionStore, &str) -> Result<(), StoreError>>;

thread_local! {
    static BETWEEN: std::cell::RefCell<Option<Between>> = const { std::cell::RefCell::new(None) };
    /// The copy that stops is left as it is, as by a process that dies.
    static ABANDON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn piece_copied(store: &SessionStore, new_id: &str) -> Result<(), StoreError> {
    let Some(mut work) = BETWEEN.take() else {
        return Ok(());
    };
    let answer = work(store, new_id);
    BETWEEN.set(Some(work));
    answer
}

pub(super) fn abandoned() -> bool {
    ABANDON.get()
}

fn stop() -> StoreError {
    std::io::Error::other("stopped here").into()
}

fn exited(job_id: &str, log: &str) -> JobRecord {
    serde_json::from_value(json!({
        "job_id": job_id, "pid": 1, "command": "serve", "started_at": 1, "state": "exited",
        "exit_code": 0, "log_path": log, "procs": [[4, 5]], "control": {"pid": 1},
    }))
    .unwrap()
}

impl Log {
    /// One for the session of `folders`.
    fn of(folders: &Folders, store: SessionStore, state: &SessionState) -> Self {
        store.create_session(&folders.id, state).unwrap();
        Self { store, last: 0 }
    }

    fn put_in(&mut self, id: &str, kind: &str, payload: Value) -> u64 {
        self.last += 1;
        put_at(&self.store, id, self.last, kind, payload);
        self.last
    }
}

fn put_at(store: &SessionStore, id: &str, sequence: u64, kind: &str, payload: Value) {
    let owner = SessionOwner {
        host: HOST.into(),
        pid: 1,
        start_token: None,
    };
    store.claim(id, &owner, |_| false).unwrap();
    let event = CoreEvent {
        event_id: CoreEvent::event_id_for(id, sequence),
        session_id: id.into(),
        sequence,
        kind: kind.into(),
        payload,
        time_ms: 1,
        parent_tool_call_id: None,
        child_sequence: None,
    };
    store.append_event(&event, HOST).unwrap();
}

/// The files of a turn that a copy does not have stay out of it: of the turn that runs, and of
/// those from the chosen prompt on.
#[test]
fn a_copy_takes_only_the_files_of_the_turns_it_has() {
    let (source, whole, before) = (Folders::new(), Folders::new(), Folders::new());
    let outputs = ["bash-1.out", "bash-2.out", "bash-3.out"].map(|n| source.put(false, n, n));
    let store = SessionStore::open_in_memory().unwrap();
    let mut log = Log::of(&source, store, &SessionState::default());
    let mut prompts = Vec::new();
    for (turn, output) in outputs.iter().enumerate() {
        let prompt = json!({"turn_id": "t", "prompt": text("go")});
        prompts.push(log.put_in(&source.id, "turn_start", prompt));
        let end = json!({"id": "c", "name": "bash", "raw_output_path": output});
        log.put_in(&source.id, "tool_end", end);
        // the third turn still runs
        if turn < 2 {
            let end =
                json!({"turn_id": "t", "stop_reason": "end_turn", "result": {"content": "x"}});
            log.put_in(&source.id, "turn_end", end);
        }
    }
    let has = |folders: &Folders| {
        let folder = folders.path(&folders.id);
        ["bash-1.out", "bash-2.out", "bash-3.out"].map(|name| folder.join(name).exists())
    };
    log.store
        .fork(&source.id, &whole.id, ForkPoint::Whole)
        .unwrap();
    assert_eq!(has(&whole), [true, true, false]);
    checkpoint(&log.store, &source.id, prompts[1], (0, 0));
    let point = format!("c{}", prompts[1]);
    let point = ForkPoint::Checkpoint(&point);
    log.store.fork(&source.id, &before.id, point).unwrap();
    assert_eq!(has(&before), [true, false, false]);
}

/// Files are brought before the store is written; what is stored after the copying began is not of the
/// copy, and neither is a file that only it names.
#[test]
fn what_the_source_stores_while_it_is_copied_stays_out() {
    let (source, copy) = (Folders::new(), Folders::new());
    let first = source.put(false, "bash-1.out", "first");
    let second = source.put(false, "bash-2.out", "second");
    let store = SessionStore::open_in_memory().unwrap();
    let mut log = Log::of(&source, store, &SessionState::default());
    log.put_in(&source.id, "tool_end", json!({"raw_output_path": first}));
    let (id, there) = (source.id.clone(), copy.path(&copy.id));
    let looked = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = looked.clone();
    MEANWHILE.set(Some(Box::new(move |store| {
        seen.set(there.join("bash-1.out").exists() && !there.join("bash-2.out").exists());
        put_at(
            store,
            &id,
            2,
            "tool_end",
            json!({"raw_output_path": second}),
        );
    })));
    log.store
        .fork(&source.id, &copy.id, ForkPoint::Whole)
        .unwrap();
    assert!(looked.get(), "the first file was not brought before");
    let events = log.store.all_events(&copy.id).unwrap();
    let kinds: Vec<_> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(kinds, ["tool_end", "session_forked"]);
    assert_eq!(log.store.last_sequence(&source.id).unwrap(), 2);
    let path = events[0].payload["raw_output_path"].as_str().unwrap();
    assert!(path.contains(&copy.id));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "first");
    assert!(!copy.path(&copy.id).join("bash-2.out").exists());
}

#[test]
fn a_session_whose_delete_is_under_way_is_not_copied() {
    for reason in ["deleted", "closed"] {
        let log = Log::new(&SessionState {
            closed_reason: Some(reason.into()),
            ..Default::default()
        });
        let forked = log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
        assert_eq!(forked == Copied::NoSession, reason == "deleted");
        assert_eq!(log.store.exists("copy").unwrap(), reason != "deleted");
    }
}

/// An ended job goes along with its log, wherever that is; one that runs, that ends only after
/// the chosen prompt, or whose end is not in the log yet does not.
#[tokio::test]
async fn the_output_of_an_ended_job_is_read_in_the_copy_when_the_source_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let [source, copy, early] = [(); 3].map(|()| Folders::beside(&db));
    let shared = dir.path().join("session-jobs");
    std::fs::create_dir(&shared).unwrap();
    let outside = shared.join("bash-9.log").to_string_lossy().into_owned();
    for (end, text) in [("", "tail"), (".1", "head "), (".pos", "5\n")] {
        std::fs::write(format!("{outside}{end}"), text).unwrap();
    }
    source.put(false, "x.out", "x");
    let folder = source.path(&source.id);
    std::fs::create_dir(folder.join("jobs")).unwrap();
    let inside = folder.join("jobs/bash-1.log");
    std::fs::write(&inside, "inside").unwrap();
    let inside = inside.to_string_lossy().into_owned();
    let running = JobRecord {
        state: "running".into(),
        ..exited("j3", &outside)
    };
    let jobs = vec![
        exited("j1", &inside),
        exited("j2", &outside),
        running,
        exited("j4", &outside),
    ];
    let state = SessionState {
        jobs,
        ..Default::default()
    };
    let mut log = Log::of(&source, SessionStore::open(&db).unwrap(), &state);
    let id = source.id.clone();
    let prompt = json!({"turn_id": "t", "prompt": text("go")});
    let end = json!({"turn_id": "t", "stop_reason": "end_turn", "result": {"content": "x"}});
    log.put_in(&id, "turn_start", prompt.clone());
    for job in ["j1", "j2", "j3", "j4"] {
        log.put_in(
            &id,
            "background_job_started",
            json!({"job_id": job, "log_path": outside}),
        );
    }
    log.put_in(&id, "background_job_ended", json!({"job_id": "j1"}));
    log.put_in(&id, "turn_end", end.clone());
    let second = log.put_in(&id, "turn_start", prompt);
    log.put_in(&id, "background_job_ended", json!({"job_id": "j2"}));
    log.put_in(&id, "turn_end", end);
    log.store.fork(&id, &copy.id, ForkPoint::Whole).unwrap();
    checkpoint(&log.store, &id, second, (0, 0));
    let point = format!("c{second}");
    let point = ForkPoint::Checkpoint(&point);
    log.store.fork(&id, &early.id, point).unwrap();
    let kept = |id: &str| -> Vec<String> {
        let state = log.store.load_state(id).unwrap().unwrap();
        for job in &state.jobs {
            assert_eq!((job.state.as_str(), job.exit_code), ("exited", Some(0)));
            assert!(job.control.is_none() && job.procs.is_empty());
        }
        state.jobs.into_iter().map(|job| job.job_id).collect()
    };
    assert_eq!(kept(&copy.id), ["j1", "j2"]);
    assert_eq!(kept(&early.id), ["j1"]);
    let whole = log.store.all_events(&copy.id).unwrap();
    assert_eq!(whole.iter().filter(|e| e.kind.contains("job")).count(), 4);
    assert!(!json!(whole.iter().map(|e| &e.payload).collect::<Vec<_>>())
        .to_string()
        .contains("session-jobs"));
    // the source goes, with its files
    log.store.delete(&id, HOST).unwrap();
    source.remove();
    std::fs::remove_dir_all(&shared).unwrap();
    drop(log);

    let host = host_at(&db, ScriptModel::new(vec![]));
    let session = host.load_session(&copy.id, None).await.unwrap().session;
    for (job, text) in [("j1", "inside"), ("j2", "head tail")] {
        let output = session.job_output(job, Default::default()).await.unwrap();
        assert_eq!(output.text, text);
    }
    // and the copy's go with it, not those of the other copy
    let deleted = host.delete_session(&copy.id).await.unwrap();
    assert_eq!(deleted, Default::default());
    assert!(!copy.path(&copy.id).exists());
    assert!(early.path(&early.id).join("jobs/bash-1.log").exists());
}

/// Deleting a copy leaves the logs of its source.
#[tokio::test]
async fn deleting_a_copy_leaves_the_log_of_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let [source, copy] = [(); 2].map(|()| Folders::beside(&db));
    let outside = dir.path().join("bash-9.log");
    std::fs::write(&outside, "text").unwrap();
    let state = SessionState {
        jobs: vec![exited("j", &outside.to_string_lossy())],
        ..Default::default()
    };
    let mut log = Log::of(&source, SessionStore::open(&db).unwrap(), &state);
    log.put_in(&source.id, "background_job_ended", json!({"job_id": "j"}));
    log.store
        .fork(&source.id, &copy.id, ForkPoint::Whole)
        .unwrap();
    drop(log);
    let host = host_at(&db, ScriptModel::new(vec![]));
    host.delete_session(&copy.id).await.unwrap();
    assert!(!copy.path(&copy.id).exists());
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "text");
}

/// What a process that died during a copy left is removed when a host opens that store.
#[tokio::test]
async fn opening_the_store_removes_what_a_dead_process_left_of_a_copy() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let [lost, stored] = [(); 2].map(|()| Folders::beside(&db));
    let store = SessionStore::open(&db).unwrap();
    store
        .create_session(&stored.id, &SessionState::default())
        .unwrap();
    let file = ish_data_plane::paths::canonicalize(&db).unwrap();
    let note = |id: &str| format!("{id}\n{}", file.display());
    let results = dir.path().join("sessions.db.mcp").join(&lost.id);
    std::fs::create_dir_all(&results).unwrap();
    std::fs::write(results.join(".ish-fork"), note(&lost.id)).unwrap();
    for folders in [&lost, &stored] {
        folders.put(false, "bash-1.out", "x");
        folders.put(false, ".ish-fork", &note(&folders.id));
    }
    drop(store);
    let _host = host_at(&db, ScriptModel::new(vec![]));
    let kept = stored.path(&stored.id);
    for _ in 0..1_000 {
        let done =
            !lost.path(&lost.id).exists() && !results.exists() && !kept.join(".ish-fork").exists();
        if done {
            assert!(kept.join("bash-1.out").exists());
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!(
        "it was not removed: {} {} {}",
        lost.path(&lost.id).exists(),
        results.exists(),
        kept.join(".ish-fork").exists()
    );
}

/// A conversation a restore can take back is the copy's too, with the archives it names.
#[test]
fn a_copy_has_the_archives_of_what_it_can_take_back() {
    let key = format!("{CONTEXT_ARCHIVE_KEY_PREFIX}{}", "a".repeat(64));
    let mut state = SessionState {
        history: values(&["system:s", &format!("user:see {key}")]),
        context_archives: [(key.clone(), "[]".into())].into(),
        ..Default::default()
    };
    let mut log = Log::new(&state);
    let first = log.prompt("one");
    log.end("end_turn", "");
    checkpoint(&log.store, "s", first + 1, (0, 2));
    log.store
        .execute_batch("UPDATE ui_checkpoints SET restore_json='{}'");
    log.put("token", json!({"text": "x", "attempt": 1}));
    state.rewrite_history(values(&["system:s"]));
    log.store.save_state("s", &state, HOST).unwrap();
    let forked = log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
    assert_eq!(forked, Copied::Made);
    let copy = log.store.load_state("copy").unwrap().unwrap();
    assert!(copy.context_archives.contains_key(&key));
    assert_eq!(copy.history_epoch, 1);
}

/// A store in memory has no open marks: while a copy is made its owner row keeps the finisher of
/// unfinished deletes, of this host or of another, away from its events and files.
#[tokio::test]
async fn a_copy_in_a_store_in_memory_is_not_taken_for_what_a_delete_left() {
    let mut log = Log::new(&SessionState::default());
    log.prompt("needle");
    log.end("end_turn", "answer");
    let store = Arc::new(log.store);
    let host = |store: &Arc<SessionStore>| {
        Arc::new(SessionHost::new(SessionHostConfig {
            store: store.clone(),
            factory: TestFactory::new(ScriptModel::new(Vec::new()), Vec::new()),
            jobs: Arc::new(super::super::NoJobs),
        }))
    };
    let (own, other) = (host(&store), host(&store));
    let looked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (finisher, seen) = (own.clone(), looked.clone());
    BETWEEN.set(Some(Box::new(move |_, _| {
        for host in [&finisher, &other] {
            assert!(host.inner.unfinished(None).unwrap().is_empty());
        }
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    })));
    let copied = store.fork_until(
        "s",
        "copy",
        ForkPoint::Whole,
        &CancellationToken::new(),
        Redactor::default(),
        &own.inner.owner,
    );
    BETWEEN.set(None);
    assert_eq!(copied.unwrap(), Copied::Made);
    assert!(looked.load(std::sync::atomic::Ordering::SeqCst) > 0);
    assert_eq!(store.holder("copy").unwrap(), None);
}
