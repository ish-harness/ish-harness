//! What a session stores at each step of a turn, in which order its steps happen, and what a
//! process that ends at any of them leaves behind.

use super::pause::{Ask, PauseRequest};
use super::queue::{Delivery, Edit, HoldReason, NewMessage, QueueError};
use super::tests::{call, response, text, FixedTool, SeenRequest};
use super::{
    ProcessJobs, Session, SessionFactory, SessionHost, SessionHostConfig, SessionOptions,
    SessionStore, TurnAgent, TurnBuild, UiError,
};
use crate::config::GuardrailStages;
use crate::interceptors::GuardrailChecker;
use crate::models::{ModelBackend, ModelCallOptions, ModelError, ModelEvent, ModelReply};
use crate::types::{ChatMessage, ModelResponse};
use crate::RunnerConfig;
use async_trait::async_trait;
use ish_data_plane::events::{ContentPart, CoreEvent};
use ish_data_plane::masking::SecretMasker;
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::borrow::Borrow;
use std::sync::Arc;
use std::time::Duration;

type Step = Arc<dyn Fn() + Send + Sync>;
type Reply = Result<ModelResponse, ModelError>;

/// A model that plays a script; what is done just before each reply is part of it. A reply can be
/// an error. With an empty script it answers "done".
#[derive(Default)]
struct Script {
    /// What the reply with this number (from 0) reasons, and in which pieces it streams.
    thinks: Mutex<Vec<(usize, Vec<&'static str>)>>,
    replies: Mutex<Vec<(Option<Step>, Reply)>>,
    seen: Mutex<Vec<SeenRequest>>,
    /// The request with this number (from 0) waits until it is let go.
    gate: Mutex<Option<(usize, Arc<tokio::sync::Notify>)>>,
}

impl Script {
    fn play(replies: Vec<Reply>) -> Arc<Self> {
        let script = Self::default();
        *script.replies.lock() = replies.into_iter().map(|reply| (None, reply)).collect();
        Arc::new(script)
    }

    /// Do `step` while the model writes its reply number `at`.
    fn during(&self, at: usize, step: impl Fn() + Send + Sync + 'static) {
        self.replies.lock()[at].0 = Some(Arc::new(step));
    }

    fn hold(&self, at: usize) -> Arc<tokio::sync::Notify> {
        let go = Arc::new(tokio::sync::Notify::new());
        *self.gate.lock() = Some((at, go.clone()));
        go
    }

    fn histories(&self) -> Vec<String> {
        self.seen.lock().iter().map(|s| s.history.clone()).collect()
    }

    fn tool_lists(&self) -> Vec<Vec<String>> {
        self.seen.lock().iter().map(|s| s.tools.clone()).collect()
    }
}

#[async_trait]
impl ModelBackend for Script {
    async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
        Err("the model answers through `call`".into())
    }
    async fn call(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        _schema: Option<&Value>,
        _options: &ModelCallOptions,
        on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        self.seen.lock().push(SeenRequest {
            history: serde_json::to_string(history).unwrap(),
            tools: tools
                .iter()
                .filter_map(|tool| tool.get("name").or_else(|| tool["function"].get("name")))
                .filter_map(|name| name.as_str().map(String::from))
                .collect(),
        });
        let asked = self.seen.lock().len();
        let gate = self.gate.lock().clone();
        if let Some((_, go)) = gate.filter(|(at, _)| at + 1 == asked) {
            go.notified().await;
        }
        let next = {
            let mut replies = self.replies.lock();
            (!replies.is_empty()).then(|| replies.remove(0))
        };
        let Some((step, reply)) = next else {
            return Ok(ModelReply::from_response(response(Some("done"), vec![])));
        };
        if let Some(step) = step {
            step();
        }
        let thinks = self.thinks.lock().clone();
        let thought = thinks.into_iter().find(|(at, _)| at + 1 == asked);
        reply.map(|response| {
            let mut reply = ModelReply::from_response(response);
            if let Some((_, pieces)) = thought {
                for piece in &pieces {
                    on_event(ModelEvent::Reasoning {
                        attempt: 0,
                        text: piece.to_string(),
                    });
                }
                for piece in &pieces {
                    on_event(ModelEvent::Text {
                        attempt: 0,
                        text: piece.to_string(),
                    });
                }
                reply.reasoning = vec![ish_models::ReasoningPart {
                    text: Some(pieces.concat()),
                    signature: Some("signed".into()),
                    ..Default::default()
                }];
            }
            reply
        })
    }
}

/// Builds each turn as the mode asks: `write` only outside `readonly`.
struct Factory {
    model: Arc<Script>,
    config: Mutex<RunnerConfig>,
    built: Mutex<Vec<&'static str>>,
    origins: Mutex<Vec<Option<Value>>>,
    /// Done when a turn lets go of its tools, right after its end is recorded.
    let_go: Mutex<Option<Step>>,
    /// What a call of the tool `stop` does.
    on_stop: Mutex<Option<Step>>,
    answer_limit: Mutex<Option<Duration>>,
    /// The config option `size` as each turn was built with it.
    sizes: Mutex<Vec<Option<Value>>>,
    /// The secret of a sender.
    secrets: Mutex<Vec<(Option<Value>, String)>>,
    /// More tools of every turn.
    more: Mutex<Vec<Arc<dyn ToolBackend>>>,
    /// The system prompt of each turn says who it was built for.
    name_sender: std::sync::atomic::AtomicBool,
}

struct Stop(Step);

#[async_trait]
impl ToolBackend for Stop {
    fn name(&self) -> &str {
        "stop"
    }
    fn description(&self) -> &str {
        "does what the test asks for"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        (self.0)();
        Ok("stopped".into())
    }
}

struct LetGo(Step);

impl Drop for LetGo {
    fn drop(&mut self) {
        (self.0)();
    }
}

#[async_trait]
impl ToolBackend for LetGo {
    fn name(&self) -> &str {
        "let_go"
    }
    fn description(&self) -> &str {
        "says when its turn lets go of it"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        Ok(String::new())
    }
}

impl Factory {
    fn system_prompt(&self, origin: Option<&Value>) -> String {
        let who = origin.and_then(|origin| origin["who"].as_str());
        match who {
            Some(who) if self.name_sender.load(std::sync::atomic::Ordering::SeqCst) => {
                format!("You are here, sent by {who}.")
            }
            _ => "You are here.".into(),
        }
    }
}

impl SessionFactory for Factory {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.built.lock().push(build.mode.as_str());
        self.origins.lock().push(build.origin.cloned());
        self.sizes.lock().push(build.config.get("size").cloned());
        let mut config = self.config.lock().clone();
        let secrets = self.secrets.lock().clone();
        let own = secrets
            .into_iter()
            .find(|(who, _)| who.as_ref() == build.origin);
        if let Some((_, secret)) = own {
            config.secret_masker = Some(SecretMasker::new(vec![secret]));
        }
        let mut tools: Vec<Arc<dyn ToolBackend>> = vec![FixedTool::new("look", true, "seen")];
        use ish_data_plane::events::Mode;
        if !matches!(build.mode, Mode::Readonly | Mode::Plan) {
            tools.push(FixedTool::new("write", false, "written"));
        }
        if let Some(step) = self.let_go.lock().clone() {
            tools.push(Arc::new(LetGo(step)));
        }
        if let Some(step) = self.on_stop.lock().clone() {
            tools.push(Arc::new(Stop(step)));
        }
        tools.extend(self.more.lock().iter().cloned());
        if self.name_sender.load(std::sync::atomic::Ordering::SeqCst) {
            let name = match build.origin.and_then(|origin| origin["who"].as_str()) {
                Some("ann") => Some("sent_by_ann"),
                Some("bob") => Some("sent_by_bob"),
                _ => None,
            };
            tools.extend(name.map(|name| FixedTool::new(name, true, "") as Arc<dyn ToolBackend>));
        }
        Ok(TurnAgent {
            model: self.model.clone(),
            tools,
            config,
            system_prompt: Some(self.system_prompt(build.origin)),
            host: None,
        })
    }
    fn longest_answer_wait(&self) -> Option<Duration> {
        *self.answer_limit.lock()
    }
}

struct World {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    factory: Arc<Factory>,
    host: SessionHost,
}

fn host(path: &std::path::Path, factory: &Arc<Factory>) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(path).unwrap()),
        factory: factory.clone(),
        jobs: ProcessJobs::new(),
    })
}

impl World {
    fn new(model: &Arc<Script>, config: RunnerConfig) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let factory = Arc::new(Factory {
            model: model.clone(),
            config: Mutex::new(config),
            built: Mutex::default(),
            origins: Mutex::default(),
            let_go: Mutex::default(),
            on_stop: Mutex::default(),
            answer_limit: Mutex::default(),
            sizes: Mutex::default(),
            secrets: Mutex::default(),
            more: Mutex::default(),
            name_sender: Default::default(),
        });
        let host = host(&path, &factory);
        Self {
            _dir: dir,
            path,
            factory,
            host,
        }
    }

    async fn session(&self) -> Arc<Session> {
        self.host
            .start_session(SessionOptions::default())
            .await
            .unwrap()
    }

    /// The store as a process that starts now finds it, were this one gone: a copy, with nobody
    /// owning its sessions.
    fn crashed(&self) -> (SessionHost, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("sessions.db");
        let from = rusqlite::Connection::open(&self.path).unwrap();
        from.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
            .unwrap();
        let conn = rusqlite::Connection::open(&copy).unwrap();
        conn.execute("DELETE FROM ui_session_owners", []).unwrap();
        drop(conn);
        (host(&copy, &self.factory), dir)
    }

    fn events(&self, session: &Session) -> Vec<CoreEvent> {
        self.host.stored_events(session.id(), 0).unwrap()
    }

    /// Wait until `count` turns have ended and none runs.
    async fn quiet(&self, session: &Arc<Session>, count: usize) {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let ends = self.events(session);
                let ends = ends.iter().filter(|e| e.kind == "turn_end").count();
                if ends >= count && !session.turn_running() {
                    assert_eq!(ends, count);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the turns end");
    }
}

fn looks(id: &str) -> Reply {
    Ok(response(None, vec![call(id, "look", json!({}))]))
}

fn says(text: &str) -> Reply {
    Ok(response(Some(text), vec![]))
}

fn down() -> Reply {
    Err(ModelError::Other("down".into()))
}

/// `user:<text>` for a user's message, the role of any other. Without the system prompt every one
/// of these starts with.
fn shape<M: Borrow<Value>>(history: &[M]) -> Vec<String> {
    let parse = |value: &M| serde_json::from_value::<ChatMessage>(value.borrow().clone()).unwrap();
    if let Some(first) = history.first() {
        assert_eq!(first.borrow()["role"], "system");
    }
    history
        .iter()
        .skip(1)
        .map(parse)
        .map(|m| match m.role.as_str() {
            "user" => format!("user:{}", m.text()),
            role => role.to_string(),
        })
        .collect()
}

fn prompts(events: &[CoreEvent]) -> Vec<String> {
    let starts = events.iter().filter(|e| e.kind == "turn_start");
    starts
        .map(|e| e.payload["prompt"][0]["text"].as_str().unwrap().to_string())
        .collect()
}

fn add(session: &Arc<Session>, word: &str, delivery: Delivery) {
    let parts: Vec<ContentPart> = text(word);
    session
        .change_queue(|queue| queue.add(parts, delivery))
        .unwrap();
}

async fn prompt(session: &Arc<Session>, word: &str) {
    let mut turn = session.prompt(text(word)).await.unwrap();
    while next(&mut turn).await.is_some() {}
}

/// The next event of `turn`, waited for within a limit.
async fn next(turn: &mut super::TurnHandle) -> Option<ish_data_plane::events::CoreEvent> {
    tokio::time::timeout(Duration::from_secs(20), turn.next())
        .await
        .expect("the turn goes on")
}

fn message(parts: Vec<ContentPart>) -> NewMessage {
    NewMessage {
        id: None,
        parts,
        delivery: Delivery::Queue,
        origin: None,
    }
}

fn waiting(session: &Session) -> Vec<String> {
    let state = session.state.lock();
    let messages = state.queue.messages().iter();
    messages.map(|m| m.parts[0].model_text().unwrap()).collect()
}

// ----- 1: every safe point is stored -----

#[tokio::test]
async fn a_turn_that_fails_keeps_what_it_did_up_to_its_last_safe_point() {
    let model = Script::play(vec![looks("1"), looks("2"), down()]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    prompt(&session, "go").await;
    let expected = ["user:go", "assistant", "tool", "assistant", "tool"];
    assert_eq!(shape(&session.history()), expected);
    let stored = world.host.inner.store.load_state(session.id()).unwrap();
    let stored = json!(stored.unwrap().history);
    assert_eq!(stored, json!(session.history()));

    prompt(&session, "again").await;
    let last = model.histories().pop().unwrap();
    assert!(last.contains("\"id\":\"2\"") && last.contains("again"));
}

/// The prompt of a turn that fails, even at its first request, is not taken back.
#[tokio::test]
async fn the_prompt_of_a_failed_turn_stays_in_the_history() {
    let model = Script::play(vec![down(), says("both")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    prompt(&session, "the first").await;
    let end = world.events(&session).pop().unwrap();
    assert_eq!(end.payload["stop_reason"], "error");
    assert_eq!(shape(&session.history()), ["user:the first"]);
    session.close().await;
    let loaded = world.host.load_session(session.id(), None).await.unwrap();
    prompt(&loaded.session, "the second").await;
    let asked = model.histories().pop().unwrap();
    assert!(asked.contains("the first") && asked.contains("the second"));
    let expected = ["user:the first", "user:the second", "assistant"];
    assert_eq!(shape(&loaded.session.history()), expected);
}

#[tokio::test]
async fn a_delivered_steer_is_in_the_conversation_when_the_process_ends_right_after() {
    let model = Script::play(vec![looks("1"), says("late"), says("later")]);
    let world = Arc::new(World::new(&model, RunnerConfig::default()));
    let session = world.session().await;
    let copies: Arc<Mutex<Vec<(SessionHost, tempfile::TempDir)>>> = Arc::default();
    let steered = session.clone();
    model.during(0, move || add(&steered, "left", Delivery::Steer));
    // The process ends while the model reads the message, before anything answered it.
    let (crash, kept) = (world.clone(), copies.clone());
    model.during(1, move || kept.lock().push(crash.crashed()));
    prompt(&session, "go").await;

    let (after, _dir) = copies.lock().pop().unwrap();
    let loaded = after.load_session(session.id(), None).await.unwrap();
    let expected = ["user:go", "assistant", "tool", "user:left"];
    assert_eq!(shape(&loaded.session.history()), expected);
    assert_eq!(waiting(&loaded.session), [""; 0], "not delivered twice");
    let events = after.stored_events(session.id(), 0).unwrap();
    let end = events.iter().find(|e| e.kind == "turn_end").unwrap();
    assert_eq!(end.payload["stop_reason"], "interrupted");
}

#[tokio::test]
async fn a_steer_whose_delivery_is_not_stored_is_not_given_and_waits() {
    let model = Script::play(vec![looks("1"), says("a"), says("b")]);
    let world = Arc::new(World::new(&model, RunnerConfig::default()));
    let session = world.session().await;
    let (steered, path) = (session.clone(), world.path.clone());
    model.during(0, move || {
        add(&steered, "left", Delivery::Steer);
        let conn = rusqlite::Connection::open(&path).unwrap();
        // The rows are the system prompt, the prompt, the reply, its call's result and the message.
        conn.execute_batch(
            "CREATE TRIGGER full BEFORE INSERT ON ui_history WHEN NEW.position=4
             BEGIN SELECT RAISE(ABORT, 'full'); END;",
        )
        .unwrap();
    });
    prompt(&session, "go").await;
    assert_eq!(model.histories().len(), 1, "the model got it, or went on");
    // Its delivery is an event, and a session whose store refuses one ends.
    tokio::time::timeout(Duration::from_secs(20), async {
        while !session.is_closed() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the session closes");
    session.close().await;
    let conn = rusqlite::Connection::open(&world.path).unwrap();
    conn.execute_batch("DROP TRIGGER full").unwrap();
    let loaded = world.host.load_session(session.id(), None).await.unwrap();
    assert_eq!(waiting(&loaded.session), ["left"]);
    loaded.session.resume_queue().await.unwrap();
    world.quiet(&loaded.session, 2).await;
    let given = shape(&loaded.session.history());
    assert_eq!(given.iter().filter(|m| *m == "user:left").count(), 1);
}

#[tokio::test]
async fn what_is_new_is_appended_and_a_rewritten_conversation_is_a_new_epoch() {
    let model = Script::play(vec![looks("1")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    prompt(&session, "go").await;
    prompt(&session, "more").await;
    let rows = || -> Vec<(i64, i64)> {
        let conn = rusqlite::Connection::open(&world.path).unwrap();
        let mut rows = conn
            .prepare("SELECT epoch, COUNT(*) FROM ui_history WHERE position>=0 GROUP BY epoch")
            .unwrap();
        let rows = rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.map(Result::unwrap).collect()
    };
    assert_eq!(rows(), [(0, 7)]);
    let short = vec![Arc::new(json!(ChatMessage::user("summary")))];
    session.state.lock().rewrite_history(short.clone());
    session.save_state();
    assert_eq!(rows(), [(0, 7), (1, 1)]);
    let store = &world.host.inner.store;
    let load = || store.load_state(session.id()).unwrap().unwrap().history;
    assert_eq!(load(), short);
    // An empty one counts as well.
    session.state.lock().rewrite_history(Vec::new());
    session.save_state();
    assert!(load().is_empty());

    session.state.lock().rewrite_history(short.clone());
    session.save_state();
    let copied = store.fork(session.id(), "copy", crate::session::fork::ForkPoint::Whole);
    assert_eq!(copied.unwrap(), crate::session::fork::Copied::Made);
    assert_eq!(store.load_state("copy").unwrap().unwrap().history, short);
    let host = &world.host.inner.owner.host;
    session.close().await;
    store.delete(session.id(), host).unwrap();
    store.delete("copy", host).unwrap();
    assert_eq!(rows(), []);
}

#[tokio::test]
async fn a_call_that_waits_when_the_process_ends_is_in_the_conversation_as_interrupted() {
    let model = Script::play(vec![Ok(response(
        Some("I look"),
        vec![call("1", "stop", json!({"at": "once"}))],
    ))]);
    let world = Arc::new(World::new(&model, RunnerConfig::default()));
    let copies: Arc<Mutex<Vec<(SessionHost, tempfile::TempDir)>>> = Arc::default();
    let (crash, kept) = (Arc::downgrade(&world), copies.clone());
    *world.factory.on_stop.lock() = Some(Arc::new(move || {
        kept.lock().extend(crash.upgrade().map(|w| w.crashed()));
    }));
    let session = world.session().await;
    prompt(&session, "go").await;
    let expected = ["user:go", "assistant", "tool", "assistant"];
    assert_eq!(shape(&session.history()), expected);

    let (after, _dir) = copies.lock().pop().unwrap();
    let loaded = after.load_session(session.id(), None).await.unwrap();
    let history = loaded.session.history();
    assert_eq!(shape(&history), expected[..3]);
    let result: ChatMessage = serde_json::from_value(history[3].clone()).unwrap();
    assert_eq!(result.tool_call_id.as_deref(), Some("1"));
    assert_eq!(result.text(), super::interrupted_call());
    prompt(&loaded.session, "go on").await;
    let last = model.histories().pop().unwrap();
    assert!(last.contains("I look") && last.contains(&super::interrupted_call()));
}

/// Rows stay as they are, also when they would be masked differently by now.
#[tokio::test]
async fn a_conversation_goes_on_by_position_when_the_secrets_changed() {
    let model = Script::play(vec![looks("1"), says("the word is swordfish")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    prompt(&session, "go").await;
    let masks = RunnerConfig {
        secret_masker: Some(SecretMasker::new(vec!["swordfish".into()])),
        ..RunnerConfig::default()
    };
    *world.factory.config.lock() = masks;
    prompt(&session, "is it swordfish?").await;
    let conn = rusqlite::Connection::open(&world.path).unwrap();
    let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(count("SELECT MAX(epoch) FROM ui_history"), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM ui_history WHERE message_json LIKE '%swordfish%'"),
        1,
        "only the one written before"
    );
    // The model gets what is stored, now and after a restart.
    let last = model.histories().pop().unwrap();
    assert!(last.contains("is it ") && !last.contains("is it swordfish"));
    let starts = world.events(&session);
    assert!(!prompts(&starts)[1].contains("swordfish"));
}

// ----- 2: the order of a turn -----

#[tokio::test]
async fn a_prompt_cancelled_before_its_turn_started_leaves_nothing_behind() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let before = world.events(&session).len();
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let refused = session
        .prompt_cancellable(text("go"), cancel, "t1".into())
        .await;
    assert!(super::is_prompt_cancelled(&refused.err().unwrap()));
    assert_eq!(world.events(&session).len(), before);
    assert!(session.history().is_empty() && !session.turn_running());
    assert!(model.histories().is_empty());
    prompt(&session, "again").await;
    assert_eq!(shape(&session.history())[0], "user:again");
}

#[tokio::test]
async fn a_queued_message_runs_after_the_turn_and_no_prompt_gets_in_between() {
    let model = Script::play(vec![says("one"), says("two")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let queued = session.clone();
    model.during(0, move || {
        add(&queued, "second", Delivery::Queue);
        add(&queued, "third", Delivery::Queue);
    });
    let second = model.hold(1);
    let mut turn = session.prompt(text("first")).await.unwrap();
    while let Some(event) = next(&mut turn).await {
        if event.kind == "turn_end" {
            // The slot passed on as the end was recorded.
            assert!(session.prompt(text("between")).await.is_err());
        }
    }
    second.notify_one();
    world.quiet(&session, 3).await;
    let events = world.events(&session);
    assert_eq!(prompts(&events), ["first", "second", "third"]);
    let turns: Vec<&str> = events
        .iter()
        .map(|e| e.kind.as_str())
        .filter(|kind| kind.starts_with("turn_"))
        .collect();
    assert_eq!(turns, ["turn_start", "turn_end"].repeat(3));
    assert!(model.histories()[1].contains("one"), "the turn before it");
}

#[tokio::test]
async fn the_slot_is_never_free_between_a_turn_and_the_message_behind_it() {
    let model = Script::play(vec![says("one")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let queued = session.clone();
    model.during(0, move || add(&queued, "second", Delivery::Queue));
    let running: Arc<Mutex<Vec<bool>>> = Arc::default();
    let (found, looked) = (running.clone(), Arc::downgrade(&session));
    *world.factory.let_go.lock() = Some(Arc::new(move || {
        let session = looked.upgrade().unwrap();
        found.lock().push(session.turn_running());
    }));
    prompt(&session, "first").await;
    world.quiet(&session, 2).await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while running.lock().len() < 2 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(*running.lock(), [true, false]);
}

/// The process ends after each write the store got: every message then runs exactly once.
#[tokio::test]
async fn wherever_the_process_ends_a_queued_message_runs_exactly_once() {
    let model = Script::play(vec![says("one"), says("two")]);
    let world = Arc::new(World::new(&model, RunnerConfig::default()));
    let session = world.session().await;
    let queued = session.clone();
    model.during(0, move || add(&queued, "second", Delivery::Queue));
    let copies: Arc<Mutex<Vec<(SessionHost, tempfile::TempDir)>>> = Arc::default();
    let (crash, kept) = (Arc::downgrade(&world), copies.clone());
    // Before each write of the state: what the store holds is what the last write left.
    *world.host.inner.store.on_save_state.lock() = Some(Box::new(move || {
        kept.lock().extend(crash.upgrade().map(|w| w.crashed()));
    }));
    prompt(&session, "first").await;
    world.quiet(&session, 2).await;
    *world.host.inner.store.on_save_state.lock() = None;

    let copies = std::mem::take(&mut *copies.lock());
    let (mut waited, mut started) = (0, 0);
    for (after, _dir) in copies {
        let sent = |events: &[CoreEvent]| prompts(events).contains(&"second".to_string());
        let loaded = after.load_session(session.id(), None).await.unwrap();
        let found = after.stored_events(session.id(), 0).unwrap();
        // A turn that started has its message in the conversation, from its first moment on.
        let asked = shape(&loaded.session.history()).into_iter();
        let asked: Vec<String> = asked.filter(|role| role.starts_with("user:")).collect();
        let started_with: Vec<String> = prompts(&found)
            .iter()
            .map(|text| format!("user:{text}"))
            .collect();
        assert_eq!(asked, started_with);
        let was_waiting = waiting(&loaded.session) == ["second"];
        if sent(&found) {
            started += 1;
            assert!(!was_waiting, "it would run twice");
            continue;
        }
        if !was_waiting {
            continue; // before it was sent
        }
        waited += 1;
        let state = loaded.session.state.lock().queue.held();
        assert_eq!(state, Some(HoldReason::Reloaded));
        assert!(!loaded.session.turn_running());
        loaded
            .session
            .change_queue(|queue| {
                queue.resume();
                Ok(())
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while !sent(&after.stored_events(session.id(), 0).unwrap()) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("it runs once the user goes on");
    }
    assert!(waited >= 2 && started >= 2, "{waited} {started}");
}

/// The process ends right after `turn_start`, before the model answered.
#[tokio::test]
async fn a_process_killed_right_after_a_turn_started_keeps_the_prompt() {
    let model = Script::play(vec![says("one")]);
    let world = Arc::new(World::new(&model, RunnerConfig::default()));
    let session = world.session().await;
    let copy: Arc<Mutex<Option<(SessionHost, tempfile::TempDir)>>> = Arc::default();
    let (crash, kept) = (Arc::downgrade(&world), copy.clone());
    model.during(0, move || {
        *kept.lock() = crash.upgrade().map(|w| w.crashed());
    });
    prompt(&session, "go").await;
    let (after, _dir) = copy.lock().take().unwrap();
    let kinds = |events: Vec<CoreEvent>| -> Vec<String> {
        events.into_iter().map(|event| event.kind).collect()
    };
    let before = after.stored_events(session.id(), 0).unwrap();
    assert_eq!(
        kinds(before),
        [
            "sandbox_state",
            "turn_start",
            "checkpoint_created",
            "session_info_changed"
        ]
    );
    let loaded = after.load_session(session.id(), None).await.unwrap();
    assert_eq!(shape(&loaded.session.history()), ["user:go"]);
    let stored = after.stored_events(session.id(), 0).unwrap();
    assert_eq!(
        kinds(stored),
        [
            "sandbox_state",
            "turn_start",
            "checkpoint_created",
            "session_info_changed",
            "turn_end"
        ]
    );
}

#[tokio::test]
async fn the_end_of_a_turn_is_stored_whole_or_not_at_all() {
    let model = Script::play(vec![says("one")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let conn = rusqlite::Connection::open(&world.path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER no_end BEFORE INSERT ON ui_events WHEN NEW.kind='turn_end'
         BEGIN SELECT RAISE(ABORT, 'full'); END;",
    )
    .unwrap();
    prompt(&session, "go").await;
    let stored = world.host.inner.store.load_state(session.id()).unwrap();
    // The conversation of the last safe point, not the answer of a turn with no end.
    assert_eq!(shape(&stored.unwrap().history), ["user:go"]);
    assert!(session.log_failure().unwrap().contains("turn_end"));
}

fn guarded() -> RunnerConfig {
    RunnerConfig {
        guardrails: GuardrailStages {
            input: vec![GuardrailChecker::new(vec![], vec!["forbidden".into()])],
            ..GuardrailStages::default()
        },
        ..RunnerConfig::default()
    }
}

#[tokio::test]
async fn a_message_the_guardrail_refuses_starts_no_turn() {
    let model = Script::play(vec![says("one")]);
    let world = World::new(&model, guarded());
    let session = world.session().await;
    let before = world.events(&session).len();
    let refused = session.prompt(text("a forbidden word")).await;
    let error = refused.err().expect("refused");
    assert_eq!(error.details["kind"], "guardrail_violation");
    assert_eq!(world.events(&session).len(), before, "no trace of it");
    assert!(!session.turn_running() && session.history().is_empty());

    let queued = session.clone();
    model.during(0, move || {
        add(&queued, "also forbidden", Delivery::Queue);
        add(&queued, "fine", Delivery::Queue);
    });
    prompt(&session, "go").await;
    world.quiet(&session, 2).await;
    assert_eq!(prompts(&world.events(&session)), ["go", "fine"]);
    assert_eq!(waiting(&session), [""; 0]);
}

// ----- 3: a message at the final answer -----

#[tokio::test]
async fn a_steer_sent_during_the_final_answer_goes_into_the_same_turn() {
    let model = Script::play(vec![says("one"), says("two")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let steered = session.clone();
    model.during(0, move || add(&steered, "and?", Delivery::Steer));
    prompt(&session, "go").await;
    world.quiet(&session, 1).await;
    let expected = ["user:go", "assistant", "user:and?", "assistant"];
    assert_eq!(shape(&session.history()), expected);
    let end = world.events(&session).pop().unwrap();
    assert_eq!(end.payload["result"]["content"], "two");
}

// ----- 4: the hold -----

#[tokio::test]
async fn a_held_queue_waits_through_direct_prompts_and_still_steers() {
    let model = Script::play(vec![down(), looks("1"), says("ok"), says("b")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let queued = session.clone();
    model.during(0, move || add(&queued, "later", Delivery::Queue));
    prompt(&session, "fails").await;
    let held = || session.state.lock().queue.held();
    assert_eq!(held(), Some(HoldReason::TurnFailed));
    let steered = session.clone();
    model.during(0, move || add(&steered, "left", Delivery::Steer));
    prompt(&session, "direct").await;
    assert_eq!(held(), Some(HoldReason::TurnFailed));
    assert_eq!(waiting(&session), ["later"]);
    assert!(shape(&session.history()).contains(&"user:left".to_string()));

    session
        .change_queue(|queue| {
            queue.resume();
            Ok(())
        })
        .unwrap();
    world.quiet(&session, 3).await;
    let ran = prompts(&world.events(&session));
    assert_eq!(ran, ["fails", "direct", "later"]);
}

#[tokio::test]
async fn a_steer_without_a_running_turn_starts_one_unless_the_queue_is_held() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    add(&session, "hello", Delivery::Steer);
    world.quiet(&session, 1).await;
    assert_eq!(prompts(&world.events(&session)), ["hello"]);

    session.state.lock().queue.resume();
    let id = {
        let mut state = session.state.lock();
        let id = state
            .queue
            .add(text("x"), Delivery::Queue)
            .unwrap()
            .id
            .clone();
        state.queue.hold(HoldReason::Cancelled);
        id
    };
    add(&session, "held back", Delivery::Steer);
    assert!(!session.turn_running());
    // With nothing left the hold ends, and the next message runs at once.
    let all: Vec<String> = {
        let state = session.state.lock();
        state
            .queue
            .messages()
            .iter()
            .map(|m| m.id.clone())
            .collect()
    };
    assert!(all.contains(&id));
    for id in all {
        session.change_queue(|queue| queue.remove(&id)).unwrap();
    }
    add(&session, "again", Delivery::Queue);
    world.quiet(&session, 2).await;
    session.close().await;
    let closed = session.change_queue(|queue| queue.add(text("no"), Delivery::Queue));
    assert!(matches!(closed, Err(QueueError::Session(_))), "{closed:?}");
}

#[tokio::test]
async fn a_cancel_keeps_the_waiting_messages() {
    let model = Script::play(vec![looks("1")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let queued = session.clone();
    model.during(0, move || {
        add(&queued, "next", Delivery::Queue);
        queued.cancel();
    });
    prompt(&session, "go").await;
    world.quiet(&session, 1).await;
    assert_eq!(waiting(&session), ["next"]);
    let held = session.state.lock().queue.held();
    assert_eq!(held, Some(HoldReason::Cancelled));
}

#[tokio::test]
async fn the_next_message_runs_after_a_turn_that_used_up_its_steps() {
    let model = Script::play(vec![looks("1"), says("two")]);
    let config = RunnerConfig {
        max_turns: 1,
        ..RunnerConfig::default()
    };
    let world = World::new(&model, config);
    let session = world.session().await;
    let queued = session.clone();
    model.during(0, move || add(&queued, "next", Delivery::Queue));
    prompt(&session, "go").await;
    world.quiet(&session, 2).await;
    assert!(waiting(&session).is_empty());
    assert_eq!(session.state.lock().queue.held(), None);
    assert_eq!(model.seen.lock().len(), 2);
}

#[tokio::test]
async fn a_fork_starts_with_no_messages_and_no_cost_of_its_own() {
    let model = Script::play(vec![says("one"), down()]);
    let config = RunnerConfig {
        prompt_cost_per_million_tokens: 1e6,
        completion_cost_per_million_tokens: 1e6,
        ..RunnerConfig::default()
    };
    let world = World::new(&model, config);
    let session = world.session().await;
    prompt(&session, "go").await;
    let queued = session.clone();
    model.during(0, move || add(&queued, "waits", Delivery::Queue));
    prompt(&session, "fails").await;
    let store = &world.host.inner.store;
    let copied = store.fork(session.id(), "copy", crate::session::fork::ForkPoint::Whole);
    assert_eq!(copied.unwrap(), crate::session::fork::Copied::Made);
    let from = store.load_state(session.id()).unwrap().unwrap();
    assert_eq!(from.queue.messages().len(), 1);
    assert_eq!(from.meter().used, Some(15));
    assert!(from.meter().cost.known_usd > 0.0);
    // Its log has the copied `usage` events; the cost is a number of its own, not their sum.
    let copy = store.load_state("copy").unwrap().unwrap();
    assert!(copy.queue.messages().is_empty() && copy.queue.held().is_none());
    assert_eq!(copy.meter().used, Some(15), "the same conversation");
    assert_eq!(copy.meter().cost_usd(), Some(0.0));
}

// ----- 6: a turn that is built again -----

#[tokio::test]
async fn a_turn_built_again_goes_on_as_the_same_turn_with_what_is_left() {
    let model = Script::play(vec![looks("1"), looks("2"), looks("3"), looks("4")]);
    let config = RunnerConfig {
        max_turns: 4,
        ..RunnerConfig::default()
    };
    let world = World::new(&model, config);
    let session = world.session().await;
    session.set_mode("readonly").unwrap();
    let switched = session.clone();
    model.during(0, move || {
        switched.set_mode("auto").unwrap();
        switched.rebuild_turn();
        add(&switched, "note", Delivery::Steer);
    });
    prompt(&session, "go").await;
    world.quiet(&session, 1).await;

    assert_eq!(*world.factory.built.lock(), ["readonly", "auto"]);
    let seen = model.seen.lock().clone();
    assert_eq!(seen[0].tools, ["look"]);
    assert_eq!(seen[1].tools, ["look", "write"], "at the next request");
    assert_eq!(seen.len(), 4, "the turn limit counts both parts");
    let end = world.events(&session).pop().unwrap();
    assert_eq!(end.payload["stop_reason"], "max_turns");
    let result = &end.payload["result"];
    assert_eq!(result["total_tokens"], 60, "of all four requests");
    assert_eq!(result["model_usages"].as_array().unwrap().len(), 4);
    let shape = shape(&session.history());
    let expected = ["user:go", "assistant", "tool", "user:note", "assistant"];
    assert_eq!(shape[..5], expected, "no message of its own");
}

#[tokio::test]
async fn a_budget_holds_across_a_turn_that_is_built_again() {
    let model = Script::play(vec![looks("1"), looks("2"), looks("3")]);
    let config = RunnerConfig {
        max_total_tokens: Some(20),
        ..RunnerConfig::default()
    };
    let world = World::new(&model, config);
    let session = world.session().await;
    let rebuilt = session.clone();
    model.during(0, move || rebuilt.rebuild_turn());
    prompt(&session, "go").await;
    assert_eq!(model.seen.lock().len(), 2, "15 of 20 tokens, then over");
}

// ----- open requests -----

fn writes(id: &str) -> Reply {
    Ok(response(
        None,
        vec![call(id, "write", json!({"path": "a"}))],
    ))
}

#[tokio::test]
async fn a_permission_nobody_gives_in_time_refuses_the_call_and_the_turn_goes_on() {
    let model = Script::play(vec![writes("1"), says("without it")]);
    let world = World::new(&model, RunnerConfig::default());
    *world.factory.answer_limit.lock() = Some(Duration::from_secs(1));
    let session = world.session().await;
    session.set_mode("ask").unwrap();
    session.state.lock().options.interactive = true;
    prompt(&session, "go").await;
    let events = world.events(&session);
    let find = |kind: &str| &events.iter().find(|e| e.kind == kind).unwrap().payload;
    assert_eq!(find("permission_resolved")["outcome"], "timed_out");
    assert_eq!(find("permission_resolved")["tool_call_id"], "1");
    assert_eq!(find("tool_end")["status"], "failed");
    assert_eq!(find("turn_end")["stop_reason"], "end_turn");
    assert!(model.histories()[1].contains("No answer within 1 seconds."));
    assert!(session.pauses.pending().is_empty());
}

#[tokio::test]
async fn permission_requests_are_in_the_one_registry_and_a_question_takes_no_option() {
    use super::pause::{Ask, PauseRequest, PlanAsk, Settled};
    let model = Script::play(vec![writes("1"), says("done")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    session.set_mode("ask").unwrap();
    session.state.lock().options.interactive = true;
    let mut turn = session.prompt(text("go")).await.unwrap();
    let request = loop {
        let event = next(&mut turn).await.unwrap();
        if event.kind == "permission_requested" {
            break event.payload_str("request_id").unwrap().to_string();
        }
    };
    let plan = PauseRequest::here(Ask::Plan(PlanAsk {
        revision: 1,
        text: "1. look".into(),
    }));
    let plan_id = plan.id.clone();
    let waiter = session.pauses.open(plan).unwrap();
    let open: Vec<String> = session.pauses.pending().into_iter().map(|r| r.id).collect();
    assert_eq!(open, [request.clone(), plan_id.clone()]);
    assert_eq!(
        session.pending_permissions(),
        std::slice::from_ref(&request)
    );
    let wrong = session.answer_permission(&plan_id, "allow_once");
    assert!(wrong.unwrap_err().message.contains("no permission"));
    session.answer_permission(&request, "allow_once").unwrap();
    while next(&mut turn).await.is_some() {}
    session.close().await;
    let settled = tokio::time::timeout(Duration::from_secs(20), waiter.wait(None)).await;
    assert_eq!(settled.expect("the close settles it"), Settled::Closed);
}

// ----- 9: secrets -----

#[tokio::test]
async fn the_stored_conversation_and_queue_hold_no_secret() {
    const SECRET: &str = "hunter2-very-private";
    let arguments = json!({"where": [format!("in {SECRET}")]});
    let model = Script::play(vec![
        Ok(response(
            Some(&format!("looking for {SECRET}")),
            vec![call("1", "look", arguments)],
        )),
        down(),
    ]);
    let config = RunnerConfig {
        secret_masker: Some(SecretMasker::new(vec![SECRET.into()])),
        ..RunnerConfig::default()
    };
    let world = World::new(&model, config);
    let session = world.session().await;
    let fail = model.hold(1);
    let mut turn = session
        .prompt(text(&format!("find {SECRET}")))
        .await
        .unwrap();
    let parts = text(&format!("use {SECRET}"));
    let sent = session.send_message(message(parts)).await.unwrap();
    let parts = text(&format!("use {SECRET} now"));
    session
        .edit_message(
            &sent.id,
            Edit {
                parts: Some(parts),
                seen: Some(sent.content_hash.clone()),
                ..Edit::default()
            },
        )
        .await
        .unwrap();
    fail.notify_one();
    while next(&mut turn).await.is_some() {}
    let conn = rusqlite::Connection::open(&world.path).unwrap();
    let read = |sql: &str| -> String {
        let mut rows = conn.prepare(sql).unwrap();
        let rows = rows.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };
    let history = read("SELECT message_json FROM ui_history");
    assert!(history.contains("find ") && history.contains("looking for "));
    assert!(!history.contains(SECRET), "{history}");
    let queue = read("SELECT parts_json FROM ui_queue");
    assert!(queue.contains(" now") && !queue.contains(SECRET), "{queue}");
    let state = read("SELECT state_json FROM ui_sessions");
    assert!(!state.contains(SECRET), "{state}");
}

/// An argument is secret by its member's name too, in the history as in the events.
#[tokio::test]
async fn the_stored_call_arguments_hide_a_member_that_is_secret_by_its_name() {
    const NAMED: &str = "correct horse battery";
    const KEYED: &str = "zqxzqx-0451-zqxzqx";
    const KNOWN: &str = "hunter2-very-private";
    let arguments = json!({
        "password": NAMED,
        "nested": [{"api_key": KEYED}],
        "again": format!("use {NAMED}"),
        "token": KNOWN,
    });
    let model = Script::play(vec![
        Ok(response(None, vec![call("1", "look", arguments)])),
        Ok(response(Some("done"), Vec::new())),
    ]);
    let config = RunnerConfig {
        secret_masker: Some(SecretMasker::new(vec![KNOWN.into()])),
        ..RunnerConfig::default()
    };
    let world = World::new(&model, config);
    let session = world.session().await;
    let mut turn = session.prompt(text("log in")).await.unwrap();
    let mut live = Vec::new();
    while let Some(event) = next(&mut turn).await {
        live.push(event);
    }
    let conn = rusqlite::Connection::open(&world.path).unwrap();
    let read = |sql: &str| -> String {
        let mut rows = conn.prepare(sql).unwrap();
        let rows = rows.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };
    let history = read("SELECT message_json FROM ui_history");
    // the next request reads what is stored
    let asked = model.histories().pop().unwrap();
    let events = read("SELECT payload_json FROM ui_events");
    let live = json!(live).to_string();
    let state = read("SELECT state_json FROM ui_sessions");
    for secret in [NAMED, KEYED, KNOWN] {
        assert!(!state.contains(secret), "{state}");
    }
    for text in [&history, &asked, &events, &live] {
        assert!(text.contains("nested"), "{text}");
        for secret in [NAMED, KEYED, KNOWN] {
            assert!(!text.contains(secret), "{text}");
        }
    }
    // the run's own masker keeps naming what it knows
    for text in [&history, &asked] {
        assert!(text.contains("[SECRET:"), "{text}");
    }
}

/// An answer is not masked anywhere else; when the run goes on after it, the model reads what the
/// next process would.
#[tokio::test]
async fn a_run_goes_on_with_the_masked_answer_it_stored() {
    let model = Script::play(vec![says("the word is swordfish")]);
    let config = RunnerConfig {
        secret_masker: Some(SecretMasker::new(vec!["swordfish".into()])),
        ..RunnerConfig::default()
    };
    let world = World::new(&model, config);
    let session = world.session().await;
    let steered = session.clone();
    model.during(0, move || add(&steered, "and then?", Delivery::Steer));
    prompt(&session, "go").await;
    let next = model.histories().pop().unwrap();
    assert!(next.contains("the word is ") && next.contains("and then?"));
    assert!(!next.contains("swordfish"), "{next}");
    let stored = world.host.inner.store.load_state(session.id()).unwrap();
    let stored = json!(stored.unwrap().history).to_string();
    assert!(stored.contains("the word is ") && !stored.contains("swordfish"));
}

// ----- refused calls, open requests, limits of a server's clients -----

#[tokio::test]
async fn a_call_that_never_runs_has_its_start_its_end_and_the_reason() {
    let unknown = call("u", "nothing", json!({}));
    let broken = call("b", "look", json!("{not json"));
    let hidden = call("h", "write", json!({}));
    // alone, and in one reply, which takes the path of a batch
    let scripts = [
        vec![
            Ok(response(None, vec![unknown.clone()])),
            Ok(response(None, vec![broken.clone()])),
        ],
        vec![Ok(response(None, vec![unknown, broken, hidden]))],
    ];
    for (nr, script) in scripts.into_iter().enumerate() {
        let world = World::new(&Script::play(script), RunnerConfig::default());
        let session = world.session().await;
        prompt(&session, "go").await;
        world.quiet(&session, 1).await;
        let events = world.events(&session);
        for (id, why) in [("u", "unknown_tool"), ("b", "invalid_arguments")] {
            let of: Vec<_> = events.iter().filter(|e| e.payload["id"] == id).collect();
            let kinds: Vec<_> = of.iter().map(|e| e.kind.as_str()).collect();
            assert_eq!(kinds, ["tool_start", "tool_end"], "script {nr}, call {id}");
            assert_eq!(of[1].payload["status"], "failed");
            assert_eq!(of[1].payload["refused"], why);
        }
        let starts = events.iter().filter(|e| e.kind == "tool_start").count();
        let end = events.last().unwrap();
        assert_eq!(end.payload["result"]["tool_calls_count"], json!(starts));
    }
}

#[tokio::test]
async fn a_usage_event_says_where_the_session_stands() {
    let world = World::new(&Script::play(vec![says("one")]), RunnerConfig::default());
    let session = world.session().await;
    prompt(&session, "go").await;
    world.quiet(&session, 1).await;
    let events = world.events(&session);
    let usage = &events.iter().find(|e| e.kind == "usage").unwrap().payload;
    assert_eq!(usage["context_used"], json!(15));
    for member in ["context_window", "session_cost_usd"] {
        assert!(usage.get(member).is_some(), "{member}: {usage}");
    }
    assert_eq!(events[1].payload["source"], "prompt");
}

#[tokio::test]
async fn a_process_that_ends_while_something_is_asked_leaves_nothing_open() {
    let world = World::new(&Script::play(vec![]), RunnerConfig::default());
    let session = world.session().await;
    session.emit_made_up(
        "turn_start",
        json!({"turn_id": "t", "prompt": [], "source": "prompt"}),
    );
    session.emit_made_up("question_requested", json!({"request_id": "q"}));
    session.emit_made_up("plan_presented", json!({"request_id": "p"}));
    session.emit_made_up(
        "permission_requested",
        json!({"request_id": "r", "tool_call_id": "c"}),
    );
    session.save_state();
    let (host, _dir) = world.crashed();
    let loaded = host.load_session(session.id(), None).await.unwrap().session;
    let events = host.stored_events(loaded.id(), 0).unwrap();
    let ends: Vec<_> = events[events.len() - 4..]
        .iter()
        .map(|e| (e.kind.as_str(), e.payload.clone()))
        .collect();
    assert_eq!(
        ends[..3],
        [
            (
                "question_resolved",
                json!({"request_id": "q", "outcome": "interrupted"})
            ),
            (
                "plan_resolved",
                json!({"request_id": "p", "outcome": "interrupted"})
            ),
            (
                "permission_resolved",
                json!({"request_id": "r", "tool_call_id": "c", "outcome": "interrupted"})
            ),
        ]
    );
    assert_eq!(ends[3].0, "turn_end");
}

#[tokio::test]
async fn a_client_that_may_not_run_unconfined_neither_turns_the_sandbox_off_nor_allows_it() {
    use ish_data_plane::events::{PermissionAsk, PermissionOption, SandboxMode, UnconfinedAsk};
    let world = World::new(&Script::play(vec![]), RunnerConfig::default());
    let origin = || crate::session::ClientOrigin {
        allow_unconfined: false,
        ..crate::session::ClientOrigin::unrestricted()
    };
    let mut options = SessionOptions::default();
    options.settings.sandbox = Some(SandboxMode::Off);
    let refused = world.host.start_session_for_client(options, origin()).await;
    let refused = refused.err().expect("refused");
    assert_eq!(refused.code.as_str(), "forbidden");
    assert_eq!(refused.details["option"], "allow_unconfined");

    let session = world
        .host
        .start_session_for_client(SessionOptions::default(), origin())
        .await
        .unwrap();
    let ask = Ask::Permission(Box::new(PermissionAsk {
        tool: "bash".into(),
        kind: "execute".into(),
        title: "bash".into(),
        arguments: json!({}),
        locations: vec![],
        options: PermissionOption::once_options(),
        diff: None,
        diff_omitted: None,
        masked: false,
        unconfined: Some(UnconfinedAsk {
            reason: "why".into(),
        }),
    }));
    let request = PauseRequest::here(ask);
    let id = request.id.clone();
    let _waiter = session.pauses.open(request).unwrap();
    let refused = session.answer_permission(&id, "allow_once").unwrap_err();
    assert_eq!(refused.code.as_str(), "forbidden");
    // the host that loads the session itself may, a client of the server that asks for less not
    world.host.load_session(session.id(), None).await.unwrap();
    let refused = session.answer_permission_from(&id, "allow_once", false, true);
    assert_eq!(refused.unwrap_err().code.as_str(), "forbidden");
    session.answer_permission(&id, "allow_once").unwrap();
}

/// A prompt whose caller goes away while its image is prepared.
#[test]
fn a_prompt_nobody_waits_for_any_more_lets_go_of_the_turn() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let model = Script::play(vec![]);
        let world = World::new(&model, RunnerConfig::default());
        let session = world.session().await;
        // The one thread that prepares images is busy from the moment the prompt has the turn.
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (wait, handle) = (Mutex::new(Some(wait)), tokio::runtime::Handle::current());
        let (held, mut preparing) = tokio::sync::mpsc::unbounded_channel();
        *session.control_hook.lock() = Some(Arc::new(move |point: &str| {
            let wait = (point == "preparing").then(|| wait.lock().take()).flatten();
            if let Some(wait) = wait {
                handle.spawn_blocking(move || wait.recv());
                held.send(()).unwrap();
            }
        }));
        let image = ContentPart::Image {
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==".into(),
            mime_type: "image/png".into(),
            uri: None,
        };
        let prompted = session.clone();
        let caller = tokio::spawn(async move { prompted.prompt(vec![image]).await.map(drop) });
        tokio::time::timeout(Duration::from_secs(20), preparing.recv())
            .await
            .expect("the prompt has the turn");
        assert!(session.turn_running());
        add(&session, "behind", Delivery::Queue);
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        go.send(()).unwrap();
        world.quiet(&session, 1).await;
        prompt(&session, "again").await;
        assert_eq!(prompts(&world.events(&session)), ["behind", "again"]);
    });
}

#[path = "asking_tests.rs"]
mod asking;
#[path = "queue_ops_tests.rs"]
mod queue_ops;

/// A load of a live session that is refused leaves it as it is: in its folder, with the start of its
/// servers that a close gave up still to be made up for.
#[tokio::test]
async fn a_refused_load_of_a_live_session_changes_nothing() {
    use super::LoadOptions;
    use ish_data_plane::events::{SandboxMode, SettingsChange};
    use std::sync::atomic::Ordering;
    let world = World::new(&Script::play(vec![]), RunnerConfig::default());
    let folder = tempfile::tempdir().unwrap();
    let there = folder.path().to_string_lossy().into_owned();
    let mut options = SessionOptions::default();
    options.settings.sandbox = Some(SandboxMode::Off);
    let session = world.host.start_session(options).await.unwrap();
    let before = session.state.lock().clone();
    session.start_given_up.store(true, Ordering::SeqCst);
    let elsewhere = |settings| LoadOptions {
        cwd: Some(there.clone()),
        settings,
        ..Default::default()
    };

    let origin = crate::session::ClientOrigin {
        allow_unconfined: false,
        ..crate::session::ClientOrigin::unrestricted()
    };
    let asked = elsewhere(SettingsChange {
        sandbox: Some(SandboxMode::Off),
        ..Default::default()
    });
    let loading = world
        .host
        .load_session_for_client(session.id(), asked, origin);
    assert_eq!(loading.await.err().unwrap().code.as_str(), "forbidden");
    let asked = elsewhere(SettingsChange {
        additional_folders: Some(vec!["not absolute".into()]),
        ..Default::default()
    });
    let loading = world.host.load_session_held(session.id(), asked);
    assert!(loading.await.is_err());

    assert!(
        *session.state.lock() == before,
        "the load changed the session"
    );
    assert!(session.start_given_up.load(Ordering::SeqCst));
    // one that is not refused moves it
    let loading = world
        .host
        .load_session_with(session.id(), elsewhere(Default::default()));
    loading.await.unwrap();
    assert_ne!(session.state.lock().cwd, before.cwd);
}
