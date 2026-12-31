//! What the modes refuse, in the session's own run and in every run nested in it.

use super::pause::{
    Answer, Ask, PauseError, PauseObserver, PauseRequest, Pauses, PlanDecision, Settled,
    MAX_PLAN_BYTES,
};
use super::plan::{self, Limits, PlanHost, PresentPlanTool};
use super::tests::{call, host_with, response, text, FixedTool, ScriptModel, TestFactory};
use super::{Session, SessionOptions};
use crate::access::{within, ToolAccess};
use crate::models::ModelBackend;
use crate::types::ModelResponse;
use crate::{CoreRunner, RunnerConfig};
use async_trait::async_trait;
use ish_data_plane::events::{PlanReason, PlanState, SessionPlan};
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A tool described by its flags only.
struct Flags {
    name: &'static str,
    read_only: bool,
    own: bool,
    hands_off: bool,
}

#[async_trait]
impl ToolBackend for Flags {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "flags"
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        Ok(String::new())
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn own_tool(&self) -> bool {
        self.own
    }
    fn hands_off_work(&self) -> bool {
        self.hands_off
    }
}

#[test]
fn only_a_declaration_or_an_ish_tool_of_a_read_only_kind_counts_as_read_only() {
    for (name, read_only, own, hands_off, allowed) in [
        ("read", true, true, false, true),
        // ish's own plan tool changes the session's list and nothing else
        ("update_plan", false, true, false, true),
        ("lookup", true, false, false, true),
        // a host's or a server's tool is not read-only for its name
        ("search", false, false, false, false),
        ("http", false, false, false, false),
        ("mcp__files__read", false, false, false, false),
        ("bash", false, true, false, false),
        ("write", false, true, false, false),
        // a subagent the host runs, declared read-only so that its calls may overlap
        ("task", true, false, true, false),
        ("task", false, false, false, false),
    ] {
        let tool = Flags {
            name,
            read_only,
            own,
            hands_off,
        };
        for limits in [Limits::ReadOnly, Limits::Plan] {
            assert_eq!(
                limits.refusal(&tool).is_none(),
                allowed,
                "{name} {limits:?}"
            );
        }
        assert_eq!(Limits::None.refusal(&tool), None);
    }
    let bash = Flags {
        name: "bash",
        read_only: false,
        own: true,
        hands_off: false,
    };
    assert!(Limits::Plan.refusal(&bash).unwrap().contains("plan mode"));
}

struct Fixed(Mutex<Limits>);

impl ToolAccess for Fixed {
    fn refusal(&self, tool: &Arc<dyn ToolBackend>) -> Option<String> {
        self.0.lock().refusal(tool.as_ref())
    }
}

/// A `task` tool whose subagent `worker` runs `script` with `tools`.
fn worker(script: Vec<ModelResponse>, tools: Vec<Arc<dyn ToolBackend>>) -> Arc<dyn ToolBackend> {
    let model: Arc<dyn ModelBackend> = ScriptModel::new(script);
    crate::subagents::build_dispatch_tool(
        &json!([{"name": "worker", "description": "works"}]),
        &model,
        &tools,
        &RunnerConfig::default(),
        0,
        Vec::new(),
        3,
        false,
        0,
    )
    .unwrap()
    .unwrap()
}

fn task(id: &str) -> crate::types::ToolCall {
    call(
        id,
        "task",
        json!({"subagent_name": "worker", "prompt": "work"}),
    )
}

/// Puts its session into read-only mode.
struct Switch(Arc<OnceLock<Arc<Session>>>);

#[async_trait]
impl ToolBackend for Switch {
    fn name(&self) -> &str {
        "switch"
    }
    fn description(&self) -> &str {
        "switches"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        self.0.get().unwrap().set_mode("readonly").unwrap();
        Ok("switched".into())
    }
}

/// The mode changes while a subagent works: the write it asked for in the same reply does not
/// start, and neither does a later one.
#[tokio::test]
async fn a_switch_to_readonly_binds_a_subagent_that_is_already_running() {
    let write = FixedTool::new("write", false, "written");
    let look = FixedTool::new("look", true, "seen");
    let session_cell = Arc::new(OnceLock::new());
    let dispatch = worker(
        vec![
            response(None, vec![call("w0", "write", json!({}))]),
            response(
                None,
                vec![
                    call("s", "switch", json!({})),
                    call("w1", "write", json!({})),
                ],
            ),
            response(None, vec![call("w2", "write", json!({}))]),
            response(None, vec![call("l", "look", json!({}))]),
            response(Some("worker done"), vec![]),
        ],
        vec![
            write.clone(),
            look.clone(),
            Arc::new(Switch(session_cell.clone())),
        ],
    );
    let model = ScriptModel::new(vec![response(None, vec![task("t")])]);
    let (host, _) = host_with(TestFactory::new(model.clone(), vec![dispatch]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let _ = session_cell.set(session.clone());
    session
        .prompt(text("go"))
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(
        write.calls.load(Ordering::SeqCst),
        1,
        "only before the switch"
    );
    assert_eq!(look.calls.load(Ordering::SeqCst), 1, "reading goes on");
    let seen = model.seen.lock();
    assert!(seen[1].history.contains("worker done"), "{:?}", seen[1]);
}

/// A tool that is declared read-only until its first call, and counts its calls.
#[derive(Default)]
struct ReadsOnce(std::sync::atomic::AtomicUsize);

#[async_trait]
impl ToolBackend for ReadsOnce {
    fn name(&self) -> &str {
        "lookup"
    }
    fn description(&self) -> &str {
        "looks"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
    async fn call(&self, _arguments: Value) -> Result<String, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok("found".into())
    }
    fn declared_read_only(&self) -> bool {
        self.0.load(Ordering::SeqCst) == 0
    }
}

/// The tools of a subagent, too, are what they were declared to be until the turn ends: here the session
/// becomes read-only while the subagent works.
#[tokio::test]
async fn a_changed_declaration_of_a_subagents_tool_holds_from_the_next_turn() {
    let tool = Arc::new(ReadsOnce::default());
    let session_cell = Arc::new(OnceLock::new());
    let calls = |id: &str, name: &str| response(None, vec![call(id, name, json!({}))]);
    let done = || response(Some("worker done"), vec![]);
    let script = vec![
        calls("l1", "lookup"),
        calls("s1", "switch"),
        calls("l2", "lookup"),
        done(),
        calls("s2", "switch"),
        calls("l3", "lookup"),
        done(),
    ];
    let switch = Arc::new(Switch(session_cell.clone()));
    let dispatch = worker(script, vec![tool.clone(), switch]);
    let model = ScriptModel::new(vec![
        response(None, vec![task("t1")]),
        response(Some("one"), vec![]),
        response(None, vec![task("t2")]),
        response(Some("two"), vec![]),
    ]);
    let (host, _) = host_with(TestFactory::new(model.clone(), vec![dispatch]));
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let _ = session_cell.set(session.clone());
    for turn in ["first", "second"] {
        session.set_mode("auto").unwrap();
        let running = session.prompt(text("go")).await.unwrap();
        running.finish().await.unwrap();
        // both calls of the first turn ran, and that of the second did not
        assert_eq!(tool.0.load(Ordering::SeqCst), 2, "{turn} turn");
    }
    let seen = model.seen.lock();
    assert_eq!(seen[3].history.matches("worker done").count(), 2);
}

/// Work beside a turn, as a background subagent, starts nothing once its session was closed or deleted,
/// not even a tool that only reads, also while somebody still holds the session.
#[tokio::test]
async fn work_beside_a_turn_starts_nothing_once_its_session_is_closed() {
    let write: Arc<dyn ToolBackend> = FixedTool::new("write", false, "written");
    let look: Arc<dyn ToolBackend> = FixedTool::new("look", true, "seen");
    for delete in [false, true] {
        let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let beside = plan::access(&session).detached().unwrap();
        assert_eq!(beside.refusal(&write), None);
        assert!(beside.admit(&write, &json!({})).await.is_ok());
        if delete {
            host.delete_session(session.id()).await.unwrap();
        } else {
            session.close().await;
        }
        assert!(beside.refusal(&write).is_some());
        assert!(beside.admit(&write, &json!({})).await.is_err());
        assert!(beside.refusal(&look).is_some());
        assert!(beside.admit(&look, &json!({})).await.is_err());
        assert!(beside.ended().is_some());
    }
}

#[tokio::test]
async fn a_refused_tool_is_not_offered_and_a_call_to_it_does_not_run() {
    let write = FixedTool::new("write", false, "written");
    let look = FixedTool::new("look", true, "seen");
    let model = ScriptModel::new(vec![response(None, vec![call("w", "write", json!({}))])]);
    let runner = CoreRunner::with_config(
        model.clone(),
        vec![write.clone(), look],
        8,
        Default::default(),
        RunnerConfig::default(),
    );
    let access: Arc<dyn ToolAccess> = Arc::new(Fixed(Mutex::new(Limits::Plan)));
    within(Some(access), runner.run("t".into(), None, "go".into()))
        .await
        .unwrap();
    assert_eq!(write.calls.load(Ordering::SeqCst), 0);
    assert_eq!(model.seen.lock()[0].tools, ["look"]);
}

// ----- presenting a plan -----

/// A session in plan mode with a user who answers each plan with the next of `answers`.
struct Desk {
    limits: Mutex<Limits>,
    answers: Mutex<Vec<Value>>,
    present: AtomicBool,
    fails_to_start: AtomicBool,
    pauses: OnceLock<Arc<Pauses>>,
    /// Every state of the plan as it was stored, with the mode's limits at that moment.
    kept: Mutex<Vec<(SessionPlan, Limits)>>,
    asked: Mutex<Vec<String>>,
    opened: tokio::sync::Notify,
    limit: Option<Duration>,
}

impl Desk {
    fn new(answers: Vec<Value>) -> Arc<Self> {
        Self::with_limit(answers, None)
    }

    fn with_limit(answers: Vec<Value>, limit: Option<Duration>) -> Arc<Self> {
        let desk = Arc::new(Self {
            limits: Mutex::new(Limits::Plan),
            answers: Mutex::new(answers),
            present: AtomicBool::new(true),
            fails_to_start: AtomicBool::new(false),
            pauses: OnceLock::new(),
            kept: Mutex::default(),
            asked: Mutex::default(),
            opened: tokio::sync::Notify::new(),
            limit,
        });
        let _ = desk.pauses.set(Pauses::new(Arc::new(User(desk.clone()))));
        desk
    }

    fn tool(self: &Arc<Self>) -> Arc<dyn ToolBackend> {
        Arc::new(PresentPlanTool::new(
            self.pauses.get().unwrap().clone(),
            self.clone(),
            Arc::new({
                let limit = self.limit;
                move || limit
            }),
        ))
    }

    fn states(&self) -> Vec<(u64, PlanState)> {
        let kept = self.kept.lock();
        kept.iter().map(|(p, _)| (p.revision, p.state)).collect()
    }

    /// Why nobody decided on the last plan.
    fn undecided(&self) -> Option<PlanReason> {
        let kept = self.kept.lock();
        let (plan, _) = kept.last()?;
        assert_eq!(plan.state, PlanState::Undecided);
        plan.reason
    }

    fn keep(&self, plan: SessionPlan) {
        let limits = *self.limits.lock();
        self.kept.lock().push((plan, limits));
    }
}

struct User(Arc<Desk>);

impl PauseObserver for User {
    fn opened(&self, request: &PauseRequest) -> bool {
        let Ask::Plan(ask) = &request.ask else {
            panic!("not a plan");
        };
        self.0.asked.lock().push(ask.text.clone());
        self.0.keep(plan::presented(request, ask));
        let mut answers = self.0.answers.lock();
        if !answers.is_empty() {
            let (pauses, answer) = (self.0.pauses.get().unwrap().clone(), answers.remove(0));
            let id = request.id.clone();
            std::thread::spawn(move || pauses.answer(&id, &answer));
        }
        self.0.opened.notify_one();
        true
    }
    fn settled(&self, _request: &PauseRequest, how: &Settled) -> Result<(), PauseError> {
        if let Settled::Answered(Answer::Plan(PlanDecision::Approved { .. })) = how {
            if self.0.fails_to_start.load(Ordering::SeqCst) {
                return Err(PauseError::Unstored);
            }
            *self.0.limits.lock() = Limits::None;
        }
        let mut plan = self.0.last_plan().unwrap();
        plan::decided(&mut plan, how);
        self.0.keep(plan);
        Ok(())
    }
    fn mask(&self, text: &str) -> String {
        text.replace("swordfish", "[hidden]")
    }
}

impl PlanHost for Desk {
    fn planning(&self) -> bool {
        *self.limits.lock() == Limits::Plan
    }
    fn can_ask(&self) -> bool {
        self.present.load(Ordering::SeqCst)
    }
    fn last_plan(&self) -> Option<SessionPlan> {
        self.kept.lock().last().map(|(plan, _)| plan.clone())
    }
}

impl ToolAccess for Desk {
    fn refusal(&self, tool: &Arc<dyn ToolBackend>) -> Option<String> {
        self.limits.lock().refusal(tool.as_ref())
    }
}

fn present(id: &str, plan: &str) -> ModelResponse {
    response(None, vec![call(id, "present_plan", json!({"plan": plan}))])
}

fn write(id: &str) -> ModelResponse {
    response(None, vec![call(id, "write", json!({}))])
}

/// Run `script` in plan mode with `write` and `present_plan`; how often `write` ran.
async fn planned(desk: &Arc<Desk>, model: &Arc<ScriptModel>, cancel: CancellationToken) -> u64 {
    let write = FixedTool::new("write", false, "written");
    let runner = CoreRunner::with_config(
        model.clone(),
        vec![write.clone(), desk.tool()],
        8,
        Default::default(),
        RunnerConfig::default(),
    );
    let _ = within(
        Some(desk.clone()),
        runner.run_with_source_data_cancellable(
            "plan".into(),
            None,
            "go".into(),
            Default::default(),
            Some(cancel),
        ),
    )
    .await;
    write.calls.load(Ordering::SeqCst)
}

#[tokio::test]
async fn an_approved_plan_is_carried_out_in_the_same_turn_and_nothing_changes_before() {
    for (mode, says) in [("auto", "Carry it out now."), ("ask", "asked before")] {
        let desk = Desk::new(vec![json!({"decision": "approved", "mode": mode})]);
        let model = ScriptModel::new(vec![write("w0"), present("p", " 1. write "), write("w1")]);
        assert_eq!(planned(&desk, &model, CancellationToken::new()).await, 1);
        assert_eq!(*desk.asked.lock(), ["1. write"]);
        assert_eq!(
            desk.states(),
            [(1, PlanState::Presented), (1, PlanState::Approved)]
        );
        let kept = desk.kept.lock();
        let (approved, limits) = &kept[1];
        assert_eq!(serde_json::to_value(approved.mode).unwrap(), mode);
        assert_eq!(*limits, Limits::None, "approved once the mode has changed");
        let seen = model.seen.lock();
        assert_eq!(seen[0].tools, ["present_plan"]);
        assert_eq!(seen[2].tools, ["write"], "offered as the plan is approved");
        assert!(seen[2].history.contains(says), "{}", seen[2].history);
    }
}

#[tokio::test]
async fn changes_keep_the_session_in_plan_mode_and_a_rejection_ends_the_turn_there() {
    let desk = Desk::new(vec![
        json!({"decision": "changes_requested", "text": "tests first"}),
        json!({"decision": "rejected", "text": "never mind"}),
    ]);
    let model = ScriptModel::new(vec![
        present("p1", "1. write"),
        write("w1"),
        present("p2", "1. test 2. write"),
        write("w2"),
    ]);
    assert_eq!(planned(&desk, &model, CancellationToken::new()).await, 0);
    assert_eq!(
        desk.states(),
        [
            (1, PlanState::Presented),
            (1, PlanState::ChangesRequested),
            (2, PlanState::Presented),
            (2, PlanState::Rejected)
        ]
    );
    let kept = desk.kept.lock();
    assert_ne!(kept[2].0.request_id, kept[0].0.request_id);
    assert!(kept.iter().all(|(_, limits)| *limits == Limits::Plan));
    let seen = model.seen.lock();
    assert!(seen[1].history.contains("tests first"));
    assert_eq!(seen.len(), 3, "nothing is asked of the model after it");
    assert!(seen.iter().all(|request| request.tools == ["present_plan"]));
}

#[tokio::test]
async fn an_approval_whose_mode_change_fails_starts_nothing() {
    let desk = Desk::new(vec![json!({"decision": "approved", "mode": "auto"})]);
    desk.fails_to_start.store(true, Ordering::SeqCst);
    let model = ScriptModel::new(vec![present("p", "1. write"), write("w")]);
    assert_eq!(planned(&desk, &model, CancellationToken::new()).await, 0);
    // Not stored: no approval, and the mode is what it was.
    assert_eq!(desk.states(), [(1, PlanState::Presented)]);
    assert_eq!(*desk.limits.lock(), Limits::Plan);
}

#[tokio::test]
async fn a_cancel_while_the_plan_waits_leaves_it_undecided() {
    let desk = Desk::new(vec![]);
    let model = ScriptModel::new(vec![present("p", "1. write"), write("w")]);
    let cancel = CancellationToken::new();
    let (ran, ()) = tokio::join!(planned(&desk, &model, cancel.clone()), async {
        desk.opened.notified().await;
        cancel.cancel();
    });
    assert_eq!(ran, 0);
    assert_eq!(desk.undecided(), Some(PlanReason::Cancelled));
    assert!(desk.pauses.get().unwrap().pending().is_empty());
}

#[tokio::test]
async fn the_tool_is_offered_only_in_plan_mode_and_with_someone_to_ask() {
    let desk = Desk::new(vec![]);
    let tool = desk.tool();
    assert!(tool.available_to_model());
    desk.present.store(false, Ordering::SeqCst);
    assert!(!tool.available_to_model());
    assert!(tool.call(json!({"plan": "x"})).await.is_err());
    desk.present.store(true, Ordering::SeqCst);
    *desk.limits.lock() = Limits::None;
    assert!(!tool.available_to_model());
    assert!(tool.call(json!({"plan": "x"})).await.is_err());
    *desk.limits.lock() = Limits::Plan;
    let long = "x".repeat(MAX_PLAN_BYTES + 1);
    for plan in ["  ", long.as_str()] {
        assert!(tool.call(json!({"plan": plan})).await.is_err());
    }
    assert!(desk.asked.lock().is_empty());
}

#[tokio::test]
async fn a_plan_presented_beside_other_calls_is_not_put_to_the_user() {
    // `look` may run beside others, so the two make a batch; `write` makes the ordered path.
    for beside in ["look", "write"] {
        let desk = Desk::new(vec![json!({"decision": "approved", "mode": "auto"})]);
        let plan = call("p", "present_plan", json!({"plan": "1. write"}));
        let both = vec![plan, call("b", beside, json!({}))];
        let model = ScriptModel::new(vec![response(None, both)]);
        let runner = CoreRunner::with_config(
            model.clone(),
            vec![
                FixedTool::new("look", true, "seen"),
                FixedTool::new("write", false, "written"),
                desk.tool(),
            ],
            8,
            Default::default(),
            RunnerConfig::default(),
        );
        let run = runner.run("p".into(), None, "go".into());
        within(Some(desk.clone()), run).await.unwrap();
        assert!(desk.asked.lock().is_empty(), "{beside}");
        let seen = &model.seen.lock()[1].history;
        assert!(seen.contains("call present_plan alone"), "{seen}");
    }
}

#[tokio::test]
async fn a_plan_nobody_decides_on_in_time_is_undecided() {
    let desk = Desk::with_limit(vec![], Some(Duration::from_millis(20)));
    let model = ScriptModel::new(vec![present("p", "1. write"), write("w")]);
    let planned = planned(&desk, &model, CancellationToken::new());
    let planned = tokio::time::timeout(Duration::from_secs(20), planned).await;
    assert_eq!(planned.expect("the limit holds"), 0);
    assert_eq!(desk.undecided(), Some(PlanReason::TimedOut));
    // The turn is over: nobody is there for another plan.
    assert_eq!(model.seen.lock().len(), 1);
}

#[tokio::test]
async fn a_subagent_does_not_present_a_plan() {
    let desk = Desk::new(vec![json!({"decision": "approved", "mode": "auto"})]);
    let dispatch = worker(vec![present("p", "mine")], vec![desk.tool()]);
    let runner = CoreRunner::with_config(
        ScriptModel::new(vec![response(None, vec![task("t")])]),
        vec![dispatch],
        8,
        Default::default(),
        RunnerConfig::default(),
    );
    runner.run("t".into(), None, "go".into()).await.unwrap();
    assert!(desk.asked.lock().is_empty());
    assert_eq!(*desk.limits.lock(), Limits::Plan);
}

#[tokio::test]
async fn a_plan_is_not_declined_and_one_a_close_takes_back_was_interrupted() {
    let desk = Desk::new(vec![]);
    let model = ScriptModel::new(vec![present("p", "1. write")]);
    let settle = async {
        desk.opened.notified().await;
        let pauses = desk.pauses.get().unwrap();
        let id = pauses.pending()[0].id.clone();
        assert!(pauses.decline(&id).is_err());
        assert_eq!(pauses.pending().len(), 1, "it still waits");
        pauses.withdraw_all(super::pause::Withdrawal::Closed);
    };
    let (ran, ()) = tokio::join!(planned(&desk, &model, CancellationToken::new()), settle);
    assert_eq!(ran, 0);
    assert_eq!(desk.undecided(), Some(PlanReason::Interrupted));
}

#[tokio::test]
async fn a_plan_and_what_the_user_writes_about_it_hold_no_secret() {
    let changes = json!({"decision": "changes_requested", "text": "not with swordfish"});
    let desk = Desk::new(vec![changes]);
    let model = ScriptModel::new(vec![present("p", "1. log in with swordfish")]);
    planned(&desk, &model, CancellationToken::new()).await;
    assert_eq!(desk.kept.lock()[0].0.text, "1. log in with [hidden]");
    let seen = &model.seen.lock()[1].history;
    assert!(seen.contains("not with [hidden]"), "{seen}");
}
