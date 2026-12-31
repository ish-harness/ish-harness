//! Questions and plans in a session: asked, answered and stored; and what a turn that is built again,
//! or cannot be read, goes on with.

use super::*;
use ish_data_plane::events::{
    Mode, PlanAnswer, PlanDecision, PlanOutcome, PlanReason, PlanState, QuestionAnswer,
    QuestionOutcome, SessionPlan, SettingsChange, UiErrorCode,
};

const TIME: Duration = Duration::from_secs(20);

async fn asking(world: &World, mode: &str) -> Arc<Session> {
    let options = SessionOptions {
        mode: Some(mode.into()),
        settings: SettingsChange {
            interactive: Some(true),
            ..SettingsChange::default()
        },
        ..SessionOptions::default()
    };
    world.host.start_session(options).await.unwrap()
}

/// The payload of the `nth` event of `kind`, once it is there.
async fn event(world: &World, session: &Session, kind: &str, nth: usize) -> Value {
    tokio::time::timeout(TIME, async {
        loop {
            let events = world.events(session);
            if let Some(event) = events.iter().filter(|e| e.kind == kind).nth(nth) {
                return event.payload.clone();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind}"))
}

fn id(payload: &Value) -> String {
    payload["request_id"].as_str().unwrap().to_string()
}

fn asks(id: &str) -> Reply {
    let options = json!([{"label": "red"}, {"label": "swordfish blue"}]);
    let question = json!({"question": "Which?", "options": options, "multiple": true});
    Ok(response(None, vec![call(id, "ask_user", question)]))
}

fn presents(id: &str, plan: &str) -> Reply {
    let plan = json!({"plan": plan});
    Ok(response(None, vec![call(id, "present_plan", plan)]))
}

fn chosen(ids: &[&str], text: Option<&str>) -> QuestionAnswer {
    QuestionAnswer {
        selected: Some(ids.iter().map(|id| id.to_string()).collect()),
        text: text.map(str::to_string),
        declined: None,
    }
}

fn decides(decision: PlanDecision, mode: Option<Mode>, text: Option<&str>) -> PlanAnswer {
    PlanAnswer {
        decision,
        mode,
        text: text.map(str::to_string),
    }
}

fn plan_of(session: &Session) -> SessionPlan {
    session.state.lock().plan.clone().expect("a plan is stored")
}

fn hiding(secret: &str) -> RunnerConfig {
    RunnerConfig {
        secret_masker: Some(SecretMasker::new(vec![secret.into()])),
        ..RunnerConfig::default()
    }
}

#[tokio::test]
async fn two_sessions_ask_at_once_and_each_takes_its_own_answer() {
    let model = Script::play(vec![asks("1"), asks("1"), says("ok"), says("ok")]);
    let world = World::new(&model, hiding("swordfish"));
    let (a, b) = (asking(&world, "auto").await, asking(&world, "auto").await);
    let turns = (
        a.prompt(text("go")).await.unwrap(),
        b.prompt(text("go")).await.unwrap(),
    );
    let of_a = event(&world, &a, "question_requested", 0).await;
    let of_b = event(&world, &b, "question_requested", 0).await;
    assert_eq!(of_a["tool_call_id"], "1");
    assert_eq!(of_a["options"][1]["id"], "o2");
    let shown = world.host.info(a.id()).unwrap().pending.questions;
    assert_eq!(shown, std::slice::from_ref(&of_a));
    assert!(!of_a.to_string().contains("swordfish"), "{of_a}");

    // Neither the other session nor the other operation knows it, and a wrong answer keeps it.
    let yes = || chosen(&["o2"], Some("not swordfish"));
    let refused = |error: UiError| (error.code, error.details["kind"].clone());
    let missing = b.answer_question(&id(&of_a), yes()).unwrap_err();
    let expected = (UiErrorCode::ItemNotFound, json!("question"));
    assert_eq!(refused(missing), expected);
    let plan = decides(PlanDecision::Rejected, None, None);
    let missing = a.answer_plan(&id(&of_a), plan).unwrap_err();
    assert_eq!(refused(missing), (UiErrorCode::ItemNotFound, json!("plan")));
    let both = QuestionAnswer {
        declined: Some(true),
        ..yes()
    };
    for wrong in [both, chosen(&["o9"], None), QuestionAnswer::default()] {
        let error = a.answer_question(&id(&of_a), wrong).unwrap_err();
        assert_eq!(error.code, UiErrorCode::InvalidArgument);
    }
    let answered = a.answer_question(&id(&of_a), yes()).unwrap();
    assert_eq!(answered, QuestionOutcome::Answered);
    assert!(a.answer_question(&id(&of_a), yes()).is_err(), "once");
    let declined = QuestionAnswer {
        declined: Some(true),
        ..QuestionAnswer::default()
    };
    let declined = b.answer_question(&id(&of_b), declined).unwrap();
    assert_eq!(declined, QuestionOutcome::Declined);
    world.quiet(&a, 1).await;
    world.quiet(&b, 1).await;
    drop(turns);

    let resolved = event(&world, &a, "question_resolved", 0).await;
    assert_eq!(resolved["outcome"], "answered");
    assert_eq!(resolved["selected"], json!(["o2"]));
    let resolved = event(&world, &b, "question_resolved", 0).await;
    assert_eq!(resolved["outcome"], "declined");
    let of = |session: &Session| json!(session.history()).to_string();
    assert!(of(&a).contains("The user chose:"), "{}", of(&a));
    assert!(of(&b).contains("chose not to answer"), "{}", of(&b));
    let stored = json!(world.events(&a)).to_string() + &of(&a);
    assert!(!stored.contains("swordfish"), "{stored}");
}

#[tokio::test]
async fn a_session_nobody_answers_offers_no_question_and_no_plan() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let offered = |at: usize| model.seen.lock()[at].tools.clone();
    let headless = world.session().await;
    headless.set_mode("plan").unwrap();
    prompt(&headless, "go").await;
    assert_eq!(offered(0), ["look"]);
    let session = asking(&world, "plan").await;
    prompt(&session, "go").await;
    assert_eq!(offered(1), ["ask_user", "look", "present_plan"]);
    // A client without forms still decides on a plan: that is a permission request to it.
    session.attach_client(false);
    prompt(&session, "go").await;
    assert_eq!(offered(2), ["look", "present_plan"]);
    let forms = session.attach_client(true);
    session.set_mode("auto").unwrap();
    // One client that shows forms is enough, whoever came last.
    session.attach_client(false);
    prompt(&session, "go").await;
    assert_eq!(offered(3), ["ask_user", "look", "write"]);
    session.detach_client(forms);
    prompt(&session, "go").await;
    assert_eq!(offered(4), ["look", "write"]);
    // With no client attached, whoever holds the session is asked again.
    for client in 1..=3 {
        session.detach_client(client);
    }
    prompt(&session, "go").await;
    assert_eq!(offered(5), ["ask_user", "look", "write"]);
}

/// The last client that shows forms leaves: its question ends unanswered, and the turn goes on.
#[tokio::test]
async fn a_question_ends_when_the_last_client_that_shows_forms_leaves() {
    let model = Script::play(vec![asks("1"), says("done")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = asking(&world, "auto").await;
    let clients = [true, false, true].map(|forms| session.attach_client(forms));
    let turn = session.prompt(text("go")).await.unwrap();
    event(&world, &session, "question_requested", 0).await;
    assert!(session.detach_client(clients[0]));
    assert_eq!(session.open_requests().len(), 1, "another one can answer");
    assert!(session.detach_client(clients[2]));
    let resolved = event(&world, &session, "question_resolved", 0).await;
    assert_eq!(resolved["outcome"], "cancelled");
    world.quiet(&session, 1).await;
    drop(turn);
    let end = world.events(&session).pop().unwrap();
    assert_eq!(end.payload["stop_reason"], "end_turn");
    assert!(!session.detach_client(clients[1]), "none is left");
}

#[tokio::test]
async fn an_approved_plan_goes_on_as_the_same_turn_in_the_mode_the_user_chose() {
    let model = Script::play(vec![
        presents("1", "1. look"),
        presents("2", "1. write with swordfish"),
        writes("3"),
        says("written"),
    ]);
    // Reasoning with a secret in it is not stored, and goes back to its provider all the same.
    *model.thinks.lock() = vec![(1, vec!["I use swordfish"])];
    let world = World::new(&model, hiding("swordfish"));
    let session = asking(&world, "plan").await;
    session.state.lock().config.insert("size".into(), json!(1));
    let turn = session.prompt(text("go")).await.unwrap();
    let first = event(&world, &session, "plan_presented", 0).await;
    assert_eq!(
        (&first["revision"], &first["text"]),
        (&json!(1), &json!("1. look"))
    );
    assert_eq!(plan_of(&session).state, PlanState::Presented);
    let wrong = decides(PlanDecision::Approved, Some(Mode::Readonly), None);
    let error = session.answer_plan(&id(&first), wrong).unwrap_err();
    assert_eq!(error.code, UiErrorCode::InvalidArgument);
    let changes = decides(PlanDecision::ChangesRequested, None, Some("write it"));
    let outcome = session.answer_plan(&id(&first), changes).unwrap();
    assert_eq!(outcome, PlanOutcome::ChangesRequested);

    let second = event(&world, &session, "plan_presented", 1).await;
    assert_eq!(second["revision"], 2);
    // What is set meanwhile is for the next turn.
    session.state.lock().config.insert("size".into(), json!(2));
    let approved = decides(PlanDecision::Approved, Some(Mode::Auto), None);
    let outcome = session.answer_plan(&id(&second), approved).unwrap();
    assert_eq!(outcome, PlanOutcome::Approved);
    world.quiet(&session, 1).await;
    drop(turn);

    let plan = plan_of(&session);
    assert_eq!(
        (plan.state, plan.mode),
        (PlanState::Approved, Some(Mode::Auto))
    );
    assert_eq!((plan.revision, plan.request_id), (2, id(&second)));
    let kinds: Vec<String> = world.events(&session).into_iter().map(|e| e.kind).collect();
    let at = |kind: &str| kinds.iter().rposition(|k| k == kind).unwrap();
    assert_eq!(at("mode_changed"), at("plan_resolved") + 1);
    let changed = event(&world, &session, "mode_changed", 0).await;
    assert_eq!(changed, json!({"mode": "auto", "reason": "plan_approved"}));
    assert_eq!(*world.factory.built.lock(), ["plan", "auto"]);
    assert_eq!(
        *world.factory.sizes.lock(),
        [Some(json!(1)), Some(json!(1))]
    );
    let seen = model.seen.lock().clone();
    assert!(!seen[1].tools.contains(&"write".into()));
    assert!(
        seen[2].tools.contains(&"write".into()),
        "{:?}",
        seen[2].tools
    );
    assert!(
        seen[2].history.contains("I use swordfish"),
        "{}",
        seen[2].history
    );
    // Marked, so that no other provider of a cascade gets it.
    assert!(seen[2].history.contains("\"holds_secret\":true"));
    let stored = json!(world.events(&session)).to_string()
        + &json!(session.history()).to_string()
        + &json!(plan_of(&session)).to_string();
    assert!(!stored.contains("swordfish"), "{stored}");

    // It is there after a restart; what comes after it is another plan.
    let (after, _dir) = world.crashed();
    let loaded = after
        .load_session(session.id(), None)
        .await
        .unwrap()
        .session;
    assert_eq!(plan_of(&loaded), plan_of(&session));
    assert_eq!(loaded.mode(), Mode::Auto);
    model.replies.lock().push((None, presents("4", "more")));
    loaded.set_mode("plan").unwrap();
    let _turn = loaded.prompt(text("on")).await.unwrap();
    tokio::time::timeout(TIME, async {
        while plan_of(&loaded).state != PlanState::Presented {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(plan_of(&loaded).revision, 1);
    loaded.cancel();
}

#[tokio::test]
async fn a_rejected_plan_ends_the_turn_in_plan_mode() {
    let model = Script::play(vec![presents("1", "1. look"), writes("2")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = asking(&world, "plan").await;
    let turn = session.prompt(text("go")).await.unwrap();
    let asked = event(&world, &session, "plan_presented", 0).await;
    let answer = decides(PlanDecision::Rejected, None, Some("never mind"));
    session.answer_plan(&id(&asked), answer).unwrap();
    world.quiet(&session, 1).await;
    drop(turn);
    assert_eq!(model.seen.lock().len(), 1, "the model is not asked again");
    assert_eq!(session.mode(), Mode::Plan);
    assert_eq!(plan_of(&session).state, PlanState::Rejected);
    let end = event(&world, &session, "turn_end", 0).await;
    assert_eq!(end["stop_reason"], "end_turn");
    let resolved = event(&world, &session, "plan_resolved", 0).await;
    assert_eq!(resolved["text"], "never mind");
}

/// Who switches the mode while a plan waits has decided on it: no later answer undoes the switch.
#[tokio::test]
async fn a_switch_of_the_mode_settles_the_plan_that_waits() {
    for (mode, state) in [
        ("readonly", PlanState::Rejected),
        ("plan", PlanState::Rejected),
        ("ask", PlanState::Approved),
        ("auto", PlanState::Approved),
    ] {
        let model = Script::play(vec![presents("1", "1. look"), says("done")]);
        let world = World::new(&model, RunnerConfig::default());
        let session = asking(&world, "plan").await;
        let turn = session.prompt(text("go")).await.unwrap();
        let asked = event(&world, &session, "plan_presented", 0).await;
        session.set_mode(mode).unwrap();
        assert!(session.open_requests().is_empty(), "{mode}");
        let late = decides(PlanDecision::Approved, Some(Mode::Auto), None);
        let error = session.answer_plan(&id(&asked), late).unwrap_err();
        assert_eq!(error.code, UiErrorCode::ItemNotFound, "{mode}");
        world.quiet(&session, 1).await;
        drop(turn);
        assert_eq!(session.mode().as_str(), mode);
        assert_eq!(plan_of(&session).state, state, "{mode}");
        let changes = world.events(&session);
        let changes: Vec<_> = (changes.iter().filter(|e| e.kind == "mode_changed"))
            .map(|e| e.payload["mode"].clone())
            .collect();
        assert_eq!(changes, [mode]);
        // An approval goes on with the turn, a rejection ends it.
        let requests = 1 + usize::from(state == PlanState::Approved);
        assert_eq!(model.seen.lock().len(), requests, "{mode}");
    }
}

/// The mode changes between the look at the plan and its approval: the approval is not taken.
#[tokio::test]
async fn an_approval_after_the_mode_was_changed_is_refused() {
    let model = Script::play(vec![presents("1", "1. look"), says("done")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = asking(&world, "plan").await;
    let turn = session.prompt(text("go")).await.unwrap();
    let asked = event(&world, &session, "plan_presented", 0).await;
    session.state.lock().mode = "readonly".into();
    let late = decides(PlanDecision::Approved, Some(Mode::Auto), None);
    let refused = session.answer_plan(&id(&asked), late).unwrap_err();
    assert_eq!(refused.code, UiErrorCode::Conflict);
    assert!(refused.message.contains("mode was changed"), "{refused:?}");
    world.quiet(&session, 1).await;
    drop(turn);
    assert_eq!(session.mode(), Mode::Readonly);
    assert_eq!(plan_of(&session).state, PlanState::Undecided);
}

#[tokio::test]
async fn a_plan_that_waits_is_undecided_after_a_cancel_a_close_and_a_crash() {
    for how in ["cancel", "close", "crash"] {
        let model = Script::play(vec![presents("1", "1. look")]);
        let world = World::new(&model, RunnerConfig::default());
        let session = asking(&world, "plan").await;
        let turn = session.prompt(text("go")).await.unwrap();
        let asked = event(&world, &session, "plan_presented", 0).await;
        let (cut, _dir) = world.crashed();
        let reason = match how {
            "cancel" => {
                session.cancel();
                world.quiet(&session, 1).await;
                PlanReason::Cancelled
            }
            "close" => {
                session.close().await;
                PlanReason::Interrupted
            }
            _ => PlanReason::Interrupted,
        };
        drop(turn);
        let (host, _dir) = if how == "crash" {
            (cut, _dir)
        } else {
            world.crashed()
        };
        let loaded = host.load_session(session.id(), None).await.unwrap().session;
        let plan = plan_of(&loaded);
        assert_eq!(
            (plan.state, plan.reason),
            (PlanState::Undecided, Some(reason)),
            "{how}"
        );
        let events = host.stored_events(loaded.id(), 0).unwrap();
        let resolved: Vec<_> = events
            .iter()
            .filter(|e| e.kind == "plan_resolved")
            .collect();
        assert_eq!(resolved.len(), 1, "{how}");
        assert_eq!(resolved[0].payload["outcome"], json!(reason), "{how}");
        let late = decides(PlanDecision::Approved, Some(Mode::Auto), None);
        assert!(loaded.answer_plan(&id(&asked), late).is_err());
        assert_eq!(loaded.mode(), Mode::Plan, "{how}");
    }
}

#[tokio::test]
async fn an_approval_the_store_does_not_take_starts_nothing() {
    let model = Script::play(vec![presents("1", "1. write"), writes("2")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = asking(&world, "plan").await;
    let _turn = session.prompt(text("go")).await.unwrap();
    let asked = event(&world, &session, "plan_presented", 0).await;
    world.host.store().execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON ui_events WHEN NEW.kind='plan_resolved' \
         BEGIN SELECT RAISE(ABORT, 'full'); END;",
    );
    let approved = decides(PlanDecision::Approved, Some(Mode::Auto), None);
    assert!(session.answer_plan(&id(&asked), approved).is_err());
    assert_eq!(session.mode(), Mode::Plan);
    tokio::time::timeout(TIME, async {
        while session.turn_running() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(model.seen.lock().len(), 1);
}

#[tokio::test]
async fn a_question_nobody_answers_in_time_is_logged_and_the_turn_goes_on() {
    let model = Script::play(vec![asks("1"), says("without it")]);
    let world = World::new(&model, RunnerConfig::default());
    *world.factory.answer_limit.lock() = Some(Duration::from_secs(1));
    let session = asking(&world, "auto").await;
    prompt(&session, "go").await;
    let asked = event(&world, &session, "question_requested", 0).await;
    assert!(asked["expires_at"].is_string(), "{asked}");
    let resolved = event(&world, &session, "question_resolved", 0).await;
    assert_eq!(resolved["outcome"], "timed_out");
    assert!(model.histories()[1].contains("No answer within 1 seconds."));
}

/// Neither in the turn nor in the background.
#[tokio::test]
async fn a_subagent_can_neither_ask_nor_present() {
    let world = World::new(&Script::play(vec![]), RunnerConfig::default());
    let session = asking(&world, "plan").await;
    let tools = super::super::plan::asking_tools(&session);
    let root = crate::subagents::DelegationState::root("agent", 3);
    let child = crate::subagents::DelegationState {
        depth: 2,
        ..root.clone()
    };
    let offered = async {
        tools
            .iter()
            .map(|t| t.available_to_model())
            .collect::<Vec<_>>()
    };
    let own = crate::subagents::within_delegation(Some(root), offered).await;
    assert_eq!(own, [true, true]);
    let calls = async {
        assert!(tools.iter().all(|tool| !tool.available_to_model()));
        let asked = tools[0].call(json!({"question": "Which?"})).await;
        let presented = tools[1].call(json!({"plan": "1. look"})).await;
        assert!(asked.unwrap_err().contains("not a subagent"));
        assert!(presented.unwrap_err().contains("not a subagent"));
    };
    let calls = crate::subagents::within_delegation(Some(child), calls);
    tokio::time::timeout(TIME, calls).await.unwrap();
}

// ----- the conversation a turn goes on from -----

#[tokio::test]
async fn a_stored_message_that_cannot_be_read_fails_the_turn() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    prompt(&session, "one").await;
    session.state.lock().history[1] = json!({"role": 7}).into();
    prompt(&session, "two").await;
    assert_eq!(model.seen.lock().len(), 1, "the model is not asked");
    let end = event(&world, &session, "turn_end", 1).await;
    assert_eq!(end["stop_reason"], "error");
    let message = end["message"].as_str().unwrap();
    assert!(message.contains("message 1 of the stored"), "{message}");
}

/// The check reads what is stored and sent, whichever way the message came.
#[tokio::test]
async fn the_input_check_sees_a_prompt_and_a_waiting_message_masked_alike() {
    let model = Script::play(vec![says("a"), says("b"), says("c")]);
    let config = RunnerConfig {
        secret_masker: Some(SecretMasker::new(vec!["forbidden".into()])),
        ..guarded()
    };
    let world = World::new(&model, config);
    let session = world.session().await;
    let started = session.prompt(text("a forbidden word")).await;
    assert!(started.is_ok(), "{:?}", started.err());
    drop(started);
    world.quiet(&session, 1).await;
    add(&session, "a forbidden word", Delivery::Queue);
    world.quiet(&session, 2).await;
    assert_eq!(model.seen.lock().len(), 2);
}

#[tokio::test]
async fn a_waiting_message_is_masked_with_what_its_own_sender_must_hide() {
    let model = Script::play(vec![]);
    let world = World::new(&model, RunnerConfig::default());
    let (ann, bob) = (json!({"who": "ann"}), json!({"who": "bob"}));
    *world.factory.secrets.lock() = vec![
        (Some(ann.clone()), "swordfish".into()),
        (Some(bob.clone()), "trombone".into()),
    ];
    let session = world.session().await;
    let turn = super::super::with_origin(ann, session.prompt(text("go"))).await;
    drop(turn.unwrap());
    world.quiet(&session, 1).await;
    session
        .change_queue(|queue| {
            queue.hold(HoldReason::Cancelled);
            queue.add(text("x"), Delivery::Queue)
        })
        .unwrap();
    let sent = NewMessage {
        origin: Some(bob),
        ..message(text("the word is trombone"))
    };
    session.send_message(sent).await.unwrap();
    let stored = waiting(&session).join(" ");
    assert!(
        stored.contains("the word is ") && !stored.contains("trombone"),
        "{stored}"
    );
}

// ----- what a reply streams -----

#[tokio::test]
async fn a_secret_that_arrives_in_two_chunks_is_in_no_event() {
    let model = Script::play(vec![looks("1"), says("done")]);
    let pieces = vec!["I use sword", "fish to ", "look, Password: "];
    *model.thinks.lock() = vec![(0, pieces.clone()), (1, pieces)];
    let world = World::new(&model, hiding("swordfish"));
    let session = world.session().await;
    prompt(&session, "go").await;
    for kind in ["thought", "token"] {
        let mut shown = Vec::new();
        for event in world.events(&session) {
            match event.kind.as_str() {
                k if k == kind => shown.push(event.payload["text"].as_str().unwrap().to_string()),
                "tool_start" => shown.push("|".into()),
                _ => {}
            }
        }
        // All of it, before what comes after it.
        let one = "I use [redacted] to look, Password: ";
        assert_eq!(shown.concat(), format!("{one}|{one}"), "{kind}: {shown:?}");
    }
    let stored = json!(world.events(&session)).to_string() + &json!(session.history()).to_string();
    assert!(
        !stored.contains("use sword") && !stored.contains("fish"),
        "{stored}"
    );
}

// ----- what the session cost -----

fn dollars() -> RunnerConfig {
    RunnerConfig {
        prompt_cost_per_million_tokens: 1e6,
        completion_cost_per_million_tokens: 1e6,
        ..RunnerConfig::default()
    }
}

/// What the request in flight cost is never learned.
#[tokio::test]
async fn a_turn_cut_by_the_end_of_its_process_leaves_the_cost_incomplete() {
    let model = Script::play(vec![looks("1"), says("one")]);
    let world = World::new(&model, dollars());
    let session = world.session().await;
    let go = model.hold(1);
    let turn = session.prompt(text("go")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while model.histories().len() < 2 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the second request is made");
    let (cut, _dir) = world.crashed();
    go.notify_one();
    drop(turn);
    world.quiet(&session, 1).await;
    let (ended, _dir2) = world.crashed();

    let loaded = cut.load_session(session.id(), None).await.unwrap();
    let meter = loaded.session.meter.read();
    assert!(meter.cost.known_usd > 0.0);
    assert_eq!(meter.cost_usd(), None);
    let loaded = ended.load_session(session.id(), None).await.unwrap();
    let cost = loaded.session.meter.read().cost_usd();
    assert_eq!(cost, session.meter.read().cost_usd());
    assert!(cost.is_some());
}

/// Nothing was stored after the turn began: its first request was in flight.
#[tokio::test]
async fn a_first_request_cut_by_the_end_of_its_process_leaves_the_cost_incomplete() {
    let model = Script::play(vec![says("one")]);
    let world = Arc::new(World::new(&model, dollars()));
    let session = world.session().await;
    let copies: Arc<Mutex<Vec<(SessionHost, tempfile::TempDir)>>> = Arc::default();
    let (crash, kept) = (world.clone(), copies.clone());
    model.during(0, move || kept.lock().push(crash.crashed()));
    prompt(&session, "go").await;
    let info = world.host.info(session.id()).unwrap();
    assert!(info.usage.session_cost_usd.is_some());

    let (cut, _dir) = copies.lock().pop().unwrap();
    let loaded = cut.load_session(session.id(), None).await.unwrap().session;
    assert_eq!(loaded.meter.read().cost_usd(), None);
    let stored = cut.inner.store.load_state(session.id()).unwrap().unwrap();
    assert_eq!(stored.meter().cost_usd(), None, "and it stays so");
}

/// Even where what was stored calls the sum complete, a turn without an end leaves it unknown.
#[tokio::test]
async fn a_turn_without_an_end_leaves_the_cost_unknown_whatever_was_stored() {
    let model = Script::play(vec![looks("1"), says("one")]);
    let world = Arc::new(World::new(&model, dollars()));
    let session = world.session().await;
    let copies: Arc<Mutex<Vec<(SessionHost, tempfile::TempDir)>>> = Arc::default();
    let (crash, kept) = (world.clone(), copies.clone());
    model.during(1, move || kept.lock().push(crash.crashed()));
    prompt(&session, "go").await;

    let (cut, _dir) = copies.lock().pop().unwrap();
    let store = &cut.inner.store;
    let mut state = store.load_state(session.id()).unwrap().unwrap();
    let mut meter = state.meter();
    assert!(meter.cost.known_usd > 0.0);
    meter.cost.complete = true;
    state.set_meter(meter);
    let owner = super::super::store::SessionOwner {
        host: "test".into(),
        pid: i64::from(std::process::id()),
        start_token: None,
    };
    store.claim(session.id(), &owner, |_| false).unwrap();
    store.save_state(session.id(), &state, "test").unwrap();
    store.release(session.id(), &owner).unwrap();
    let loaded = cut.load_session(session.id(), None).await.unwrap().session;
    assert_eq!(loaded.meter.read().cost_usd(), None);
}

/// While a turn runs, the session says what it knows and stores that more may come.
#[tokio::test]
async fn a_running_turn_shows_the_cost_so_far() {
    let model = Script::play(vec![looks("1"), says("one")]);
    let world = World::new(&model, dollars());
    let session = world.session().await;
    let go = model.hold(1);
    let turn = session.prompt(text("go")).await.unwrap();
    event(&world, &session, "tool_end", 0).await;
    let usage = event(&world, &session, "usage", 0).await;
    let info = world.host.info(session.id()).unwrap().usage;
    assert_eq!(json!(info.session_cost_usd), usage["session_cost_usd"]);
    assert_eq!(json!(info.context_used), usage["context_used"]);
    assert!(info.session_cost_usd.unwrap() > 0.0 && !info.context_estimated);
    go.notify_one();
    drop(turn);
    world.quiet(&session, 1).await;
}

// ----- what a running command prints -----

/// `bash` as a session's run calls it, or as the run of its subagent does.
#[cfg(unix)]
struct Bash {
    command: &'static str,
    child: bool,
    /// Who watched the call.
    watched: Mutex<Vec<Arc<dyn ish_caps::live_output::LiveSink>>>,
}

#[cfg(unix)]
impl Bash {
    fn new(command: &'static str, child: bool) -> Arc<Self> {
        Arc::new(Self {
            command,
            child,
            watched: Mutex::default(),
        })
    }

    async fn run(&self) -> Result<String, String> {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = ish_caps::LocalSandbox::new(dir.path().to_str().unwrap())
            .with_output_dir(dir.path().join("outputs"));
        sandbox.tool_bash(self.command, None, None).await
    }
}

#[cfg(unix)]
#[async_trait]
impl ToolBackend for Bash {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "runs a command"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        let sinks = || {
            let session = super::super::current_scope().unwrap().session().clone();
            session.live_calls.sinks()
        };
        if !self.child {
            *self.watched.lock() = sinks();
            return self.run().await;
        }
        let parent = crate::subagents::CURRENT_CALL.with(|scope| scope.call_id.clone());
        let own = crate::subagents::CallScope::new("inner");
        let run = async {
            let live = super::super::live_output::of_current_call();
            *self.watched.lock() = sinks();
            ish_caps::live_output::with_live_output(live, self.run()).await
        };
        let result = crate::subagents::CURRENT_CALL.scope(own, run).await;
        let event = crate::types::StreamEvent {
            event_type: "tool_end".into(),
            data: json!({"id": "inner", "name": "bash", "result": result}),
            ..Default::default()
        };
        let _ = super::super::forward_child_event(&parent, event);
        Ok("done".into())
    }
    fn read_only(&self) -> bool {
        true
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
}

#[cfg(unix)]
fn runs(id: &str) -> Reply {
    Ok(response(None, vec![call(id, "bash", json!({}))]))
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_running_command_shows_what_it_prints_masked_and_before_its_end() {
    let command = "echo one; printf 'the sword'; sleep 0.5; echo 'fish'; sleep 0.5; echo two";
    for child in [false, true] {
        let model = Script::play(vec![runs("c1"), says("done")]);
        let world = World::new(&model, hiding("swordfish"));
        let bash = Bash::new(command, child);
        world.factory.more.lock().push(bash.clone());
        let session = world.session().await;
        prompt(&session, "go").await;

        // An update that comes after the end of its call says nothing.
        let watched = std::mem::take(&mut *bash.watched.lock());
        assert!(!watched.is_empty());
        for sink in watched {
            sink.update(ish_caps::live_output::LiveUpdate {
                text: "late".into(),
                ..Default::default()
            });
        }
        let events = world.events(&session);
        let (id, parent) = if child {
            ("inner", Some("c1"))
        } else {
            ("c1", None)
        };
        let of_call = |kind: &str| -> Vec<&ish_data_plane::events::CoreEvent> {
            let own = events
                .iter()
                .filter(|e| e.kind == kind && e.payload["id"] == id);
            own.collect()
        };
        let updates = of_call("tool_update");
        assert!(updates.len() >= 2, "{updates:?}");
        let end = of_call("tool_end");
        assert_eq!(end.len(), 1);
        let (mut shown, mut next) = (String::new(), 0);
        for update in &updates {
            assert!(update.sequence < end[0].sequence);
            assert_eq!(update.parent_tool_call_id.as_deref(), parent);
            let output = &update.payload["output"];
            assert_eq!(
                (&output["offset"], &output["truncated"]),
                (&json!(next), &json!(false))
            );
            let text = output["text"].as_str().unwrap();
            next += text.len();
            shown += text;
        }
        assert_eq!(shown, "one\nthe [redacted]\ntwo\n");
        assert!(!json!(events).to_string().contains("the sword"));
    }
}

/// The end of a call that was cut off is written by the turn, and closes the display first.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_command_shows_nothing_after_its_end() {
    let model = Script::play(vec![runs("c1")]);
    let world = World::new(&model, RunnerConfig::default());
    let bash = Bash::new("while :; do echo more; sleep 0.05; done", false);
    world.factory.more.lock().push(bash.clone());
    let session = world.session().await;
    let turn = session.prompt(text("go")).await.unwrap();
    event(&world, &session, "tool_update", 0).await;
    let watched = std::mem::take(&mut *bash.watched.lock());
    assert_eq!(watched.len(), 1);
    session.cancel();
    world.quiet(&session, 1).await;
    drop(turn);
    for sink in watched {
        sink.update(ish_caps::live_output::LiveUpdate {
            text: "late".into(),
            ..Default::default()
        });
    }
    let kinds: Vec<String> = world.events(&session).into_iter().map(|e| e.kind).collect();
    let end = kinds.iter().position(|kind| kind == "tool_end").unwrap();
    assert!(
        !kinds[end..].contains(&"tool_update".to_string()),
        "{kinds:?}"
    );
}

/// So does the turn of a queued message, to its end: when it is built again and when it is spoken to.
#[tokio::test]
async fn a_queued_messages_turn_stays_its_senders() {
    let model = Script::play(vec![looks("1"), looks("2")]);
    let world = World::new(&model, RunnerConfig::default());
    let session = world.session().await;
    prompt(&session, "the host's").await;
    let again = session.clone();
    model
        .replies
        .lock()
        .extend([(None, looks("3")), (None, looks("4"))]);
    model.during(0, move || {
        again.rebuild_turn();
        add(&again, "from the host", Delivery::Steer);
    });
    let bob = Some(json!({"who": "bob"}));
    let sent = NewMessage {
        origin: bob.clone(),
        ..message(text("b"))
    };
    session.send_message(sent).await.unwrap();
    world.quiet(&session, 3).await;
    let ran = prompts(&world.events(&session));
    assert_eq!(ran, ["the host's", "b", "from the host"]);
    let origins = world.factory.origins.lock();
    // (Bob's first one is asked what to hide in his message.)
    assert_eq!(*origins, [None, bob.clone(), bob.clone(), bob, None]);
}
