//! The message queue and steering: order, limits, changes, what a turn's end does, and the safe
//! points of the run loop. What a session does with them is in `turn_order_tests`.

use super::queue::*;
use super::tests::{call, response, text, FixedTool, ScriptModel};
use crate::config::GuardrailStages;
use crate::interceptors::GuardrailChecker;
use crate::steering::{Continue, SafePoint, SafePoints, Steer};
use crate::types::{ChatMessage, MessagePart};
use crate::{CoreRunner, RunnerConfig};
use ish_data_plane::events::{ContentPart, StopReason};
use parking_lot::Mutex;
use serde_json::json;
use std::sync::Arc;
use Delivery::{Queue, Steer as Steered};

fn words(state: &QueueState) -> Vec<String> {
    state.messages().iter().map(|m| word(&m.parts)).collect()
}

fn word(parts: &[ContentPart]) -> String {
    parts[0].model_text().unwrap()
}

fn take_next(queue: &mut QueueState) -> Option<Arc<QueuedMessage>> {
    let next = queue.next().cloned()?;
    assert!(queue.take(&next));
    Some(next)
}

#[test]
fn queued_messages_run_in_the_order_they_came_and_steered_ones_stand_before_them() {
    let mut queue = QueueState::default();
    for (word, delivery) in [("a", Queue), ("s1", Steered), ("b", Queue), ("s2", Steered)] {
        queue.add(text(word), delivery).unwrap();
    }
    assert_eq!(words(&queue), ["s1", "s2", "a", "b"]);
    assert_eq!(queue.steers().len(), 2);
    let ran: Vec<String> = std::iter::from_fn(|| take_next(&mut queue))
        .map(|message| word(&message.parts))
        .collect();
    assert_eq!(ran, ["s1", "s2", "a", "b"]);
}

#[test]
fn a_waiting_message_becomes_a_steered_one_and_back() {
    let mut queue = QueueState::default();
    queue.add(text("s"), Steered).unwrap();
    queue.add(text("a"), Queue).unwrap();
    let b = queue.add(text("b"), Queue).unwrap();
    queue.set_delivery(&b.id, Steered).unwrap();
    assert_eq!(words(&queue), ["s", "b", "a"]);
    assert_eq!(queue.steers().len(), 2);
    queue.set_delivery(&b.id, Queue).unwrap();
    assert_eq!(words(&queue), ["s", "b", "a"]);
    assert_eq!(queue.steers().len(), 1);
}

#[test]
fn the_queue_is_limited_in_count_and_in_bytes() {
    let mut full = QueueState::default();
    for _ in 0..MAX_MESSAGES {
        full.add(text("x"), Queue).unwrap();
    }
    assert_eq!(full.add(text("x"), Queue), Err(QueueError::Full));

    let mut large = QueueState::default();
    let half = "y".repeat(MAX_BYTES / 2);
    let first = large.add(text(&half), Queue).unwrap();
    assert_eq!(large.add(text(&half), Queue), Err(QueueError::TooLarge));
    let small = large.add(text("small"), Queue).unwrap();
    assert_eq!(
        large.edit(&small.id, text(&half), None),
        Err(QueueError::TooLarge)
    );
    // An edit counts the new size in place of the old one.
    large.edit(&first.id, text(&half), None).unwrap();
    assert_eq!(large.add(Vec::new(), Queue), Err(QueueError::Empty));
}

#[test]
fn an_edit_keeps_the_place_and_is_refused_on_an_outdated_text() {
    let mut queue = QueueState::default();
    let a = queue.add(text("a"), Queue).unwrap();
    let b = queue.add(text("b"), Queue).unwrap();
    assert_ne!(a.content_hash, b.content_hash);
    let edited = queue
        .edit(&a.id, text("a2"), Some(&a.content_hash))
        .unwrap();
    assert_eq!(words(&queue), ["a2", "b"]);
    assert_eq!(
        queue.edit(&a.id, text("a3"), Some(&a.content_hash)),
        Err(QueueError::Changed {
            id: a.id.clone(),
            content_hash: edited.content_hash.clone()
        })
    );
    assert_eq!(words(&queue), ["a2", "b"]);
}

#[test]
fn a_message_changed_or_removed_meanwhile_is_not_taken_and_a_taken_one_not_changed() {
    let mut queue = QueueState::default();
    let a = queue.add(text("a"), Queue).unwrap();
    let b = queue.add(text("b"), Queue).unwrap();
    let edited = queue.edit(&a.id, text("a2"), None).unwrap();
    assert!(!queue.take(&a), "not the content that was seen");
    queue.remove(&b.id).unwrap();
    assert!(!queue.take(&b));
    assert!(queue.take(&edited));
    assert!(!queue.take(&edited), "never twice");
    let taken = QueueError::Taken(a.id.clone());
    assert_eq!(queue.edit(&a.id, text("late"), None), Err(taken.clone()));
    assert_eq!(queue.remove(&a.id), Err(taken));
    let unknown = QueueError::Unknown("nobody".into());
    assert_eq!(queue.remove("nobody"), Err(unknown));
}

#[test]
fn a_turn_that_finished_or_reached_its_limit_lets_the_next_message_run() {
    use StopReason::*;
    for (reason, held) in [
        (EndTurn, None),
        (EmptyFinal, None),
        (Cancelled, Some(HoldReason::Cancelled)),
        (Error, Some(HoldReason::TurnFailed)),
        (Refusal, Some(HoldReason::TurnFailed)),
        (MaxTurns, None),
        (LengthError, None),
        (ContextOverflow, Some(HoldReason::TurnFailed)),
        (Interrupted, Some(HoldReason::Reloaded)),
    ] {
        let mut queue = QueueState::default();
        queue.add(text("next"), Queue).unwrap();
        queue.turn_ended(reason);
        assert_eq!(queue.held(), held, "{reason:?}");
        assert_eq!(queue.next().is_some(), held.is_none(), "{reason:?}");
        // A turn that ends normally does not end a hold; the user does.
        queue.turn_ended(EndTurn);
        assert_eq!(queue.held(), held, "{reason:?}");
        queue.resume();
        assert!(queue.next().is_some(), "{reason:?}");
    }
}

#[test]
fn an_empty_queue_is_never_held() {
    let mut queue = QueueState::default();
    queue.turn_ended(StopReason::Cancelled);
    assert_eq!(queue.held(), None);
    let a = queue.add(text("a"), Queue).unwrap();
    queue.hold(HoldReason::Cancelled);
    // The first reason stays.
    queue.hold(HoldReason::Reloaded);
    assert_eq!(queue.held(), Some(HoldReason::Cancelled));
    queue.remove(&a.id).unwrap();
    assert_eq!(queue.held(), None);
}

// ----- the safe point -----

/// Safe points whose messages arrive when the model has been asked `after` times.
struct Arrives {
    after: u64,
    model: Arc<ScriptModel>,
    waiting: Mutex<Vec<Steer>>,
    given: Mutex<Vec<String>>,
    refused: Mutex<Vec<(String, String)>>,
    records: bool,
    /// The history of every point, as roles.
    points: Mutex<Vec<Vec<String>>>,
}

impl Arrives {
    fn new(model: &Arc<ScriptModel>, after: u64, parts: Vec<Vec<MessagePart>>) -> Arc<Self> {
        let waiting = parts
            .into_iter()
            .enumerate()
            .map(|(n, parts)| Steer {
                id: format!("m{n}"),
                parts,
            })
            .collect();
        Arc::new(Self {
            after,
            model: model.clone(),
            waiting: Mutex::new(waiting),
            given: Mutex::default(),
            refused: Mutex::default(),
            records: true,
            points: Mutex::default(),
        })
    }
}

impl SafePoints for Arrives {
    fn waiting(&self) -> Vec<Steer> {
        let asked = &self.model.requests;
        if asked.load(std::sync::atomic::Ordering::SeqCst) < self.after {
            return Vec::new();
        }
        std::mem::take(&mut *self.waiting.lock())
    }
    fn reached(&self, point: SafePoint<'_>) -> Continue {
        crate::history_shape::check_tool_pairing(point.history).unwrap();
        self.points.lock().push(shape(point.history));
        self.refused.lock().extend(point.refused);
        for (id, message) in point.steers {
            self.given.lock().push(id);
            if self.records {
                point.history.push(message);
            }
        }
        Continue::On
    }
    fn calling(&self, _history: &mut Vec<ChatMessage>) {}
    fn rewritten(&self) {}
}

fn say(word: &str) -> Vec<MessagePart> {
    vec![MessagePart::text(word)]
}

async fn run(
    model: &Arc<ScriptModel>,
    points: Arc<dyn SafePoints>,
    config: RunnerConfig,
) -> crate::types::AgentResult {
    let config = RunnerConfig {
        safe_points: Some(points),
        ..config
    };
    CoreRunner::with_config(
        model.clone(),
        vec![FixedTool::new("look", true, "seen")],
        config.max_turns,
        Default::default(),
        config,
    )
    .run_with_source_data_cancellable(
        "steered".into(),
        None,
        "go".into(),
        Default::default(),
        None,
    )
    .await
    .unwrap()
}

fn two_calls() -> crate::types::ModelResponse {
    response(
        None,
        vec![call("1", "look", json!({})), call("2", "look", json!({}))],
    )
}

fn shape(history: &[ChatMessage]) -> Vec<String> {
    history
        .iter()
        .map(|m| match m.role.as_str() {
            "user" => format!("user:{}", m.text()),
            role => role.to_string(),
        })
        .collect()
}

#[tokio::test]
async fn a_steered_message_follows_all_results_of_the_step_and_precedes_the_next_request() {
    let model = ScriptModel::new(vec![two_calls()]);
    let steering = Arrives::new(&model, 1, vec![say("first"), say("second")]);
    let result = run(&model, steering.clone(), RunnerConfig::default()).await;
    assert_eq!(
        shape(&result.history),
        [
            "user:go",
            "assistant",
            "tool",
            "tool",
            "user:first",
            "user:second",
            "assistant"
        ]
    );
    assert_eq!(*steering.given.lock(), ["m0", "m1"]);
    // The model saw it in its second request (which the script model checks for pairing).
    let seen = model.seen.lock();
    assert!(!seen[0].history.contains("first"));
    assert!(seen[1].history.contains("first"));
}

#[tokio::test]
async fn a_message_sent_while_the_answer_was_written_makes_the_run_go_on() {
    let model = ScriptModel::new(vec![response(Some("one"), vec![])]);
    let steering = Arrives::new(&model, 1, vec![say("and two?")]);
    let result = run(&model, steering.clone(), RunnerConfig::default()).await;
    assert_eq!(
        shape(&result.history),
        ["user:go", "assistant", "user:and two?", "assistant"]
    );
    assert_eq!(result.content, "done");
    assert!(!model.seen.lock()[0].history.contains("two"));
    assert!(model.seen.lock()[1].history.contains("one"));
}

#[tokio::test]
async fn a_message_there_before_the_first_request_is_given_with_it() {
    let model = ScriptModel::new(vec![response(Some("one"), vec![])]);
    let steering = Arrives::new(&model, 0, vec![say("in French")]);
    let result = run(&model, steering.clone(), RunnerConfig::default()).await;
    let expected = ["user:go", "user:in French", "assistant"];
    assert_eq!(shape(&result.history), expected);
    assert!(model.seen.lock()[0].history.contains("French"));
}

#[tokio::test]
async fn an_answer_a_tool_gives_directly_ends_the_turn_and_a_message_still_waits() {
    struct Direct;
    #[async_trait::async_trait]
    impl ish_data_plane::tool_backend::ToolBackend for Direct {
        fn name(&self) -> &str {
            "answer"
        }
        fn description(&self) -> &str {
            "answers"
        }
        async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
            Ok("direct".into())
        }
        fn return_direct(&self) -> bool {
            true
        }
    }
    let model = ScriptModel::new(vec![response(None, vec![call("1", "answer", json!({}))])]);
    let steering = Arrives::new(&model, 1, vec![say("wait")]);
    let config = RunnerConfig {
        safe_points: Some(steering.clone()),
        ..RunnerConfig::default()
    };
    let runner = CoreRunner::with_config(
        model.clone(),
        vec![Arc::new(Direct)],
        8,
        Default::default(),
        config,
    );
    let result = runner.run("d".into(), None, "go".into()).await.unwrap();
    let expected = ["user:go", "assistant", "tool", "assistant"];
    assert_eq!(shape(&result.history), expected);
    assert_eq!(result.content, "direct");
    assert_eq!(steering.waiting.lock().len(), 1);
}

#[tokio::test]
async fn the_last_request_the_turn_limit_allows_takes_no_message() {
    let model = ScriptModel::new(vec![two_calls()]);
    let steering = Arrives::new(&model, 1, vec![say("late")]);
    let config = RunnerConfig {
        max_turns: 2,
        ..RunnerConfig::default()
    };
    run(&model, steering.clone(), config).await;
    assert_eq!(steering.waiting.lock().len(), 1);
    assert!(!model.seen.lock()[1].history.contains("late"));
}

#[tokio::test]
async fn the_history_is_handed_over_before_every_request() {
    let model = ScriptModel::new(vec![two_calls()]);
    let steering = Arrives::new(&model, 9, vec![]);
    run(&model, steering.clone(), RunnerConfig::default()).await;
    let points = steering.points.lock();
    let second = ["user:go", "assistant", "tool", "tool"].map(String::from);
    assert_eq!(*points, [vec!["user:go".to_string()], second.to_vec()]);
}

#[tokio::test]
async fn guardrails_and_image_checks_hold_for_a_steered_message_and_the_turn_goes_on() {
    let model = ScriptModel::new(vec![two_calls()]);
    let steering = Arrives::new(
        &model,
        1,
        vec![
            say("the forbidden word"),
            vec![MessagePart::image("image/png", "bm90IGFuIGltYWdl")],
            Vec::new(),
            say("fine"),
        ],
    );
    let config = RunnerConfig {
        guardrails: GuardrailStages {
            input: vec![GuardrailChecker::new(vec![], vec!["forbidden".into()])],
            ..GuardrailStages::default()
        },
        ..RunnerConfig::default()
    };
    let result = run(&model, steering.clone(), config).await;
    let shape = shape(&result.history);
    assert_eq!(shape[4..], ["user:fine", "assistant"], "{shape:?}");
    let refused = steering.refused.lock();
    let ids: Vec<&str> = refused.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["m0", "m1", "m2"], "{refused:?}");
    assert!(!model.seen.lock()[1].history.contains("forbidden"));
}

#[tokio::test]
async fn a_message_whose_delivery_is_not_recorded_is_not_given() {
    let model = ScriptModel::new(vec![two_calls()]);
    let steering = Arc::new(Arrives {
        records: false,
        ..Arc::into_inner(Arrives::new(&model, 1, vec![say("unrecorded")])).unwrap()
    });
    let result = run(&model, steering, RunnerConfig::default()).await;
    assert!(!shape(&result.history).contains(&"user:unrecorded".to_string()));
}

#[test]
fn an_id_is_known_for_as_long_as_the_session_is() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE ui_queue(session_id TEXT, message_id TEXT, position INTEGER, delivery TEXT, \
         parts_json TEXT, content_hash TEXT, state TEXT, created_ms INTEGER, origin_json TEXT);",
    )
    .unwrap();
    for n in 0..300 {
        conn.execute(
            "INSERT INTO ui_queue VALUES ('s', ?1, 0, 'queue', '[]', '', 'delivered', ?2, NULL)",
            rusqlite::params![format!("m{n}"), n],
        )
        .unwrap();
    }
    let mut queue = QueueState::default();
    super::queue::read_rows(&conn, "s", &mut queue).unwrap();
    let known =
        |queue: &mut QueueState, id: &str| matches!(queue.remove(id), Err(QueueError::Taken(_)));
    let next = queue.add(text("next"), Queue).unwrap();
    assert!(queue.take(&next));
    for n in 0..300 {
        assert!(known(&mut queue, &format!("m{n}")));
    }
    assert!(known(&mut queue, &next.id));
}

#[test]
fn the_record_of_messages_that_left_keeps_the_newest() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE ui_queue(session_id TEXT, message_id TEXT, position INTEGER, delivery TEXT, \
         parts_json TEXT, content_hash TEXT, state TEXT, created_ms INTEGER, origin_json TEXT, \
         PRIMARY KEY(session_id, message_id));",
    )
    .unwrap();
    let max = super::queue::MAX_LEFT;
    let mut queue = QueueState::default();
    let mut sent = Vec::new();
    for _ in 0..max + 2 {
        let message = queue.add(text("go"), Queue).unwrap();
        super::queue::write_rows(&conn, "s", &queue).unwrap();
        assert!(queue.take(&message));
        super::queue::write_rows(&conn, "s", &queue).unwrap();
        sent.push(message.id.clone());
    }
    let rows: usize = conn
        .query_row("SELECT COUNT(*) FROM ui_queue", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, max);
    let mut loaded = QueueState::default();
    super::queue::read_rows(&conn, "s", &mut loaded).unwrap();
    for queue in [&queue, &loaded] {
        assert!(queue.gone(&sent[0]).is_none() && queue.gone(&sent[1]).is_none());
        assert!(sent[2..].iter().all(|id| queue.gone(id).is_some()));
    }
}

/// The messages may be large, and the state is written at every step of a turn.
#[test]
fn only_the_rows_of_what_changed_are_written() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE ui_queue(session_id TEXT, message_id TEXT, position INTEGER, delivery TEXT, \
         parts_json TEXT, content_hash TEXT, state TEXT, created_ms INTEGER, origin_json TEXT, \
         PRIMARY KEY(session_id, message_id));",
    )
    .unwrap();
    let mut queue = QueueState::default();
    let [a, b] = ["a", "b"].map(|word| queue.add(text(word), Queue).unwrap());
    // The rows written, and how often a content was made JSON.
    let written = |queue: &QueueState| {
        let before = conn.total_changes();
        let made = super::queue::JSON_MADE.get();
        super::queue::write_rows(&conn, "s", queue).unwrap();
        let made = super::queue::JSON_MADE.get() - made;
        let mut stored = QueueState::default();
        super::queue::read_rows(&conn, "s", &mut stored).unwrap();
        assert_eq!(stored.messages(), queue.messages());
        let rows = conn.total_changes() - before;
        (rows, made)
    };
    assert_eq!((written(&queue), written(&queue)), ((2, 2), (0, 0)));
    let shared = queue.clone();
    assert!(Arc::ptr_eq(&shared.messages()[0], &queue.messages()[0]));
    queue.edit(&a.id, text("a2"), None).unwrap();
    assert_eq!((written(&queue), written(&queue)), ((1, 1), (0, 0)));
    // The same words of someone else.
    let edit = Edit {
        parts: Some(text("a2")),
        origin: Some(json!("bob")),
        ..Edit::default()
    };
    queue.change(&a.id, edit).unwrap();
    assert_eq!(written(&queue), (1, 1));
    // A move alone.
    let edit = Edit {
        position: Some(1),
        ..Edit::default()
    };
    queue.change(&a.id, edit).unwrap();
    // A place or a delivery alone is written without the content.
    assert_eq!(written(&queue), (2, 0));
    queue.set_delivery(&b.id, Steered).unwrap();
    assert_eq!(written(&queue), (1, 0));
    queue.remove(&b.id).unwrap();
    assert_eq!((written(&queue), written(&queue)), ((2, 0), (0, 0)));
}

/// SQLite reads a column that lies behind a large value through all of it.
#[test]
fn the_content_of_a_waiting_message_is_the_last_column_of_its_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    drop(super::store::SessionStore::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    let last: String = conn
        .query_row(
            "SELECT name FROM pragma_table_info('ui_queue') ORDER BY cid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(last, "parts_json");
}
