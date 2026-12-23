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
    assert_eq!(shown, [of_a.clone()]);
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
    session.set_client_forms(false);
    prompt(&session, "go").await;
    assert_eq!(offered(2), ["look", "present_plan"]);
    session.set_client_forms(true);
    session.set_mode("auto").unwrap();
    prompt(&session, "go").await;
    assert_eq!(offered(3), ["ask_user", "look", "write"]);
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
    session.state.lock().history[1] = json!({"role": 7});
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
