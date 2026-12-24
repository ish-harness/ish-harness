//! Plan mode: what a session's mode allows for every run of its turns, and `present_plan`, the tool
//! with which the agent leaves plan mode.
//!
//! In plan mode nothing may be changed. The agent reads, writes a plan and presents it; the call
//! waits for the user like a question does. Only the user's approval changes the mode, to the one
//! the user names. A rejection ends the turn; it and a wish for changes leave the session in plan
//! mode.
//!
//! This plan is one text the user decides on. The checklist of `update_plan` is another thing:
//! the agent's own view of its progress, in every mode, with nothing to approve.

use super::gate::admit_subagent;
use super::in_force::TurnMark;
use super::pause::{
    in_subagent, no_answer, within, Answer, AnswerLimit, Ask, PauseError, PauseRequest, Pauses,
    PlanAsk, PlanDecision, Settled, StartMode, MAX_PLAN_BYTES,
};
use super::questions::AskUserTool;
use super::Session;
use crate::access::{reads_only_as, Admitted, ToolAccess};
use async_trait::async_trait;
use ish_data_plane::events::{
    rfc3339, ItemKind, Mode, PlanAnswer, PlanDecision as Decision, PlanOutcome, PlanReason,
    PlanState, QuestionAnswer, QuestionOutcome, SessionPlan, UiError,
};
use ish_data_plane::tool_arguments::own_tool_arguments;
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

/// The limits a mode sets on tools (`ask` sets none: it asks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Limits {
    None,
    /// `readonly`.
    ReadOnly,
    /// `plan`: as read-only as `readonly`, until the user approves a plan.
    Plan,
}

impl Limits {
    #[cfg(test)]
    pub(crate) fn refusal(self, tool: &dyn ToolBackend) -> Option<String> {
        self.refusal_as(tool, tool.declared_read_only())
    }

    /// Why these limits refuse `tool`, taken to be declared read-only as `declared` says.
    fn refusal_as(self, tool: &dyn ToolBackend, declared: bool) -> Option<String> {
        if self == Limits::None || reads_only_as(tool, declared) {
            return None;
        }
        Some(self.message(tool.name()))
    }

    pub(crate) fn of(mode: Mode) -> Self {
        match mode {
            Mode::Auto | Mode::Ask => Limits::None,
            Mode::Readonly => Limits::ReadOnly,
            Mode::Plan => Limits::Plan,
        }
    }

    /// What the model reads when these limits refuse the tool `name`.
    pub(crate) fn message(self, name: &str) -> String {
        match self {
            Limits::Plan => format!(
                "Tool '{name}' is not available in plan mode: nothing may be changed until the user approves a plan."
            ),
            _ => format!("Tool '{name}' is not available in read-only mode."),
        }
    }
}

/// The session's mode, read each time it is asked.
struct SessionAccess {
    session: Weak<Session>,
    /// Work beside a turn: the turn that started it.
    turn: Option<TurnMark>,
    declared: Arc<Declared>,
}

/// What the tools nobody wraps (a subagent's) were declared to be when the turn first met them, by the address of
/// the tool, which is kept for that: a changed declaration applies next turn, as for the session's own.
#[derive(Default)]
struct Declared(Mutex<HashMap<usize, Met>>);

struct Met {
    _tool: Arc<dyn ToolBackend>,
    read_only: bool,
}

impl Declared {
    fn read_only(&self, tool: &Arc<dyn ToolBackend>) -> bool {
        // (a gated one holds what it was declared, and its session, which is not to be kept here)
        if tool.gated() {
            return tool.declared_read_only();
        }
        let at = Arc::as_ptr(tool).cast::<()>() as usize;
        let mut met = self.0.lock();
        let met = met.entry(at).or_insert_with(|| Met {
            _tool: tool.clone(),
            read_only: tool.declared_read_only(),
        });
        met.read_only
    }
}

/// Why nothing runs any more beside the turns of a closed session.
const SESSION_CLOSED: &str = "the session that started this work is closed";

impl SessionAccess {
    /// The session, unless it is gone. For work beside a turn a closed one is gone too, whoever still
    /// holds it: nobody would end what that work starts, nor see what it changes.
    fn session(&self) -> Option<Arc<Session>> {
        let session = self.session.upgrade()?;
        (self.turn.is_none() || !session.is_closed()).then_some(session)
    }
}

#[async_trait]
impl ToolAccess for SessionAccess {
    fn refusal(&self, tool: &Arc<dyn ToolBackend>) -> Option<String> {
        let declared = self.declared.read_only(tool);
        let Some(session) = self.session() else {
            return Some(SESSION_CLOSED.into());
        };
        Limits::of(session.mode()).refusal_as(tool.as_ref(), declared)
    }

    fn ended(&self) -> Option<String> {
        self.session().is_none().then(|| SESSION_CLOSED.into())
    }

    async fn admit(
        &self,
        tool: &Arc<dyn ToolBackend>,
        arguments: &Value,
    ) -> Result<Option<Box<dyn Admitted>>, String> {
        let declared = self.declared.read_only(tool);
        let Some(session) = self.session() else {
            return Err(SESSION_CLOSED.into());
        };
        let turn = self.turn.as_ref();
        let can_ask = turn.is_none_or(|turn| session.runs_turn(turn));
        let admitted =
            admit_subagent(session, can_ask, turn.is_some(), tool, declared, arguments).await?;
        // hooks can take their time: the session may have closed meanwhile
        match self.session() {
            Some(_) => Ok(admitted),
            None => Err(SESSION_CLOSED.into()),
        }
    }

    fn detached(&self) -> Option<Arc<dyn ToolAccess>> {
        let turn = self.session.upgrade().map(|session| session.turn_mark());
        Some(Arc::new(Self {
            session: self.session.clone(),
            turn,
            declared: self.declared.clone(),
        }))
    }
}

pub(crate) fn access(session: &Arc<Session>) -> Arc<dyn ToolAccess> {
    session_access(session)
}

fn session_access(session: &Arc<Session>) -> Arc<SessionAccess> {
    Arc::new(SessionAccess {
        session: Arc::downgrade(session),
        turn: None,
        declared: Arc::default(),
    })
}

// ----- presenting a plan -----

pub(crate) const PRESENT_PLAN: &str = "present_plan";

const DESCRIPTION: &str = "Present your finished plan to the user and ask to start the work. \
Nothing may be changed before the user approves. Call it alone, with no other tool call beside it. Write the whole plan in Markdown: what you will \
change, in which files, in which order, and how you will check it. Settle open questions first.";

/// The plan that `request` puts to the user, as it is stored with the session.
pub(super) fn presented(request: &PauseRequest, ask: &PlanAsk) -> SessionPlan {
    SessionPlan {
        request_id: request.id.clone(),
        revision: ask.revision,
        text: ask.text.clone(),
        state: PlanState::Presented,
        reason: None,
        mode: None,
        updated_at: rfc3339(super::SessionStore::now_ms()),
    }
}

/// Store with `plan` how the request for it ended.
pub(super) fn decided(plan: &mut SessionPlan, how: &Settled) {
    let undecided = |reason| (PlanState::Undecided, Some(reason), None);
    let (state, reason, mode) = match how {
        Settled::Answered(Answer::Plan(PlanDecision::Approved { mode })) => {
            (PlanState::Approved, None, Some(Mode::from(*mode)))
        }
        Settled::Answered(Answer::Plan(PlanDecision::Rejected { .. })) => {
            (PlanState::Rejected, None, None)
        }
        Settled::Answered(Answer::Plan(PlanDecision::Changes { .. })) => {
            (PlanState::ChangesRequested, None, None)
        }
        Settled::TimedOut => undecided(PlanReason::TimedOut),
        Settled::Closed => undecided(PlanReason::Interrupted),
        _ => undecided(PlanReason::Cancelled),
    };
    (plan.state, plan.reason, plan.mode) = (state, reason, mode);
    plan.updated_at = rfc3339(super::SessionStore::now_ms());
}

/// The session as the tool needs it.
pub(crate) trait PlanHost: Send + Sync {
    /// Whether the session is in plan mode now.
    fn planning(&self) -> bool;
    /// Whether someone can decide on a plan now.
    fn can_ask(&self) -> bool;
    fn last_plan(&self) -> Option<SessionPlan>;
}

/// The plan is stored, and an approval changes the mode, where the request is recorded
/// ([`super::pause::PauseObserver`]): each in one write with its event.
pub(crate) struct PresentPlanTool {
    pauses: Arc<Pauses>,
    host: Arc<dyn PlanHost>,
    limit: AnswerLimit,
    /// The user rejected the plan of the last call, or did not answer: its result ends the turn.
    ends_turn: AtomicBool,
}

impl PresentPlanTool {
    pub(crate) fn new(pauses: Arc<Pauses>, host: Arc<dyn PlanHost>, limit: AnswerLimit) -> Self {
        Self {
            pauses,
            host,
            limit,
            ends_turn: AtomicBool::new(false),
        }
    }
}

const UNDECIDED: &str = "You are still in plan mode: end your turn.";

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "plan": {"type": "string", "description": "The whole plan, in Markdown."}
        },
        "required": ["plan"],
        "additionalProperties": false
    })
}

#[async_trait]
impl ToolBackend for PresentPlanTool {
    fn name(&self) -> &str {
        PRESENT_PLAN
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        self.ends_turn.store(false, Ordering::SeqCst);
        let arguments = own_tool_arguments(PRESENT_PLAN, &parameters(), arguments)?;
        let text = arguments["plan"].as_str().unwrap_or_default().trim();
        if text.is_empty() {
            return Err("the plan is empty".into());
        }
        within("the plan", text, MAX_PLAN_BYTES)?;
        // The calls beside it were written before the user decided: they would run, or be refused,
        // on a decision the agent has not seen.
        let alone = crate::subagents::CURRENT_CALL.try_with(|scope| scope.alone);
        if alone == Ok(false) {
            return Err("call present_plan alone".into());
        }
        if !self.host.planning() {
            return Err("The session is not in plan mode: there is nothing to approve.".into());
        }
        if !self.host.can_ask() {
            return Err("Nobody can approve a plan right now: give it as your answer.".into());
        }
        if in_subagent() {
            return Err("Only the session's own agent presents a plan, not a subagent.".into());
        }
        // Counted up to the approval: what comes after it is another plan.
        let last = self.host.last_plan();
        let revised = last.filter(|plan| plan.state != PlanState::Approved);
        let limit = (self.limit)();
        let request = PauseRequest::here(Ask::Plan(PlanAsk {
            revision: revised.map_or(1, |plan| plan.revision + 1),
            text: text.to_string(),
        }))
        .for_at_most(limit);
        let waiter = self
            .pauses
            .open(request)
            .map_err(|error| error.to_string())?;
        match waiter.wait(limit).await {
            Settled::Answered(Answer::Plan(PlanDecision::Approved { mode })) => Ok(match mode {
                StartMode::Auto => "The user approved the plan. Carry it out now.",
                StartMode::Ask => {
                    "The user approved the plan. Carry it out now; the user is asked before each \
                     change."
                }
            }
            .into()),
            Settled::Answered(Answer::Plan(PlanDecision::Changes { text })) => Ok(format!(
                "The user wants changes to the plan:\n{text}\nRevise it and present it again. \
                 You are still in plan mode."
            )),
            Settled::Answered(Answer::Plan(PlanDecision::Rejected { text })) => {
                self.ends_turn.store(true, Ordering::SeqCst);
                let why = text.map_or(".".to_string(), |text| format!(":\n{text}"));
                Ok(format!("The user rejected the plan{why}"))
            }
            Settled::Answered(_) => Err("the answer does not belong to a plan".into()),
            Settled::TimedOut => {
                self.ends_turn.store(true, Ordering::SeqCst);
                Ok(format!("{} {UNDECIDED}", no_answer(limit)))
            }
            Settled::Declined | Settled::Cancelled => {
                Err("The plan was taken back: the turn was cancelled.".into())
            }
            Settled::Closed => Err("The plan was taken back: the session closed.".into()),
        }
    }
    fn schema_json(&self) -> Option<Value> {
        Some(parameters())
    }
    fn available_to_model(&self) -> bool {
        !in_subagent() && self.host.planning() && self.host.can_ask()
    }
    /// A rejection is the end of the turn: the user says how to go on. So is no answer: the model would only present
    /// the plan again to nobody.
    fn return_direct(&self) -> bool {
        self.ends_turn.load(Ordering::SeqCst)
    }
    /// It changes nothing itself; what changes the mode is the user's answer.
    fn read_only(&self) -> bool {
        true
    }
    /// One plan at a time.
    fn parallel_safe(&self) -> bool {
        false
    }
    fn own_tool(&self) -> bool {
        true
    }
}

// ----- the session's side -----

impl PlanHost for SessionAccess {
    fn planning(&self) -> bool {
        let session = self.session.upgrade();
        session.is_some_and(|session| session.mode() == Mode::Plan)
    }
    fn can_ask(&self) -> bool {
        let session = self.session.upgrade();
        session.is_some_and(|session| session.state.lock().options.interactive)
    }
    fn last_plan(&self) -> Option<SessionPlan> {
        self.session.upgrade()?.state.lock().plan.clone()
    }
}

/// The tools with which the session's agent waits for the user. Each hides itself while it cannot
/// be used.
pub(super) fn asking_tools(session: &Arc<Session>) -> [Arc<dyn ToolBackend>; 2] {
    let weak = Arc::downgrade(session);
    let limit: AnswerLimit = Arc::new({
        let session = weak.clone();
        move || session.upgrade().and_then(|session| session.answer_limit())
    });
    let can_ask = Arc::new({
        let session = weak;
        move || {
            session
                .upgrade()
                .is_some_and(|session| session.can_ask_questions())
        }
    });
    let pauses = &session.pauses;
    [
        Arc::new(AskUserTool::new(pauses.clone(), can_ask, limit.clone())),
        Arc::new(PresentPlanTool::new(
            pauses.clone(),
            session_access(session),
            limit,
        )),
    ]
}

impl Session {
    pub(super) fn settle_question(
        &self,
        request_id: &str,
        answer: QuestionAnswer,
    ) -> Result<QuestionOutcome, UiError> {
        self.open_request(ItemKind::Question, request_id, |ask| {
            matches!(ask, Ask::Question(_))
        })?;
        let QuestionAnswer {
            selected,
            text,
            declined,
        } = answer;
        if declined == Some(true) {
            if selected.is_some() || text.is_some() {
                return Err(UiError::invalid_argument(
                    "a question is answered or declined, not both",
                ));
            }
            let declined = self.pauses.decline(request_id);
            self.told(ItemKind::Question, request_id, declined)?;
            return Ok(QuestionOutcome::Declined);
        }
        let answer = json!({"selected": selected.unwrap_or_default(), "text": text});
        let answered = self.pauses.answer(request_id, &answer);
        self.told(ItemKind::Question, request_id, answered)?;
        Ok(QuestionOutcome::Answered)
    }

    pub(super) fn settle_plan(
        &self,
        request_id: &str,
        answer: &PlanAnswer,
    ) -> Result<PlanOutcome, UiError> {
        self.open_request(ItemKind::Plan, request_id, |ask| {
            matches!(ask, Ask::Plan(_))
        })?;
        let answered = self.pauses.answer(request_id, &json!(answer));
        self.told(ItemKind::Plan, request_id, answered)?;
        Ok(match answer.decision {
            Decision::Approved => PlanOutcome::Approved,
            Decision::Rejected => PlanOutcome::Rejected,
            Decision::ChangesRequested => PlanOutcome::ChangesRequested,
        })
    }

    /// Whether `request_id` is an open request of this kind.
    fn open_request(
        &self,
        kind: ItemKind,
        request_id: &str,
        is: impl Fn(&Ask) -> bool,
    ) -> Result<(), UiError> {
        let open = self.pauses.pending();
        if open.iter().any(|r| r.id == request_id && is(&r.ask)) {
            return Ok(());
        }
        Err(UiError::item_not_found(kind, request_id))
    }

    fn told(
        &self,
        kind: ItemKind,
        request_id: &str,
        how: Result<(), PauseError>,
    ) -> Result<(), UiError> {
        how.map_err(|error| match error {
            PauseError::InvalidAnswer { message, allowed } => UiError::invalid_argument(message)
                .with_details(json!({"request_id": request_id, "allowed": allowed})),
            PauseError::Unstored => self.unstored_error(),
            PauseError::Overtaken => UiError::conflict(error.to_string()),
            // settled just now by someone else
            _ => UiError::item_not_found(kind, request_id),
        })
    }
}
