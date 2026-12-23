use super::super::tests::{call, host_with, response, text, FixedTool, ScriptModel, TestFactory};
use super::super::*;
use crate::models::ModelBackend;
use crate::types::{ChatMessage, ModelResponse};
use ish_data_plane::events::{ConfigOption, CoreEvent, SessionOptions};
use serde_json::Value;
use std::time::Duration;

const SUMMARY: &str = "Goal: port the parser. Done: the lexer in lexer.rs.";

fn long(word: &str) -> String {
    format!("{word} ").repeat(1_500)
}

/// Two turns: one that reads a file, one that answers at length.
fn script(then: Vec<ModelResponse>) -> Vec<ModelResponse> {
    let mut script = vec![
        response(None, vec![call("c1", "read", json!({"path": "a.txt"}))]),
        response(Some(&long("alpha")), vec![]),
        response(Some(&long("beta")), vec![]),
    ];
    // what a provider would count for the last request
    script[2].prompt_tokens = 4_000;
    script.extend(then);
    script
}

async fn drain(mut turn: TurnHandle) {
    while turn.next().await.is_some() {}
}

async fn two_turns(host: &SessionHost) -> Arc<Session> {
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    drain(session.prompt(text("Port the parser")).await.unwrap()).await;
    drain(session.prompt(text("Now the second step")).await.unwrap()).await;
    session
}

fn factory(model: &Arc<ScriptModel>) -> Arc<TestFactory> {
    TestFactory::new(
        model.clone(),
        vec![FixedTool::new("read", true, "contents")],
    )
}

fn events(host: &SessionHost, id: &str) -> Vec<CoreEvent> {
    host.inner.store.events_after(id, 0, 1_000).unwrap()
}

#[tokio::test]
async fn a_compaction_on_request_summarises_with_the_model_and_the_next_turn_goes_on_from_it() {
    let model = ScriptModel::new(script(vec![response(Some(SUMMARY), vec![])]));
    let (host, _) = host_with(factory(&model));
    let session = two_turns(&host).await;
    let before = session.history().len();
    let last = session.last_sequence();
    let report = session
        .compact(Some("  Keep every file name.  ".into()))
        .await
        .unwrap();
    assert!(report.compacted);
    assert_eq!((report.messages_before, report.summary_calls), (before, 1));
    assert_eq!(report.messages_after, report.history.len());
    assert!(report.messages_after < before, "{report:?}");
    assert!(
        report.context_used < report.context_used_before,
        "{report:?}"
    );
    assert_eq!(
        report.context_used_before, 4_005,
        "what the provider counted"
    );
    // or a next turn that streams no usage would have none in the log
    assert!(!session.usage_streamed.load(Ordering::SeqCst));
    assert!(report.summary.as_deref().unwrap().contains(SUMMARY));
    assert_eq!((report.prompt_tokens, report.completion_tokens), (10, 5));
    // the summary call carried the conversation, its tools and the user's wishes
    let seen = model.seen.lock().last().cloned().unwrap();
    assert!(seen.history.contains("alpha") && seen.history.contains("Keep every file name."));
    assert_eq!(seen.tools, ["read"]);
    // the log has what it used, then what it did
    let log = events(&host, session.id());
    let new: Vec<&CoreEvent> = log.iter().filter(|e| e.sequence > last).collect();
    let kinds: Vec<&str> = new.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["usage", "compaction"]);
    assert_eq!(new[1].payload["summary_calls"], 1);
    // stored: a later process goes on from the summary, with the archive at hand
    let id = session.id().to_string();
    session.close().await;
    drop(session);
    let loaded = host.load_session(&id, None).await.unwrap().session;
    assert_eq!(loaded.history().len(), report.messages_after);
    drain(loaded.prompt(text("Go on")).await.unwrap()).await;
    let seen = model.seen.lock().last().cloned().unwrap();
    assert!(seen.history.contains(SUMMARY) && seen.history.contains("Go on"));
    assert!(
        seen.history.contains("Now the second step"),
        "the last prompt stays word for word"
    );
    assert!(!seen.history.contains("contents"), "{}", seen.history);
    assert!(
        seen.tools.iter().any(|tool| tool != "read"),
        "the archive reader is offered: {:?}",
        seen.tools
    );
    // the turn after it reports its usage once
    let ends = events(&host, &id);
    let usage = ends.iter().rev().take_while(|e| e.kind != "turn_start");
    assert_eq!(usage.filter(|e| e.kind == "usage").count(), 1);
}

#[tokio::test]
async fn a_failed_summary_leaves_the_conversation_as_it_was() {
    // no reply at all, and a reply that calls a tool instead
    let tool = response(None, vec![call("c9", "read", json!({"path": "b"}))]);
    for reply in [vec![response(Some(""), vec![]); 4], vec![tool; 4]] {
        let model = ScriptModel::new(script(reply));
        let (host, _) = host_with(factory(&model));
        let session = two_turns(&host).await;
        let before = session.history();
        let error = session.compact(None).await.unwrap_err();
        assert_eq!(error.code, UiErrorCode::ModelFailure, "{error:?}");
        assert_eq!(session.history(), before);
        let log = events(&host, session.id());
        assert!(!log.iter().any(|e| e.kind == "compaction"));
        assert_eq!(log.last().unwrap().kind, "usage", "what it cost is logged");
        // and the session is free
        drain(session.prompt(text("Go on")).await.unwrap()).await;
    }
}

#[tokio::test]
async fn a_short_conversation_is_not_compacted_and_costs_nothing() {
    let model = ScriptModel::new(vec![response(Some("Hi."), vec![])]);
    let (host, _) = host_with(factory(&model));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let report = session.compact(None).await.unwrap();
    assert!(!report.compacted && report.messages_before == 0);
    drain(session.prompt(text("Hello")).await.unwrap()).await;
    let (before, last) = (session.history(), session.last_sequence());
    let requests = model.seen.lock().len();
    let report = session.compact(Some("Be brief".into())).await.unwrap();
    assert!(!report.compacted);
    assert_eq!(report.messages_after, report.messages_before);
    assert_eq!(model.seen.lock().len(), requests, "no model was called");
    assert_eq!((session.history(), session.last_sequence()), (before, last));
}

#[tokio::test]
async fn a_compaction_can_follow_a_compaction() {
    let model = ScriptModel::new(script(vec![
        response(Some(SUMMARY), vec![]),
        response(Some(&long("gamma")), vec![]),
        response(Some("Second summary, with the first."), vec![]),
    ]));
    let (host, _) = host_with(factory(&model));
    let session = two_turns(&host).await;
    session.compact(None).await.unwrap();
    // right after one there is nothing new to summarise
    let again = session.compact(None).await.unwrap();
    assert!(!again.compacted, "{again:?}");
    drain(session.prompt(text("Go on")).await.unwrap()).await;
    let second = session.compact(None).await.unwrap();
    assert!(second.compacted);
    let seen = model.seen.lock().last().cloned().unwrap();
    assert!(seen.history.contains(SUMMARY), "it builds on the first");
    let history = json!(session.history()).to_string();
    assert!(history.contains("Second summary") && !history.contains("gamma gamma"));
}

/// A model whose answers wait until they are let go, after `free` answers.
struct SlowModel {
    script: Arc<ScriptModel>,
    free: usize,
    asked: tokio::sync::Notify,
    go: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl ModelBackend for SlowModel {
    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.generate_with_tools(history, &[]).await
    }
    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
    ) -> Result<ModelResponse, String> {
        if self.script.seen.lock().len() >= self.free {
            self.asked.notify_one();
            self.go.notified().await;
        }
        self.script.generate_with_tools(history, tools).await
    }
}

struct SlowFactory(Arc<SlowModel>, Arc<TestFactory>);

impl SessionFactory for SlowFactory {
    fn config_options(&self) -> Vec<ConfigOption> {
        self.1.config_options()
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let mut agent = self.1.build_turn(build)?;
        agent.model = self.0.clone();
        Ok(agent)
    }
}

/// A host whose model answers two turns at once and waits with what comes after them.
fn slow() -> (Arc<SlowModel>, SessionHost) {
    let script = ScriptModel::new(script(vec![response(Some(SUMMARY), vec![])]));
    let model = Arc::new(SlowModel {
        script: script.clone(),
        free: 3,
        asked: tokio::sync::Notify::new(),
        go: tokio::sync::Notify::new(),
    });
    let host = host_with(Arc::new(SlowFactory(model.clone(), factory(&script)))).0;
    (model, host)
}

#[tokio::test]
async fn a_turn_and_a_compaction_exclude_each_other() {
    let (model, host) = slow();
    let session = two_turns(&host).await;
    let turn = session.prompt(text("A long one")).await.unwrap();
    model.asked.notified().await;
    let error = session.compact(None).await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::InvalidRequest);
    model.go.notify_one();
    drain(turn).await;
    let compacting = {
        let session = session.clone();
        tokio::spawn(async move { session.compact(None).await })
    };
    model.asked.notified().await;
    let refused = session.prompt(text("Meanwhile")).await.err().unwrap();
    assert_eq!(refused.code, UiErrorCode::InvalidRequest);
    assert!(session.compact(None).await.is_err());
    model.go.notify_one();
    assert!(compacting.await.unwrap().unwrap().compacted);
}

#[tokio::test]
async fn a_cancel_or_a_close_ends_a_compaction_and_changes_nothing() {
    for close in [false, true] {
        let (model, host) = slow();
        let session = two_turns(&host).await;
        let (before, id) = (session.history(), session.id().to_string());
        let compacting = {
            let session = session.clone();
            tokio::spawn(async move { session.compact(None).await })
        };
        model.asked.notified().await;
        if close {
            tokio::time::timeout(Duration::from_secs(20), session.close())
                .await
                .unwrap();
        } else {
            session.cancel();
        }
        let error = compacting.await.unwrap().unwrap_err();
        assert_eq!(error.code, UiErrorCode::Interrupted, "{error:?}");
        let state = host.inner.store.load_state(&id).unwrap().unwrap();
        assert_eq!(state.history, before);
        assert!(!events(&host, &id).iter().any(|e| e.kind == "compaction"));
    }
}

#[tokio::test]
async fn a_compaction_whose_caller_went_away_is_finished_and_stored() {
    let (model, host) = slow();
    let session = two_turns(&host).await;
    let before = session.history().len();
    {
        let work = session.compact(None);
        tokio::pin!(work);
        tokio::select! {
            _ = &mut work => panic!("the model has not answered"),
            () = model.asked.notified() => {}
        }
    }
    // a client that comes back meanwhile is told that a prompt would be refused
    let resumed = session.resume_state().unwrap();
    assert_eq!((resumed.turn, resumed.turn_running), (None, true));
    model.go.notify_one();
    tokio::time::timeout(Duration::from_secs(20), async {
        while session.history().len() == before || session.active.lock().is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(!session.resume_state().unwrap().turn_running);
    assert_eq!(
        events(&host, session.id()).last().unwrap().kind,
        "compaction"
    );
}

#[tokio::test]
async fn instructions_that_are_too_long_and_a_closed_session_are_refused() {
    let model = ScriptModel::new(script(vec![]));
    let (host, _) = host_with(factory(&model));
    let session = two_turns(&host).await;
    let error = session.compact(Some("x".repeat(4_001))).await.unwrap_err();
    assert_eq!(error.code, UiErrorCode::InvalidArgument);
    session.close().await;
    assert!(session.compact(None).await.is_err());
}

/// Makes the store refuse the events of `kind`, or the changes of a state, from now on.
fn refuse(host: &SessionHost, on: &str) {
    let sql =
        format!("CREATE TRIGGER refused BEFORE {on} BEGIN SELECT RAISE(ABORT, 'disk full'); END;");
    host.inner.store.conn.lock().execute_batch(&sql).unwrap();
}

#[tokio::test]
async fn a_compaction_and_its_history_are_stored_in_one_commit() {
    for on in [
        "INSERT ON ui_events WHEN NEW.kind='compaction'",
        "UPDATE OF state_json ON ui_sessions",
    ] {
        let model = ScriptModel::new(script(vec![response(Some(SUMMARY), vec![])]));
        let (host, _) = host_with(factory(&model));
        let session = two_turns(&host).await;
        let (before, id) = (session.history(), session.id().to_string());
        refuse(&host, on);
        assert!(session.compact(None).await.is_err(), "{on}");
        assert_eq!(session.history(), before, "{on}");
        let state = host.inner.store.load_state(&id).unwrap().unwrap();
        assert_eq!(state.history, before, "{on}");
        assert!(state.context_archives.is_empty(), "{on}");
        assert!(
            !events(&host, &id).iter().any(|e| e.kind == "compaction"),
            "{on}"
        );
    }
}

#[tokio::test]
async fn the_first_title_is_stored_in_one_commit_with_the_turns_start() {
    let on = "UPDATE OF title ON ui_sessions";
    let (host, _) = host_with(factory(&ScriptModel::new(vec![])));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_string();
    refuse(&host, on);
    assert!(session.prompt(text("Port the parser")).await.is_err());
    assert_eq!(session.title(), None);
    assert!(!events(&host, &id).iter().any(|e| e.kind == "turn_start"));
}
