//! The operations on waiting messages, and the events that tell what happens to one.

use super::super::with_origin;
use super::*;
use ish_data_plane::events::{
    EnqueueRequest, EnqueueState, Enqueued, QueueView, QueuedChange, UiErrorCode,
};

const TIME: Duration = Duration::from_secs(20);

fn request(word: &str, delivery: Delivery, id: Option<&str>) -> EnqueueRequest {
    EnqueueRequest {
        parts: text(word),
        delivery,
        message_id: id.map(str::to_string),
    }
}

async fn enqueue(session: &Arc<Session>, word: &str, id: &str) -> Enqueued {
    let sent = session.enqueue(request(word, Delivery::Queue, Some(id)));
    tokio::time::timeout(TIME, sent).await.unwrap().unwrap()
}

async fn asked(model: &Script, times: usize) {
    tokio::time::timeout(TIME, async {
        while model.histories().len() < times {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the model is asked");
}

/// Every `queue_changed` in the log as `<message>: <change> <how>[ held]`.
fn told(world: &World, session: &Session) -> Vec<String> {
    let events = world.events(session);
    let line = |event: &CoreEvent| {
        let p = &event.payload;
        let member = |name: &str| p[name].as_str().map(|text| format!(" {text}"));
        let id = p["message_id"]
            .as_str()
            .or(p["message"]["message_id"].as_str());
        let way = p["message"]["delivery"].as_str();
        let mut line = format!("{}: {}", id.unwrap_or("-"), p["change"].as_str().unwrap());
        line.extend(way.map(|way| format!(" {way}")));
        line.extend(member("delivered_as"));
        line.extend(member("reason"));
        line.extend((p["held"] == true).then(|| " held".to_string()));
        line
    };
    let changes = events.iter().filter(|e| e.kind == "queue_changed");
    changes.map(line).collect()
}

fn ids(view: &QueueView) -> Vec<&str> {
    view.messages
        .iter()
        .map(|m| m.message_id.as_str())
        .collect()
}

fn code<T: std::fmt::Debug>(result: Result<T, UiError>) -> UiErrorCode {
    result.expect_err("refused").code
}

#[tokio::test]
async fn an_enqueued_message_starts_a_turn_or_waits_and_the_answer_says_which() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let go = model.hold(0);
    let first = enqueue(&session, "one", "m1").await;
    assert_eq!(first.state, EnqueueState::Started);
    assert_eq!((first.position, first.held), (None, false));
    asked(&model, 1).await;
    let second = enqueue(&session, "two", "m2").await;
    let third = enqueue(&session, "three", "m3").await;
    assert_eq!(second.state, EnqueueState::Waiting);
    assert_eq!((second.position, second.turn_id), (Some(0), None));
    assert_eq!(third.position, Some(1));
    assert_eq!(ids(&session.queue().unwrap()), ["m2", "m3"]);
    go.notify_one();
    world.quiet(&session, 3).await;
    assert_eq!(prompts(&world.events(&session)), ["one", "two", "three"]);
    let expected = [
        "m1: added queue",
        "m1: delivered prompt",
        "m2: added queue",
        "m3: added queue",
        "m2: delivered prompt",
        "m3: delivered prompt",
    ];
    assert_eq!(told(&world, &session), expected);

    // The turn names its message, the delivery names the turn, and both are one step.
    let events = world.events(&session);
    let starts = events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == "turn_start");
    let mut turns = Vec::new();
    for ((at, start), id) in starts.zip(["m1", "m2", "m3"]) {
        assert_eq!(start.payload["source"], "queue");
        assert_eq!(start.payload["message_id"], id);
        let delivered = &events[at - 1].payload;
        assert_eq!(delivered["message_id"], id);
        assert_eq!(delivered["turn_id"], start.payload["turn_id"]);
        turns.push(start.payload["turn_id"].as_str().unwrap().to_string());
    }
    assert_eq!(first.turn_id.as_ref(), turns.first());
    prompt(&session, "direct").await;
    let events = world.events(&session);
    let start = events.iter().rfind(|e| e.kind == "turn_start").unwrap();
    assert_eq!(start.payload["source"], "prompt");
    assert!(start.payload.get("message_id").is_none());
}

#[tokio::test]
async fn waiting_messages_are_changed_moved_and_removed_and_each_change_is_told() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let go = model.hold(0);
    let _turn = session.prompt(text("go")).await.unwrap();
    asked(&model, 1).await;
    for id in ["a", "b", "c"] {
        enqueue(&session, id, id).await;
    }
    let change = |parts: Option<&str>, delivery, position| QueuedChange {
        parts: parts.map(text),
        delivery,
        position,
    };
    let update = |id: &'static str, change| session.update_queued(id, change);
    let moved = update("c", change(Some("c2"), None, Some(0)))
        .await
        .unwrap();
    assert_eq!((moved.position, &moved.parts), (0, &text("c2")));
    let steer = Some(Delivery::Steer);
    let steered = update("b", change(None, steer, None)).await.unwrap();
    assert_eq!((steered.position, steered.delivery), (0, Delivery::Steer));
    // It stays behind the steered ones, and in the list.
    let moved = update("c", change(None, None, Some(0))).await.unwrap();
    assert_eq!(moved.position, 1);
    let moved = update("c", change(None, None, Some(99))).await.unwrap();
    assert_eq!(moved.position, 2);
    assert_eq!(ids(&session.queue().unwrap()), ["b", "a", "c"]);
    let empty = update(
        "a",
        QueuedChange {
            parts: Some(vec![]),
            ..change(None, None, None)
        },
    );
    assert_eq!(code(empty.await), UiErrorCode::InvalidArgument);
    session.remove_queued("a").unwrap();
    let gone = [
        code(session.remove_queued("a")),
        code(update("a", change(Some("x"), None, None)).await),
        code(session.remove_queued("never")),
    ];
    assert_eq!(gone, [UiErrorCode::ItemNotFound; 3]);
    let expected = [
        "a: added queue",
        "b: added queue",
        "c: added queue",
        "c: updated queue",
        "b: updated steer",
        "c: updated queue",
        "a: removed",
    ];
    assert_eq!(told(&world, &session), expected);
    // What is told is what is stored, with a second session beside it untouched.
    let (after, _dir) = world.crashed();
    let other = world.session().await;
    assert!(other.queue().unwrap().messages.is_empty());
    go.notify_one();
    let loaded = after
        .load_session(session.id(), None)
        .await
        .unwrap()
        .session;
    let view = loaded.queue().unwrap();
    assert_eq!(ids(&view), ["b", "c"]);
    assert_eq!((view.held, view.reason), (true, Some(HoldReason::Reloaded)));
    assert_eq!(view.messages[1].parts, text("c2"));
    assert_eq!(view.messages[0].delivery, Delivery::Queue);
    let log = after.stored_events(session.id(), 0).unwrap();
    let last: Vec<&CoreEvent> = log.iter().filter(|e| e.kind == "queue_changed").collect();
    let last = &last[last.len() - 2..];
    assert_eq!(last[0].payload["message"]["delivery"], "queue");
    assert_eq!(last[1].payload["change"], "held");
    assert_eq!(last[1].payload["reason"], "reloaded");
    world.quiet(&session, 2).await;
}

#[tokio::test]
async fn a_held_queue_goes_on_when_it_is_resumed() {
    let model = Script::play(vec![down()]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let nothing = session.resume_queue().await.unwrap();
    assert_eq!((nothing.held, nothing.turn_id), (false, None));
    let queued = session.clone();
    model.during(0, move || add(&queued, "later", Delivery::Queue));
    prompt(&session, "fails").await;
    let view = session.queue().unwrap();
    assert_eq!(
        (view.held, view.reason),
        (true, Some(HoldReason::TurnFailed))
    );
    let waits = enqueue(&session, "behind", "m").await;
    assert_eq!((waits.state, waits.held), (EnqueueState::Waiting, true));
    let resumed = session.resume_queue();
    let resumed = tokio::time::timeout(TIME, resumed).await.unwrap().unwrap();
    assert!(!resumed.held);
    world.quiet(&session, 3).await;
    let events = world.events(&session);
    let starts: Vec<&CoreEvent> = events.iter().filter(|e| e.kind == "turn_start").collect();
    assert_eq!(resumed.turn_id.as_deref(), starts[1].payload_str("turn_id"));
    let hold: Vec<(&Value, usize)> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| ["held", "released"].contains(&e.payload_str("change").unwrap_or("")))
        .map(|(at, e)| (&e.payload["held"], at))
        .collect();
    assert_eq!(hold.len(), 2);
    assert_eq!((hold[0].0, hold[1].0), (&json!(true), &json!(false)));
    // Whoever reads one turn to its end learns of the hold.
    assert_eq!(events[hold[0].1 + 1].kind, "turn_end");
}

#[tokio::test]
async fn a_message_sent_again_is_answered_and_not_added_whatever_became_of_it() {
    let model = Script::play(vec![looks("1")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let first = enqueue(&session, "one", "m1").await;
    world.quiet(&session, 1).await;
    session.close().await;
    let load = || async { world.host.load_session(session.id(), None).await.unwrap() };
    let session = load().await.session;
    let written = world.events(&session).len();
    let again = enqueue(&session, "one", "m1").await;
    assert_eq!((again.state, again.turn_id), (first.state, first.turn_id));
    let other = session.enqueue(request("other", Delivery::Queue, Some("m1")));
    assert_eq!(code(other.await), UiErrorCode::Conflict);

    session
        .change_queue(|queue| {
            let added = queue.send(NewMessage {
                id: Some("m2".into()),
                ..message(text("two"))
            });
            queue.hold(HoldReason::Cancelled);
            added
        })
        .unwrap();
    session.remove_queued("m2").unwrap();
    let before = world.events(&session).len();
    assert!(before > written);
    let again = enqueue(&session, "two", "m2").await;
    assert_eq!((again.state, again.position), (EnqueueState::Waiting, None));
    for id in ["", "a b", "ä", &"x".repeat(129)] {
        let refused = session
            .enqueue(request("x", Delivery::Queue, Some(id)))
            .await;
        assert_eq!(code(refused), UiErrorCode::InvalidArgument, "{id}");
    }
    let empty = EnqueueRequest {
        parts: vec![],
        ..request("", Delivery::Queue, None)
    };
    assert_eq!(
        code(session.enqueue(empty).await),
        UiErrorCode::InvalidArgument
    );
    assert_eq!(world.events(&session).len(), before, "nothing was written");
    // What is left of a message is its id: nothing it said.
    let conn = rusqlite::Connection::open(&world.path).unwrap();
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM ui_queue WHERE parts_json='[]'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 2);
}

#[tokio::test]
async fn a_message_the_input_check_refuses_leaves_as_blocked() {
    let model = Script::play(vec![looks("1"), says("one")]);
    let world = World::new(&model, guarded());
    let session = world.session().await;
    let refused = session.enqueue(request("a forbidden word", Delivery::Queue, Some("m0")));
    let refused = tokio::time::timeout(TIME, refused).await.unwrap();
    assert_eq!(code(refused), UiErrorCode::InvalidArgument);
    assert!(!session.turn_running());
    let steered = session.clone();
    model.during(0, move || {
        for (id, word, delivery) in [
            ("m1", "forbidden", Delivery::Steer),
            ("m2", "fine", Delivery::Steer),
            ("m3", "forbidden too", Delivery::Queue),
        ] {
            let new = NewMessage {
                id: Some(id.into()),
                delivery,
                ..message(text(word))
            };
            steered.change_queue(|queue| queue.send(new)).unwrap();
        }
    });
    prompt(&session, "go").await;
    world.quiet(&session, 1).await;
    let expected = ["user:go", "assistant", "tool", "user:fine", "assistant"];
    assert_eq!(shape(&session.history()), expected);
    let expected = [
        "m0: added queue",
        "m0: removed blocked",
        "m1: added steer",
        "m2: added steer",
        "m3: added queue",
        "m1: removed blocked",
        "m2: delivered steer",
        "m3: removed blocked",
    ];
    let until = tokio::time::timeout(TIME, async {
        while told(&world, &session).len() < expected.len() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    until.await.unwrap();
    assert_eq!(told(&world, &session), expected);
    let events = world.events(&session);
    let start = events.iter().find(|e| e.kind == "turn_start").unwrap();
    let steer = events
        .iter()
        .find(|e| e.payload["delivered_as"] == "steer")
        .unwrap();
    assert_eq!(steer.payload["turn_id"], start.payload["turn_id"]);
}

#[tokio::test]
async fn a_steer_too_late_for_its_turn_is_queued_and_that_is_told() {
    // The last request the turn limit allows takes no message any more.
    let model = Script::play(vec![looks("1"), looks("2")]);
    let config = RunnerConfig {
        max_turns: 2,
        ..RunnerConfig::default()
    };
    let world = World::new(&model, config);
    let session = world.session().await;
    let steered = session.clone();
    model.during(1, move || {
        let new = NewMessage {
            id: Some("m".into()),
            delivery: Delivery::Steer,
            ..message(text("late"))
        };
        steered.change_queue(|queue| queue.send(new)).unwrap();
    });
    prompt(&session, "go").await;
    // A turn that reached a limit does not hold the queue.
    world.quiet(&session, 2).await;
    assert_eq!(prompts(&world.events(&session)), ["go", "late"]);
    let expected = ["m: added steer", "m: updated queue", "m: delivered prompt"];
    assert_eq!(told(&world, &session), expected);
    // Without a turn it is queued from the start.
    let now = session.enqueue(request("now", Delivery::Steer, Some("n")));
    assert_eq!(now.await.unwrap().state, EnqueueState::Started);
    assert_eq!(told(&world, &session)[3], "n: added queue");
    world.quiet(&session, 3).await;
}

/// A turn runs with what the one who sent its message may use, also when it is built again.
#[tokio::test]
async fn each_turn_is_built_for_the_one_who_sent_its_message() {
    let model = Script::play(vec![looks("1")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let (ann, bob) = (json!({"who": "ann"}), json!({"who": "bob"}));
    let send = |who: &Value, word: &str| {
        let request = request(word, Delivery::Steer, Some(word));
        let (who, session) = (who.clone(), session.clone());
        async move { with_origin(who, session.enqueue(request)).await.unwrap() }
    };
    let go = model.hold(0);
    let turn = with_origin(ann.clone(), session.prompt(text("go")));
    let turn = turn.await.unwrap();
    asked(&model, 1).await;
    // Only her own message goes into her turn; his is queued, and the events say so.
    send(&bob, "b").await;
    send(&ann, "a").await;
    let steer = QueuedChange {
        delivery: Some(Delivery::Steer),
        ..QueuedChange::default()
    };
    let moved = session.update_queued("b", steer).await.unwrap();
    assert_eq!(moved.delivery, Delivery::Queue);
    // What somebody else writes into her message is not hers.
    send(&ann, "c").await;
    let words = QueuedChange {
        parts: Some(text("c, says bob")),
        ..QueuedChange::default()
    };
    let changed = with_origin(bob.clone(), session.update_queued("c", words));
    assert_eq!(changed.await.unwrap().delivery, Delivery::Queue);
    let senders = |session: &Session| -> Vec<Option<Value>> {
        let state = session.state.lock();
        let messages = state.queue.messages().iter();
        messages.map(|m| m.origin.clone()).collect()
    };
    let expected = [Some(ann.clone()), Some(bob.clone()), Some(bob.clone())];
    assert_eq!(senders(&session), expected);
    session.remove_queued("c").unwrap();
    // Not even one that stands in the list as steered.
    let forced = session.change_queue(|queue| queue.set_delivery("b", Delivery::Steer));
    assert_eq!(forced.unwrap().delivery, Delivery::Steer);
    let (after, _dir) = world.crashed();
    let again = session.clone();
    model.replies.lock().push((None, looks("2")));
    model.during(1, move || again.rebuild_turn());
    go.notify_one();
    drop(turn);
    world.quiet(&session, 2).await;
    assert_eq!(prompts(&world.events(&session)), ["go", "b"]);
    assert!(shape(&session.history()).contains(&"user:a".to_string()));
    let origins = world.factory.origins.lock().clone();
    // (The second one is asked what to hide in his message.)
    let (hers, his) = (Some(ann), Some(bob.clone()));
    assert_eq!(origins, [hers.clone(), his.clone(), hers, his]);

    // It is stored with the message.
    world.factory.origins.lock().clear();
    let loaded = after.load_session(session.id(), None).await.unwrap();
    loaded.session.resume_queue().await.unwrap();
    tokio::time::timeout(TIME, async {
        while world.factory.origins.lock().len() < 2 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("both run");
    // Hers came too late for the turn that was cut, and runs as her own.
    let origins = world.factory.origins.lock().clone();
    assert_eq!(origins, [Some(json!({"who": "ann"})), Some(bob)]);
}

#[tokio::test]
async fn a_message_sent_before_any_turn_is_stored_masked() {
    let model = Script::play(vec![]);
    let config = RunnerConfig {
        secret_masker: Some(SecretMasker::new(vec!["swordfish".into()])),
        ..RunnerConfig::default()
    };
    let world = World::new(&model, config);
    let session = world.session().await;
    session
        .change_queue(|queue| {
            let added = queue.add(text("x"), Delivery::Queue);
            queue.hold(HoldReason::Cancelled);
            added
        })
        .unwrap();
    enqueue(&session, "the word is swordfish", "m").await;
    let parts = Some(text("swordfish too"));
    let change = QueuedChange {
        parts,
        ..QueuedChange::default()
    };
    session.update_queued("m", change).await.unwrap();
    let words = waiting(&session).join(" ");
    assert!(words.contains(" too") && !words.contains("swordfish"));
    let log = json!(world
        .events(&session)
        .iter()
        .map(|e| &e.payload)
        .collect::<Vec<_>>());
    assert!(log.to_string().contains("the word is ") && !log.to_string().contains("swordfish"));
}

/// The store refuses the start of the turn: whoever waits for it hears why, and does not wait on.
#[tokio::test]
async fn a_turn_whose_start_is_not_stored_is_answered_with_the_failure() {
    for resumed in [false, true] {
        let model = Script::play(vec![]);
        let world = World::new(&model, RunnerConfig::default());
        let session = world.session().await;
        if resumed {
            let held = session.change_queue(|queue| {
                let sent = queue.send(message(text("one")));
                queue.hold(HoldReason::Cancelled);
                sent
            });
            held.unwrap();
        }
        world.host.store().execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON ui_events WHEN NEW.kind='turn_start' \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        );
        let answer = async {
            if resumed {
                session.resume_queue().await.map(drop)
            } else {
                let sent = request("one", Delivery::Queue, Some("m1"));
                session.enqueue(sent).await.map(drop)
            }
        };
        let answer = tokio::time::timeout(TIME, answer).await;
        let error = answer.expect("it is answered").unwrap_err();
        assert!(error.message.contains("disk full"), "{error:?}");
        assert_eq!(model.histories().len(), 0);
    }
}

/// Two clients send at the same instant: one message begins a turn, the other waits for its own, and
/// each turn is built for the one who sent it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_senders_at_the_same_instant_each_get_their_own_turn() {
    for _ in 0..20 {
        let model = Script::play(vec![says("one"), says("two")]);
        let world = World::new(&model, RunnerConfig::default());
        world
            .factory
            .name_sender
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let session = world.session().await;
        let start = Arc::new(tokio::sync::Barrier::new(2));
        let send = |who: &'static str| {
            let (session, start) = (session.clone(), start.clone());
            tokio::spawn(async move {
                start.wait().await;
                let sent = session.enqueue(request(who, Delivery::Steer, Some(who)));
                with_origin(json!({"who": who}), sent).await.unwrap()
            })
        };
        let (ann, bob) = (send("ann"), send("bob"));
        let (ann, bob) = (ann.await.unwrap(), bob.await.unwrap());
        world.quiet(&session, 2).await;
        assert!([ann.state, bob.state].contains(&EnqueueState::Started));
        let events = world.events(&session);
        let starts: Vec<&CoreEvent> = events.iter().filter(|e| e.kind == "turn_start").collect();
        let ran: Vec<&str> = starts
            .iter()
            .map(|e| e.payload["message_id"].as_str().unwrap())
            .collect();
        assert!(ran == ["ann", "bob"] || ran == ["bob", "ann"], "{ran:?}");
        // the request of each turn is from the agent built for its own sender, in the order of the turns
        let requests = model.histories();
        assert_eq!(requests.len(), 2);
        let told: Vec<Vec<String>> = model
            .tool_lists()
            .into_iter()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool.strip_prefix("sent_by_").map(String::from))
                    .collect()
            })
            .collect();
        assert_eq!(told, [[ran[0]], [ran[1]]], "{ran:?}");
        // the conversation keeps the system prompt it began with
        for request in &requests {
            let prompt = format!("You are here, sent by {}.", ran[0]);
            assert!(request.contains(&prompt), "{request}");
        }
        assert_eq!(shape(&session.history()).len(), 4);
    }
}

/// What a search of the sessions finds, by session.
async fn found(world: &World, word: &str) -> usize {
    let ask = ish_data_plane::events::SearchRequest {
        query: word.into(),
        ..Default::default()
    };
    world.host.search(ask).await.unwrap().results.len()
}

/// A message that waits is in no turn: the search does not find it, and a copy of the session does
/// not take it. Once its turn starts it is found.
#[tokio::test]
async fn a_waiting_message_is_not_searched_and_not_copied() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let go = model.hold(0);
    enqueue(&session, "first", "m1").await;
    asked(&model, 1).await;
    enqueue(&session, "zebra", "m2").await;
    assert_eq!(found(&world, "zebra").await, 0);

    let copy = world
        .host
        .fork(session.id(), None)
        .await
        .unwrap()
        .session_id;
    assert_eq!(ids(&session.queue().unwrap()), ["m2"]);
    let loaded = world.host.load_session(&copy, None).await.unwrap().session;
    assert!(ids(&loaded.queue().unwrap()).is_empty());
    assert!(!loaded.queue().unwrap().held);

    go.notify_one();
    world.quiet(&session, 2).await;
    assert_eq!(found(&world, "zebra").await, 1);
    let prompts = prompts(&world.events(&loaded));
    assert!(!prompts.contains(&"zebra".to_string()), "{prompts:?}");
}

/// The first message of a session gives it its title once, also when it came through the queue.
#[tokio::test]
async fn a_first_message_from_the_queue_names_the_session_once() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let go = model.hold(0);
    enqueue(&session, "Port the parser", "m1").await;
    asked(&model, 1).await;
    enqueue(&session, "Then the lexer", "m2").await;
    go.notify_one();
    world.quiet(&session, 2).await;
    let events = world.events(&session);
    let titles: Vec<_> = (events.iter())
        .filter(|e| e.kind == "session_info_changed")
        .map(|e| e.payload["title"].clone())
        .collect();
    assert_eq!(titles, ["Port the parser"]);
}

/// The waiting messages and the hold, as a client builds them from the log.
fn told_queue(events: &[CoreEvent]) -> (Vec<String>, bool) {
    let (mut waiting, mut held) = (Vec::new(), false);
    for event in events.iter().filter(|e| e.kind == "queue_changed") {
        let p = &event.payload;
        let id = p["message_id"].as_str().map(str::to_string);
        match (p["change"].as_str().unwrap(), id) {
            ("added", Some(id)) => waiting.push(id),
            ("delivered" | "removed", Some(id)) => waiting.retain(|w| *w != id),
            _ => {}
        }
        held = p["held"].as_bool().unwrap();
    }
    (waiting, held)
}

/// A copy of an idle session with waiting messages and a held queue tells of neither: its log, read
/// as a client reads it, agrees with its queue, also after a load.
#[tokio::test]
async fn a_copys_log_tells_of_no_message_that_waits_in_the_source() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let _go = model.hold(1);
    enqueue(&session, "first", "m1").await;
    world.quiet(&session, 1).await;
    enqueue(&session, "second", "m2").await;
    asked(&model, 2).await;
    enqueue(&session, "third", "m3").await;
    enqueue(&session, "fourth", "m4").await;
    session.cancel();
    world.quiet(&session, 2).await;
    let queue = session.queue().unwrap();
    assert_eq!((ids(&queue), queue.held), (vec!["m3", "m4"], true));
    let source = world.events(&session);
    assert_eq!(told_queue(&source), (vec!["m3".into(), "m4".into()], true));

    let id = world
        .host
        .fork(session.id(), None)
        .await
        .unwrap()
        .session_id;
    let copy = world.host.load_session(&id, None).await.unwrap().session;
    let queue = copy.queue().unwrap();
    assert!(ids(&queue).is_empty() && !queue.held);
    let events = world.events(&copy);
    assert_eq!(
        told_queue(&events),
        (Vec::<String>::new(), false),
        "{events:?}"
    );
    let text = format!("{events:?}");
    assert!(
        !text.contains("third") && !text.contains("fourth"),
        "{text}"
    );
    // what was delivered is told as before
    assert_eq!(prompts(&events), ["first", "second"]);
    let delivered = |e: &&CoreEvent| e.payload["change"] == "delivered";
    assert_eq!(events.iter().filter(delivered).count(), 2);
}

/// A delete takes the waiting messages of the session with it, rows and all.
#[tokio::test]
async fn a_deleted_session_leaves_no_row_of_its_queue() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    let _go = model.hold(0);
    enqueue(&session, "first", "m1").await;
    asked(&model, 1).await;
    enqueue(&session, "second", "m2").await;
    let conn = rusqlite::Connection::open(&world.path).unwrap();
    let rows = || -> i64 {
        let count = "SELECT COUNT(*) FROM ui_queue WHERE session_id=?1";
        conn.query_row(count, [session.id()], |r| r.get(0)).unwrap()
    };
    assert_eq!(rows(), 2);
    world.host.delete_session(session.id()).await.unwrap();
    assert_eq!(rows(), 0);
}
