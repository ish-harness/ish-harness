use super::super::tests::{call, host_with, response, text, FixedTool, ScriptModel, TestFactory};
use super::super::{Session, SessionHost, SessionHostConfig, SessionOptions, TurnHandle};
use super::*;
use crate::models::ModelBackend;
use crate::session::store::{ClientSet, JobRecord, SessionOwner};
use crate::types::ModelResponse;
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const HOST: &str = "test";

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

    fn say(&mut self, words: &str, attempt: u64) {
        self.put("token", json!({"text": words, "attempt": attempt}));
    }

    fn call(&mut self, id: &str) {
        self.put(
            "tool_start",
            json!({"id": id, "name": "read", "arguments": {"path": id}}),
        );
    }

    fn result(&mut self, id: &str, result: Value) {
        self.put(
            "tool_end",
            json!({"id": id, "name": "read", "result": result}),
        );
    }

    fn end(&mut self, reason: &str, content: &str) {
        self.put(
            "turn_end",
            json!({"turn_id": "t", "stop_reason": reason, "result": {"content": content}}),
        );
    }

    /// What the copy before `sequence` holds.
    fn before(&self, sequence: u64) -> SessionState {
        let forked = self
            .store
            .fork("s", "copy", ForkPoint::BeforePrompt(sequence));
        assert!(matches!(forked, Ok(Forked::Made { .. })), "{forked:?}");
        self.store.load_state("copy").unwrap().unwrap()
    }
}

fn messages(history: &[Value]) -> Vec<ChatMessage> {
    history
        .iter()
        .map(|message| serde_json::from_value(message.clone()).unwrap())
        .collect()
}

/// `role: text` of each message, with the ids of its calls or of the call it answers.
fn told(history: &[Value]) -> Vec<String> {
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

// ----- the history from the log -----

#[test]
fn the_history_before_a_prompt_is_built_from_the_log_when_no_mark_tells_it() {
    let system = json!(ChatMessage::system("be brief"));
    let mut log = Log::new(&SessionState {
        history: vec![system, json!(ChatMessage::user("what a compaction left"))],
        ..Default::default()
    });
    log.prompt("one");
    log.say("let me ", 1);
    log.say("look", 1);
    // two calls at once, whose results come in the other order, and a subagent's events between
    log.call("a");
    log.call("b");
    log.put_for("token", json!({"text": "child", "attempt": 1}), Some("a"));
    log.put_for("tool_start", json!({"id": "x", "name": "read"}), Some("a"));
    log.put_for(
        "tool_end",
        json!({"id": "x", "name": "read", "result": "r"}),
        Some("a"),
    );
    log.result("b", json!("text b"));
    log.result("a", json!([{"type": "text", "text": "part a"}]));
    // a second reply that only calls, and a third without calls that was tried again
    log.call("c");
    log.result("c", json!({"n": 1}));
    log.put("usage", json!({"prompt_tokens": 1}));
    log.say("wro", 1);
    log.put("stream_retry", json!({"attempt": 2}));
    log.say("right", 2);
    log.end("end_turn", "right");
    let second = log.prompt("two");
    log.say("later", 1);
    log.end("end_turn", "later");

    let state = log.before(second);
    assert_eq!(
        told(&state.history),
        [
            "system: be brief",
            "user: one",
            "assistant: let me look +read(a) +read(b)",
            "tool: part a <a",
            "tool: text b <b",
            "assistant:  +read(c)",
            "tool: {\"n\":1} <c",
            "assistant: right",
        ]
    );
    let history = messages(&state.history);
    assert_eq!(crate::history_shape::check_tool_pairing(&history), Ok(()));
    assert_eq!(
        history[2].tool_calls.as_ref().unwrap()[0].arguments,
        json!({"path": "a"})
    );
}

#[test]
fn a_turn_that_failed_is_not_in_the_history_and_one_that_was_cancelled_is() {
    let mut log = Log::new(&SessionState::default());
    for (n, reason) in [
        "error",
        "context_overflow",
        "interrupted",
        "cancelled",
        "max_turns",
    ]
    .into_iter()
    .enumerate()
    {
        log.prompt(&format!("p{n}"));
        log.say(reason, 1);
        log.end(reason, reason);
    }
    // a model that does not stream: its reply is only in the turn's result
    log.prompt("quiet");
    log.end("end_turn", "whole");
    let last = log.prompt("last");
    assert_eq!(
        told(&log.before(last).history),
        [
            "user: p3",
            "assistant: cancelled",
            "user: p4",
            "assistant: max_turns",
            "user: quiet",
            "assistant: whole",
        ]
    );
}

#[test]
fn a_call_without_a_result_gets_one_in_the_history() {
    let mut log = Log::new(&SessionState::default());
    log.prompt("one");
    log.call("a");
    log.end("cancelled", "");
    let second = log.prompt("two");
    let history = messages(&log.before(second).history);
    assert_eq!(history.len(), 3);
    assert_eq!(crate::history_shape::check_tool_pairing(&history), Ok(()));
}

#[test]
fn a_log_longer_than_a_page_is_read_whole() {
    let mut log = Log::new(&SessionState::default());
    log.prompt("one");
    for _ in 0..FORK_PAGE + 5 {
        log.say("x", 1);
    }
    log.end("end_turn", "");
    let second = log.prompt("two");
    let state = log.before(second);
    let history = messages(&state.history);
    assert_eq!(history[1].text().len(), FORK_PAGE + 5);
    assert_eq!(log.store.last_sequence("copy").unwrap(), second - 1);
}

// ----- the marks -----

fn values(texts: &[&str]) -> Vec<Value> {
    texts
        .iter()
        .map(|text| match text.split_once(':') {
            Some((role, text)) => {
                json!({"role": role, "content": [{"type": "text", "text": text}]})
            }
            None => unreachable!(),
        })
        .collect()
}

#[test]
fn marks_follow_a_system_prompt_put_in_front_and_end_with_a_replaced_head() {
    let mut state = SessionState {
        prompts: Some(PromptMarks::default()),
        ..Default::default()
    };
    state.take_history(1, values(&["user:one", "assistant:1"]));
    assert_eq!(state.messages_before(1), Some(0));
    // the second turn puts a system prompt in front
    state.take_history(
        5,
        values(&[
            "system:s",
            "user:one",
            "assistant:1",
            "user:two",
            "assistant:2",
        ]),
    );
    assert_eq!(state.messages_before(1), Some(1));
    assert_eq!(state.messages_before(5), Some(3));
    // the turn at 9 failed and left nothing; the one at 12 did
    let mut third = state.history.clone();
    third.extend(values(&["user:three", "assistant:3"]));
    state.take_history(12, third);
    assert_eq!(state.messages_before(9), Some(5));
    assert_eq!(state.messages_before(12), Some(5));
    // a prompt running now, or whose turn failed: all there is stands before it
    assert_eq!(state.messages_before(20), Some(7));
    // a compaction inside a turn replaces the head, for that turn's prompt too
    state.take_history(20, values(&["system:s", "user:four", "user:summary"]));
    for before in [1, 5, 12, 20] {
        assert_eq!(state.messages_before(before), None, "{before}");
    }
    let mut fifth = state.history.clone();
    fifth.extend(values(&["user:five", "assistant:5"]));
    state.take_history(25, fifth);
    assert_eq!(state.messages_before(25), Some(3));
    // and so does one between two turns
    state.replace_history(30, values(&["system:s", "user:five", "user:summary"]));
    assert_eq!(state.messages_before(25), None);
    assert_eq!(state.messages_before(31), Some(3));
}

/// The state of a release that kept no marks: what came before its next prompt is known, what
/// came before earlier ones is read from the log.
#[test]
fn a_state_without_marks_gets_them_from_its_next_turn_on() {
    let mut state = SessionState {
        history: values(&["system:s", "user:one", "assistant:1"]),
        ..Default::default()
    };
    assert_eq!(state.messages_before(1), None);
    let mut history = state.history.clone();
    history.extend(values(&["user:two", "assistant:2"]));
    state.take_history(7, history);
    assert_eq!(state.messages_before(1), None);
    assert_eq!(state.messages_before(7), Some(3));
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
        },
        mcp_servers: vec![serde_json::from_value(
            json!({"name": "docs", "transport": "http", "url": "http://docs"}),
        )
        .unwrap()],
        prompts: Some(PromptMarks::default()),
        ..Default::default()
    };
    state.always.insert("bash".into(), "allow".into());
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
        tracking: None,
        control: None,
        procs: Vec::new(),
        log_path: None,
    });
    // the history names a, a names b; c is only named after the prompt
    state.context_archives = [
        (key("a"), format!("see {}", key("b"))),
        (key("b"), "old".into()),
        (key("c"), "newer".into()),
    ]
    .into();
    let head = values(&[&format!("user:kept in {}", key("a"))]);
    let mut history = head.clone();
    history.extend(values(&["user:one", &format!("assistant:{}", key("c"))]));
    state.history = head.clone();
    state.take_history(1, history);

    let mut log = Log::new(&state);
    let first = log.prompt("one");
    log.end("end_turn", "x");
    let copy = log.before(first);
    let expected = SessionState {
        jobs: Vec::new(),
        history: head,
        context_archives: [
            (key("a"), format!("see {}", key("b"))),
            (key("b"), "old".into()),
        ]
        .into(),
        prompts: Some(PromptMarks::default()),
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
            ..state
        }
    );
}

#[test]
fn a_derived_title_goes_with_the_prompt_it_came_from() {
    for (source, first_keeps) in [
        (Some(TitleSource::Prompt), false),
        (Some(TitleSource::Model), false),
        (Some(TitleSource::User), true),
        (None, true),
    ] {
        let mut log = Log::new(&SessionState {
            title: Some("T".into()),
            title_source: source,
            ..Default::default()
        });
        let first = log.prompt("one");
        log.end("end_turn", "x");
        let second = log.prompt("two");
        assert_eq!(log.before(first).title.is_some(), first_keeps, "{source:?}");
        log.store.delete("copy", HOST).unwrap();
        assert_eq!(log.before(second).title.as_deref(), Some("T"));
        // the listed title is the state's
        let listed = log.store.summary("copy").unwrap().unwrap();
        assert_eq!(listed.title.as_deref(), Some("T"));
    }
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
    let forked = log.store.fork("s", "copy", ForkPoint::BeforePrompt(second));
    assert_eq!(
        forked.unwrap(),
        Forked::Made {
            prompt: Some(text("two"))
        }
    );
    let source = log.store.all_events("s").unwrap();
    let copy = log.store.all_events("copy").unwrap();
    assert_eq!(copy.len(), 3);
    for (copied, event) in copy.iter().zip(&source) {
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
fn only_a_prompt_of_the_session_itself_can_be_forked_before() {
    let mut log = Log::new(&SessionState::default());
    log.prompt("one");
    let token = log.last + 1;
    log.say("x", 1);
    let child = log.put_for(
        "turn_start",
        json!({"turn_id": "c", "prompt": text("child")}),
        Some("a"),
    );
    log.end("end_turn", "x");
    for sequence in [0, token, child, log.last, log.last + 1, u64::MAX] {
        let forked = log
            .store
            .fork("s", "copy", ForkPoint::BeforePrompt(sequence));
        assert_eq!(forked.unwrap(), Forked::NoPrompt, "{sequence}");
        assert!(!log.store.exists("copy").unwrap());
    }
    for point in [ForkPoint::Whole, ForkPoint::BeforePrompt(1)] {
        assert_eq!(
            log.store.fork("nope", "copy", point).unwrap(),
            Forked::NoSession
        );
    }
}

#[test]
fn a_copy_that_fails_half_way_leaves_nothing() {
    let mut log = Log::new(&SessionState::default());
    log.prompt("one");
    log.say("x", 1);
    log.end("end_turn", "x");
    let second = log.prompt("two");
    log.store.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON ui_events WHEN NEW.session_id='copy' AND NEW.sequence=3 \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    let point = ForkPoint::BeforePrompt(second);
    assert!(log.store.fork("s", "copy", point).is_err());
    assert!(!log.store.exists("copy").unwrap());
    assert!(log.store.all_events("copy").unwrap().is_empty());
    log.store.execute_batch("DROP TRIGGER refuse");
    assert!(matches!(
        log.store.fork("s", "copy", point),
        Ok(Forked::Made { .. })
    ));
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

/// A copy before each prompt of a session, after a restart, holds what the model was sent with
/// that prompt, and takes its next turn from there.
#[tokio::test]
async fn a_copy_goes_on_from_where_the_prompt_was_sent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let model = ScriptModel::new(vec![
        response(Some("first"), vec![]),
        response(None, vec![call("c1", "read", json!({"path": "a"}))]),
        response(Some("second"), vec![]),
        response(Some("third"), vec![]),
    ]);
    let host = host_at(&path, model.clone());
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    let mut prompts = Vec::new();
    for prompt in ["one", "two", "three"] {
        prompts.push(turn(&session, prompt).await);
    }
    // the requests that opened the three turns, without the prompt each ended with
    let sent: Vec<Vec<Value>> = [0, 1, 3]
        .map(|n| {
            let mut sent: Vec<Value> = serde_json::from_str(&model.seen.lock()[n].history).unwrap();
            sent.pop();
            sent
        })
        .into();
    host.close_session(&id).await.unwrap();
    drop((session, host));

    let model = ScriptModel::new(vec![]);
    let host = host_at(&path, model.clone());
    for (n, (at, sent)) in prompts.iter().zip(&sent).enumerate() {
        let (copy, prompt) = host
            .fork_session_at(&id, ForkPoint::BeforePrompt(*at))
            .await
            .unwrap();
        assert_eq!(prompt.unwrap(), text(["one", "two", "three"][n]));
        let loaded = host.load_session(&copy, None).await.unwrap().session;
        assert_eq!(loaded.last_sequence(), at - 1);
        assert_eq!(turn(&loaded, "another way").await, *at);
        let seen = model.seen.lock().last().unwrap().history.clone();
        let mut seen: Vec<Value> = serde_json::from_str(&seen).unwrap();
        assert_eq!(seen.pop().unwrap()["content"][0]["text"], "another way");
        let system = vec![json!(ChatMessage::system("test agent"))];
        // the first request's system prompt is the run's own
        assert_eq!(&seen, if sent.is_empty() { &system } else { sent });
        // and the copy can be forked in turn, before the prompt it was just sent
        let again = host
            .fork_session_at(&copy, ForkPoint::BeforePrompt(*at))
            .await;
        assert_eq!(again.unwrap().1.unwrap(), text("another way"));
        host.close_session(&copy).await.unwrap();
    }
    let stored = host.store().load_state(&id).unwrap().unwrap();
    assert_eq!(messages(&stored.history).len(), 9);
}

/// The log tells the same history as the marks do.
#[tokio::test]
async fn the_history_from_the_log_is_the_one_the_marks_give() {
    let (host, _) = host_with(TestFactory::new(
        ScriptModel::new(vec![
            response(
                Some("both"),
                vec![
                    call("c1", "read", json!({"path": "a"})),
                    call("c2", "read", json!({"path": "b"})),
                ],
            ),
            response(None, vec![call("c3", "read", json!({"path": "c"}))]),
            response(Some("read"), vec![]),
        ]),
        vec![FixedTool::new("read", true, "contents")],
    ));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    turn(&session, "one").await;
    let second = turn(&session, "two").await;
    let point = ForkPoint::BeforePrompt(second);
    let store = host.store();
    store.fork(session.id(), "marks", point).unwrap();
    let mut state = store.load_state(session.id()).unwrap().unwrap();
    assert!(state.messages_before(second).is_some());
    state.prompts = None;
    store
        .save_state(
            session.id(),
            &state,
            &store.holder(session.id()).unwrap().unwrap().host,
        )
        .unwrap();
    store.fork(session.id(), "log", point).unwrap();
    let history = |id: &str| store.load_state(id).unwrap().unwrap().history;
    assert_eq!(history("log").len(), 8);
    assert_eq!(history("log"), history("marks"));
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
    let (copy, _) = host
        .fork_session_at(session.id(), ForkPoint::BeforePrompt(at))
        .await
        .unwrap();
    let state = host.store().load_state(&copy).unwrap().unwrap();
    assert_eq!(
        told(&state.history),
        ["system: test agent", "user: one", "assistant: first"]
    );
    assert!(host
        .fork_session_at(session.id(), ForkPoint::BeforePrompt(at + 1))
        .await
        .is_err());
    // a copy of the whole session ends before the turn too, and takes the next prompt there
    let whole = host.fork_session(session.id()).await.unwrap();
    assert_eq!(host.store().load_state(&whole).unwrap().unwrap(), state);
    assert_eq!(host.store().last_sequence(&whole).unwrap(), at - 1);
    let loaded = host.load_session(&whole, None).await.unwrap().session;
    assert_eq!(loaded.last_sequence(), at - 1, "nothing was interrupted");
    release.notify_one();
    running.finish().await;
}

/// Answers `done`, but fails a prompt `two` as the turn is cancelled.
#[derive(Default)]
struct FailsAsCancelled(CancellationToken);

#[async_trait::async_trait]
impl ModelBackend for FailsAsCancelled {
    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        if history.last().is_some_and(|last| last.text() == "two") {
            self.0.cancel();
            return Err("400 refused".into());
        }
        Ok(response(Some("done"), vec![]))
    }
}

/// The marks are gone, so the history is read from the log: only the state tells that a cancelled
/// turn left nothing in it.
#[tokio::test]
async fn a_cancelled_turn_that_left_nothing_is_not_in_a_history_from_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let model = Arc::new(FailsAsCancelled::default());
    let cancel = model.0.clone();
    let host = host_at(&path, model);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    turn(&session, "one").await;
    let kept = session.history();
    let cancelled = session.prompt_cancellable(text("two"), cancel).await;
    let end = cancelled.unwrap().finish().await.unwrap();
    assert_eq!(end.payload["stop_reason"], "cancelled");
    assert_eq!(session.history(), kept, "it left nothing");
    let third = turn(&session, "three").await;
    // what a compaction does
    let (last, history) = (session.last_sequence(), session.history());
    session.state.lock().replace_history(last, history);
    session.save_state();
    host.close_session(&id).await.unwrap();
    drop((session, host));

    let store = SessionStore::open(&path).unwrap();
    let point = ForkPoint::BeforePrompt(third);
    store.fork(&id, "copy", point).unwrap();
    let copy = store.load_state("copy").unwrap().unwrap();
    assert_eq!(
        told(&copy.history),
        ["system: test agent", "user: one", "assistant: done"]
    );
    // the copy knows it of the turns it has, and of no other
    let dropped = |state: &SessionState| state.prompts.clone().unwrap().dropped.len();
    assert_eq!(dropped(&copy), 1);
    store
        .fork(&id, "first", ForkPoint::BeforePrompt(1))
        .unwrap();
    assert_eq!(dropped(&store.load_state("first").unwrap().unwrap()), 0);
}

#[tokio::test]
async fn a_turns_end_and_its_history_are_stored_together_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let host = host_at(&path, ScriptModel::new(vec![]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    turn(&session, "one").await;
    let kept = session.history();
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
    let jobs = |id: &str| -> Vec<u64> {
        let events = log.store.all_events(id).unwrap();
        let jobs = events.iter().filter(|e| e.kind.contains("job"));
        jobs.map(|e| e.sequence).collect()
    };
    assert_eq!(jobs("s"), [ended, open, open + 1]);
    for (copy, point) in [
        ("whole", ForkPoint::Whole),
        ("before", ForkPoint::BeforePrompt(second)),
    ] {
        log.store.fork("s", copy, point).unwrap();
        assert_eq!(jobs(copy), [ended, open + 1], "{copy}");
    }
    assert_eq!(log.store.last_sequence("before").unwrap(), second - 1);
}

#[test]
fn a_title_goes_with_the_prompt_it_came_from_and_not_with_a_command_before_it() {
    let mut log = Log::new(&SessionState {
        title: Some("Fix it".into()),
        title_source: Some(TitleSource::Prompt),
        ..Default::default()
    });
    log.prompt("/compact");
    log.end("end_turn", "x");
    let second = log.prompt("Fix it");
    assert_eq!(log.before(second).title, None);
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
    let (copy, ()) = tokio::join!(host.fork_session(session.id()), async {
        let _ = free.send(());
    });
    copy.unwrap();
    assert!(holder.join().unwrap(), "the copy blocked the runtime");
}

// ----- the files the history names -----

/// The two output folders of a session, removed when the test ends.
struct Folders {
    id: String,
}

impl Folders {
    fn new() -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        Self { id }
    }

    fn path(&self, id: &str) -> std::path::PathBuf {
        ish_caps::LocalSandbox::new(&std::env::temp_dir().to_string_lossy())
            .with_session_output_dir(id)
            .output_dir
    }

    /// Store `text` in the folder of the outputs, or of the MCP results; its path.
    fn put(&self, mcp: bool, name: &str, text: &str) -> String {
        let id = if mcp {
            format!("mcp/{}", self.id)
        } else {
            self.id.clone()
        };
        let folder = ish_caps::LocalSandbox::new(&std::env::temp_dir().to_string_lossy())
            .with_session_output_dir(&id)
            .output_folder()
            .unwrap();
        let path = folder.join(name);
        std::fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn remove(&self) {
        ish_caps::LocalSandbox::remove_session_output_dir(&self.id).unwrap();
        ish_caps::mcp::McpOutputStore::for_session(&self.id)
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
        history: history.iter().map(|message| json!(message)).collect(),
        context_archives: [(inner, inner_text), (outer.clone(), outer_text)].into(),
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
    store.delete(&source.id, HOST).unwrap();
    source.remove();

    let state = store.load_state(&copy.id).unwrap().unwrap();
    let events = store.all_events(&copy.id).unwrap();
    let everything = format!("{}{}", json!(state), events[0].payload);
    assert!(!everything.contains(&source.id) && !everything.contains(&outer));
    let told = json!(state.history).to_string();
    let read = |path: String| std::fs::read_to_string(path).unwrap();
    assert_eq!(read(path_in(&told, "bash-1.out")), "the output");
    assert_eq!(read(path_in(&told, "mcp-1.out")), "the result");
    let raw = events[0].payload["raw_output_path"].as_str().unwrap();
    assert_eq!(read(raw.to_string()), "the output");
    // and the archives, one in the other, are read by the keys the copy names
    let archives = state.context_archives.clone().into_iter().collect();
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

pub(super) fn files_brought(store: &SessionStore) {
    if let Some(work) = MEANWHILE.take() {
        work(store);
    }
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
    let point = ForkPoint::BeforePrompt(prompts[1]);
    log.store.fork(&source.id, &before.id, point).unwrap();
    assert_eq!(has(&before), [true, false, false]);
}

/// Files are brought before the store is held; what is stored until then still goes along.
#[test]
fn what_is_new_since_the_files_were_brought_goes_along() {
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
    let texts = events.iter().map(|event| {
        let path = event.payload["raw_output_path"].as_str().unwrap();
        assert!(path.contains(&copy.id));
        std::fs::read_to_string(path).unwrap()
    });
    assert_eq!(texts.collect::<Vec<_>>(), ["first", "second"]);
}

#[test]
fn a_session_whose_delete_is_under_way_is_not_copied() {
    for reason in ["deleted", "closed"] {
        let log = Log::new(&SessionState {
            closed_reason: Some(reason.into()),
            ..Default::default()
        });
        let forked = log.store.fork("s", "copy", ForkPoint::Whole).unwrap();
        assert_eq!(forked == Forked::NoSession, reason == "deleted");
        assert_eq!(log.store.exists("copy").unwrap(), reason != "deleted");
    }
}

/// An ended job goes along with its log, wherever that is; one that runs, that ends only after
/// the chosen prompt, or whose end is not in the log yet does not.
#[tokio::test]
async fn the_output_of_an_ended_job_is_read_in_the_copy_when_the_source_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let (source, copy, early) = (Folders::new(), Folders::new(), Folders::new());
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
    log.store
        .fork(&id, &early.id, ForkPoint::BeforePrompt(second))
        .unwrap();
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
        let output = session.job_output(job, 0, None).await.unwrap();
        assert_eq!(output.text, text);
    }
    // and the copy's go with it, not those of the other copy
    host.delete_session(&copy.id).await.unwrap();
    assert!(!copy.path(&copy.id).exists());
    assert!(early.path(&early.id).join("jobs/bash-1.log").exists());
}

/// Deleting a copy leaves the logs of its source.
#[tokio::test]
async fn deleting_a_copy_leaves_the_log_of_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let (source, copy) = (Folders::new(), Folders::new());
    let outside = dir.path().join("bash-9.log");
    std::fs::write(&outside, "text").unwrap();
    let state = SessionState {
        jobs: vec![exited("j", &outside.to_string_lossy())],
        ..Default::default()
    };
    let db = dir.path().join("sessions.db");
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
    let (lost, stored) = (Folders::new(), Folders::new());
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
    panic!("it was not removed");
}
