//! A tool call that waits for the user: one registry of open requests, shared by a question
//! (`ask_user`), a presented plan and a permission request.
//!
//! The call opens a request and awaits its [`Waiter`]; the turn goes on in the same task when the
//! request is settled. Every opened request is settled exactly once, by whichever comes first: an
//! answer, a refusal to answer, a withdrawal (cancel, close), its time limit, or
//! the end of the call that waits (its waiter is dropped). The [`PauseObserver`] records both
//! ends; it is told of the settling before the call goes on, so a log never shows what the answer
//! led to before the answer.
//!
//! Secrets are masked here, in what is asked and in the texts of an answer: nobody is shown one,
//! none is stored, and the model reads what is stored.
//!
//! Answers are checked here, not by an adapter. One that does not fit leaves the request open and
//! says what would.
//!
//! Open requests are not stored apart from the log: the call that waited is gone after a restart,
//! so a load settles them as interrupted.

use ish_data_plane::acp::client::plan_options;
use ish_data_plane::events::{
    kind, payload, rfc3339, CoreEvent, Mode, PermissionAsk, PermissionOutcome, PermissionResolved,
    PlanOutcome, PlanResolved, QuestionOutcome, QuestionResolved,
};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

/// The most questions and plans open at once. (Permission requests are as many as the calls that
/// run at once.)
pub(crate) const MAX_OPEN: usize = 16;
pub(crate) const MAX_QUESTION_CHARS: usize = 4_000;
pub(crate) const MAX_OPTIONS: usize = 10;
pub(crate) const MAX_LABEL_CHARS: usize = 200;
pub(crate) const MAX_DESCRIPTION_CHARS: usize = 1_000;
/// The longest text of an answer (a question's, or the changes to a plan).
pub(crate) const MAX_ANSWER_BYTES: usize = 16 * 1024;
pub(crate) const MAX_PLAN_BYTES: usize = 64 * 1024;

// ----- what is asked -----

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct QuestionOption {
    /// Given by the core: "o1", "o2", ... in the order of the options.
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Question {
    pub question: String,
    pub options: Vec<QuestionOption>,
    /// More than one option may be chosen.
    pub multiple: bool,
    /// The user may write an answer, instead of or next to an option.
    pub allow_text: bool,
}

impl Question {
    /// `options` as (label, description). Without options the answer is free text.
    pub(crate) fn new(
        question: &str,
        options: Vec<(String, Option<String>)>,
        multiple: bool,
        allow_text: bool,
    ) -> Result<Self, String> {
        let made = Self {
            question: question.trim().to_string(),
            allow_text: allow_text || options.is_empty(),
            multiple,
            options: options
                .into_iter()
                .enumerate()
                .map(|(index, (label, description))| QuestionOption {
                    id: format!("o{}", index + 1),
                    label: label.trim().to_string(),
                    description: description.filter(|text| !text.trim().is_empty()),
                })
                .collect(),
        };
        made.check()?;
        Ok(made)
    }

    fn check(&self) -> Result<(), String> {
        if self.question.trim().is_empty() {
            return Err("the question is empty".into());
        }
        at_most("the question", &self.question, MAX_QUESTION_CHARS)?;
        if self.options.len() > MAX_OPTIONS {
            return Err(format!("a question has at most {MAX_OPTIONS} options"));
        }
        if self.options.is_empty() && self.multiple {
            return Err("multiple needs options to choose from".into());
        }
        if self.options.is_empty() && !self.allow_text {
            return Err("a question without options is answered with text".into());
        }
        let mut labels = HashSet::new();
        for option in &self.options {
            if option.label.is_empty() {
                return Err("an option's label is empty".into());
            }
            at_most("an option's label", &option.label, MAX_LABEL_CHARS)?;
            if let Some(description) = &option.description {
                at_most(
                    "an option's description",
                    description,
                    MAX_DESCRIPTION_CHARS,
                )?;
            }
            if !labels.insert(option.label.as_str()) {
                return Err(format!("two options have the label '{}'", option.label));
            }
        }
        Ok(())
    }

    fn answer(&self, given: GivenAnswer) -> Result<Answer, String> {
        let text = given.text.filter(|text| !text.trim().is_empty());
        let mut seen = HashSet::new();
        for id in &given.selected {
            if !self.options.iter().any(|option| &option.id == id) {
                return Err(format!("there is no option '{id}'"));
            }
            if !seen.insert(id.as_str()) {
                return Err(format!("option '{id}' is given twice"));
            }
        }
        if given.selected.len() > 1 && !self.multiple {
            return Err("only one option can be chosen".into());
        }
        if let Some(text) = &text {
            if !self.allow_text {
                return Err("this question takes no text, only its options".into());
            }
            within("the answer", text, MAX_ANSWER_BYTES)?;
        }
        if given.selected.is_empty() && text.is_none() {
            return Err("the answer is empty".into());
        }
        Ok(Answer::Question {
            selected: given.selected,
            text,
        })
    }
}

fn at_most(what: &str, text: &str, limit: usize) -> Result<(), String> {
    if text.chars().count() > limit {
        return Err(format!("{what} is longer than {limit} characters"));
    }
    Ok(())
}

pub(crate) fn within(what: &str, text: &str, limit: usize) -> Result<(), String> {
    if text.len() > limit {
        return Err(format!("{what} is longer than {limit} bytes"));
    }
    Ok(())
}

/// A plan the agent presents, to be started, rejected or changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PlanAsk {
    /// Counted from 1, up by one each time the plan is presented again.
    pub revision: u64,
    /// Markdown.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Ask {
    Question(Question),
    Plan(PlanAsk),
    Permission(Box<PermissionAsk>),
}

impl Ask {
    fn check(&self) -> Result<(), String> {
        match self {
            Ask::Question(question) => question.check(),
            Ask::Plan(ask) if ask.text.trim().is_empty() => Err("the plan is empty".into()),
            Ask::Plan(ask) => within("the plan", &ask.text, MAX_PLAN_BYTES),
            Ask::Permission(ask) => {
                let options = &ask.options;
                let ids: HashSet<&str> = options.iter().map(|o| o.option_id.as_str()).collect();
                if options.is_empty() || ids.len() != options.len() || ids.contains("") {
                    return Err("a permission request needs options with different ids".into());
                }
                Ok(())
            }
        }
    }

    /// With its texts masked.
    fn masked(mut self, mask: &dyn Fn(&str) -> String) -> Self {
        match &mut self {
            Ask::Question(question) => {
                question.question = mask(&question.question);
                for option in &mut question.options {
                    option.label = mask(&option.label);
                    option.description = option.description.as_deref().map(mask);
                }
            }
            Ask::Plan(ask) => ask.text = mask(&ask.text),
            Ask::Permission(ask) => {
                let given = ask.clone();
                ask.title = mask(&ask.title);
                crate::batch::mask_texts(&mut ask.arguments, &mask);
                for location in &mut ask.locations {
                    crate::batch::mask_texts(location, &mask);
                }
                if let Some(diff) = &mut ask.diff {
                    diff.path = mask(&diff.path);
                    diff.old_text = diff.old_text.as_deref().map(mask);
                    diff.new_text = mask(&diff.new_text);
                }
                if let Some(unconfined) = &mut ask.unconfined {
                    unconfined.reason = mask(&unconfined.reason);
                }
                ask.masked |= *ask != given;
            }
        }
        self
    }

    /// What an answer may be, for the error of one that does not fit.
    pub(crate) fn allowed(&self) -> Value {
        match self {
            Ask::Question(question) => json!({
                "selected": question.options.iter().map(|o| &o.id).collect::<Vec<_>>(),
                "multiple": question.multiple,
                "text": question.allow_text,
            }),
            Ask::Plan(_) => json!({
                "decision": ["approved", "rejected", "changes_requested"],
                "mode": ["auto", "ask"],
            }),
            Ask::Permission(ask) => {
                json!({"option_id": ask.options.iter().map(|o| &o.option_id).collect::<Vec<_>>()})
            }
        }
    }

    /// Read `answer` as an answer to this.
    fn read(&self, answer: &Value) -> Result<Answer, String> {
        fn parse<T: serde::de::DeserializeOwned>(answer: &Value) -> Result<T, String> {
            serde_json::from_value(answer.clone()).map_err(|error| error.to_string())
        }
        match self {
            Ask::Question(question) => question.answer(parse(answer)?),
            Ask::Plan(_) => {
                let GivenDecision {
                    decision,
                    mode,
                    text,
                } = parse(answer)?;
                let text = text.filter(|text| !text.trim().is_empty());
                if let Some(text) = &text {
                    within("the text", text, MAX_ANSWER_BYTES)?;
                }
                let decision = match (decision, mode, text) {
                    (Decision::Approved, Some(mode), None) => PlanDecision::Approved { mode },
                    (Decision::Approved, None, _) => {
                        return Err("an approval names the mode to start in".into())
                    }
                    (Decision::Approved, _, Some(_)) => {
                        return Err("an approval takes no text; ask for changes instead".into())
                    }
                    (_, Some(_), _) => return Err("only an approval names a mode".into()),
                    (Decision::Rejected, None, text) => PlanDecision::Rejected { text },
                    (Decision::ChangesRequested, None, Some(text)) => {
                        PlanDecision::Changes { text }
                    }
                    (Decision::ChangesRequested, None, None) => {
                        return Err("say what to change in the plan".into())
                    }
                };
                Ok(Answer::Plan(decision))
            }
            Ask::Permission(ask) => {
                let GivenChoice { option_id } = parse(answer)?;
                if !ask
                    .options
                    .iter()
                    .any(|option| option.option_id == option_id)
                {
                    return Err(format!("there is no option '{option_id}'"));
                }
                Ok(Answer::Permission { option_id })
            }
        }
    }
}

// ----- what is answered -----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GivenAnswer {
    #[serde(default)]
    selected: Vec<String>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Approved,
    Rejected,
    ChangesRequested,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GivenDecision {
    decision: Decision,
    #[serde(default)]
    mode: Option<StartMode>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GivenChoice {
    option_id: String,
}

/// The mode an approved plan is carried out in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StartMode {
    Auto,
    Ask,
}

impl From<StartMode> for Mode {
    fn from(mode: StartMode) -> Self {
        match mode {
            StartMode::Auto => Self::Auto,
            StartMode::Ask => Self::Ask,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub(crate) enum PlanDecision {
    Approved { mode: StartMode },
    Rejected { text: Option<String> },
    Changes { text: String },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum Answer {
    Question {
        /// Ids of the chosen options, as the user gave them.
        selected: Vec<String>,
        text: Option<String>,
    },
    Plan(PlanDecision),
    Permission {
        option_id: String,
    },
}

impl Answer {
    fn masked(self, mask: &dyn Fn(&str) -> String) -> Self {
        let masked = |text: Option<String>| text.as_deref().map(mask);
        match self {
            Answer::Question { selected, text } => Answer::Question {
                selected,
                text: masked(text),
            },
            Answer::Plan(PlanDecision::Rejected { text }) => {
                Answer::Plan(PlanDecision::Rejected { text: masked(text) })
            }
            Answer::Plan(PlanDecision::Changes { text }) => {
                Answer::Plan(PlanDecision::Changes { text: mask(&text) })
            }
            other => other,
        }
    }
}

/// How a request ended.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "outcome", content = "answer", rename_all = "snake_case")]
pub(crate) enum Settled {
    Answered(Answer),
    /// The user chose not to answer.
    Declined,
    /// The turn or the waiting call was cancelled.
    Cancelled,
    /// The session was closed.
    Closed,
    TimedOut,
}

/// Why open requests are taken back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Withdrawal {
    Cancelled,
    Closed,
}

impl From<Withdrawal> for Settled {
    fn from(why: Withdrawal) -> Self {
        match why {
            Withdrawal::Cancelled => Settled::Cancelled,
            Withdrawal::Closed => Settled::Closed,
        }
    }
}

// ----- the registry -----

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PauseRequest {
    pub id: String,
    /// The tool call that waits.
    pub tool_call_id: Option<String>,
    /// The subagent that asks; `None` for the session's own agent.
    pub from: Option<String>,
    /// The call that runs that subagent; its events belong to it, and so do those of the request.
    #[serde(skip)]
    pub parent_call: Option<String>,
    pub ask: Ask,
    /// When it is settled as timed out (an RFC 3339 text).
    pub expires_at: Option<String>,
}

impl PauseRequest {
    /// A request of the tool call running on this task, under a new id: the call's id and, inside
    /// a subagent's run, that subagent's name are filled in.
    pub(crate) fn here(ask: Ask) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            tool_call_id: crate::subagents::CURRENT_CALL
                .try_with(|scope| scope.call_id.clone())
                .ok(),
            from: crate::subagents::current_delegation()
                .filter(|state| state.depth > 1)
                .and_then(|state| state.chain.last().cloned()),
            parent_call: crate::subagents::call_of_run(),
            ask,
            expires_at: None,
        }
    }

    /// The same request, which ends after `limit` ([`Waiter::wait`] keeps the time).
    pub(crate) fn for_at_most(mut self, limit: Option<Duration>) -> Self {
        self.expires_at = limit
            .and_then(|limit| i64::try_from(limit.as_millis()).ok())
            .map(|limit| rfc3339(super::SessionStore::now_ms().saturating_add(limit)));
        self
    }

    /// The payload of the event that says the request is open.
    pub(crate) fn payload(&self) -> Value {
        let mut payload = match &self.ask {
            Ask::Question(question) => json!(question),
            Ask::Plan(plan) => {
                let mut payload = json!(plan);
                payload["options"] = plan_options();
                payload
            }
            Ask::Permission(ask) => json!(ask),
        };
        payload["request_id"] = json!(self.id);
        if let Some(call) = self.call() {
            payload["tool_call_id"] = json!(call);
        }
        if let Some(from) = &self.from {
            payload["from"] = json!(from);
        }
        if let Some(at) = &self.expires_at {
            payload["expires_at"] = json!(at);
        }
        payload
    }

    /// The kind of that event, and of the one that says how the request ended.
    pub(crate) fn kinds(&self) -> (&'static str, &'static str) {
        match self.ask {
            Ask::Question(_) => (kind::QUESTION_REQUESTED, kind::QUESTION_RESOLVED),
            Ask::Plan(_) => (kind::PLAN_PRESENTED, kind::PLAN_RESOLVED),
            Ask::Permission(_) => (kind::PERMISSION_REQUESTED, kind::PERMISSION_RESOLVED),
        }
    }

    /// The payload of the event that says how the request ended.
    pub(crate) fn resolution(&self, how: &Settled) -> Value {
        let request_id = self.id.clone();
        match &self.ask {
            Ask::Question(_) => {
                let (outcome, selected, text) = match how {
                    Settled::Answered(Answer::Question { selected, text }) => {
                        let selected = Some(selected.clone());
                        (QuestionOutcome::Answered, selected, text.clone())
                    }
                    Settled::Declined => (QuestionOutcome::Declined, None, None),
                    Settled::Closed => (QuestionOutcome::Interrupted, None, None),
                    Settled::TimedOut => (QuestionOutcome::TimedOut, None, None),
                    _ => (QuestionOutcome::Cancelled, None, None),
                };
                payload(&QuestionResolved {
                    request_id,
                    outcome,
                    selected,
                    text,
                })
            }
            Ask::Plan(_) => {
                let (outcome, mode, text) = match how {
                    Settled::Answered(Answer::Plan(PlanDecision::Approved { mode })) => {
                        (PlanOutcome::Approved, Some((*mode).into()), None)
                    }
                    Settled::Answered(Answer::Plan(PlanDecision::Rejected { text })) => {
                        (PlanOutcome::Rejected, None, text.clone())
                    }
                    Settled::Answered(Answer::Plan(PlanDecision::Changes { text })) => {
                        (PlanOutcome::ChangesRequested, None, Some(text.clone()))
                    }
                    Settled::Closed => (PlanOutcome::Interrupted, None, None),
                    Settled::TimedOut => (PlanOutcome::TimedOut, None, None),
                    _ => (PlanOutcome::Cancelled, None, None),
                };
                payload(&PlanResolved {
                    request_id,
                    outcome,
                    mode,
                    text,
                })
            }
            Ask::Permission(_) => payload(&PermissionResolved {
                request_id: Some(request_id),
                tool_call_id: self.call(),
                outcome: match how {
                    Settled::Answered(Answer::Permission { option_id }) => {
                        PermissionOutcome::parse(option_id).unwrap_or(PermissionOutcome::Cancelled)
                    }
                    Settled::Closed => PermissionOutcome::Interrupted,
                    Settled::TimedOut => PermissionOutcome::TimedOut,
                    _ => PermissionOutcome::Cancelled,
                },
                rule_id: None,
                hook_id: None,
            }),
        }
    }

    /// The event that settles a request left open by a process that ended, from the event that
    /// opened it. `None`: it opened no request.
    pub(crate) fn interrupted(opened: &CoreEvent) -> Option<(&'static str, Value)> {
        let request_id = opened.payload_str("request_id")?.to_string();
        Some(match opened.kind.as_str() {
            kind::QUESTION_REQUESTED => {
                let resolved = QuestionResolved {
                    request_id,
                    outcome: QuestionOutcome::Interrupted,
                    selected: None,
                    text: None,
                };
                (kind::QUESTION_RESOLVED, payload(&resolved))
            }
            kind::PLAN_PRESENTED => {
                let resolved = PlanResolved {
                    request_id,
                    outcome: PlanOutcome::Interrupted,
                    mode: None,
                    text: None,
                };
                (kind::PLAN_RESOLVED, payload(&resolved))
            }
            kind::PERMISSION_REQUESTED => {
                let call = opened.payload_str("tool_call_id");
                let resolved = PermissionResolved {
                    request_id: Some(request_id),
                    tool_call_id: call.filter(|id| !id.is_empty()).map(str::to_string),
                    outcome: PermissionOutcome::Interrupted,
                    rule_id: None,
                    hook_id: None,
                };
                (kind::PERMISSION_RESOLVED, payload(&resolved))
            }
            _ => return None,
        })
    }

    /// The call that waits, when it is known.
    fn call(&self) -> Option<String> {
        self.tool_call_id.clone().filter(|id| !id.is_empty())
    }
}

/// How long a request opened now waits; `None`: until it is answered or taken back.
pub(crate) type AnswerLimit = Arc<dyn Fn() -> Option<Duration> + Send + Sync>;

/// Whether the running call is one of a subagent, in the turn or in the background.
pub(crate) fn in_subagent() -> bool {
    crate::subagents::current_delegation().is_some_and(|state| state.depth > 1)
}

/// Records both ends of a request. Called without the registry locked.
pub(crate) trait PauseObserver: Send + Sync {
    /// `request` is open. False when that could not be stored: the request is then refused, and
    /// [`Self::settled`] is not called for it.
    fn opened(&self, request: &PauseRequest) -> bool;
    /// `request` ended; called once, after [`Self::opened`] returned, before its call goes on.
    /// An error when that could not be stored, or came too late: an answer then counts for nothing.
    fn settled(&self, request: &PauseRequest, how: &Settled) -> Result<(), PauseError>;
    /// `text` with the secrets in it masked.
    fn mask(&self, text: &str) -> String;
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub(crate) enum PauseError {
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{MAX_OPEN} requests to the user are open already; wait for their answers")]
    TooMany,
    #[error("the session is closed")]
    Closed,
    #[error("the request could not be stored")]
    Unstored,
    /// The request ended as cancelled, not with the answer.
    #[error("the mode was changed: the plan is not approved")]
    Overtaken,
    #[error("no open request '{0}'")]
    Unknown(String),
    #[error("{message} (allowed: {allowed})")]
    InvalidAnswer { message: String, allowed: Value },
}

struct Open {
    request: PauseRequest,
    tx: oneshot::Sender<Settled>,
    /// The observer has not returned from `opened` yet. An answer waits for that; a withdrawal
    /// that comes meanwhile is kept here, so the two are recorded in order.
    announcing: bool,
    early: Option<Settled>,
}

#[derive(Default)]
struct Registry {
    open: Vec<Open>,
    closed: bool,
}

pub(crate) struct Pauses {
    registry: Mutex<Registry>,
    /// Told when a request is announced.
    announced: Condvar,
    observer: Arc<dyn PauseObserver>,
}

impl Pauses {
    pub(crate) fn new(observer: Arc<dyn PauseObserver>) -> Arc<Self> {
        Arc::new(Self {
            registry: Mutex::default(),
            announced: Condvar::new(),
            observer,
        })
    }

    /// `text` as a request or an answer holds it.
    pub(crate) fn mask(&self, text: &str) -> String {
        self.observer.mask(text)
    }

    pub(crate) fn open(self: &Arc<Self>, mut request: PauseRequest) -> Result<Waiter, PauseError> {
        request.ask.check().map_err(PauseError::InvalidRequest)?;
        request.ask = request.ask.masked(&|text| self.mask(text));
        let id = request.id.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut registry = self.registry.lock();
            if registry.closed {
                return Err(PauseError::Closed);
            }
            let permission = |request: &PauseRequest| matches!(request.ask, Ask::Permission(_));
            let others = registry.open.iter().filter(|o| !permission(&o.request));
            if !permission(&request) && others.count() >= MAX_OPEN {
                return Err(PauseError::TooMany);
            }
            if registry.open.iter().any(|open| open.request.id == id) {
                return Err(PauseError::InvalidRequest(format!(
                    "the request '{id}' is open already"
                )));
            }
            // Before it is announced: an answer may come as soon as it is.
            registry.open.push(Open {
                request: request.clone(),
                tx,
                announcing: true,
                early: None,
            });
        }
        let stored = self.observer.opened(&request);
        let early = {
            let mut registry = self.registry.lock();
            let at = registry
                .open
                .iter()
                .position(|open| open.request.id == id)
                .expect("a request stays registered while it is announced");
            self.announced.notify_all();
            if !stored {
                registry.open.remove(at);
                return Err(PauseError::Unstored);
            }
            let open = &mut registry.open[at];
            open.announcing = false;
            open.early.take()
        };
        if let Some(how) = early {
            self.settle(&id, how);
        }
        Ok(Waiter {
            pauses: self.clone(),
            id,
            rx,
        })
    }

    /// Settle `id`; false when it is not open (any more).
    fn settle(&self, id: &str, how: Settled) -> bool {
        self.settle_with(id, false, |_| Ok(how)).is_ok()
    }

    /// `told`: the caller is told that it is stored, so it waits until the request itself is.
    fn settle_with(
        &self,
        id: &str,
        told: bool,
        how: impl FnOnce(&Ask) -> Result<Settled, PauseError>,
    ) -> Result<(), PauseError> {
        let (open, how) = {
            let mut registry = self.registry.lock();
            let at = loop {
                let mut open = registry.open.iter();
                let at = open
                    .position(|open| open.request.id == id && open.early.is_none())
                    .ok_or_else(|| PauseError::Unknown(id.to_string()))?;
                if !(told && registry.open[at].announcing) {
                    break at;
                }
                self.announced.wait(&mut registry);
            };
            let how = how(&registry.open[at].request.ask)?;
            if registry.open[at].announcing {
                registry.open[at].early = Some(how);
                return Ok(());
            }
            (registry.open.remove(at), how)
        };
        let stored = self.observer.settled(&open.request, &how);
        // An answer the store does not have was not given.
        let told = match (&stored, &how) {
            (Err(PauseError::Overtaken), _) => Settled::Cancelled,
            (Err(_), Settled::Answered(_)) => Settled::Closed,
            _ => how,
        };
        // Nobody waits any more when the call was dropped just now.
        let _ = open.tx.send(told);
        stored
    }

    /// Answer request `id`. A question takes `{selected: [option ids], text?}`, a plan
    /// `{decision: approved|rejected|changes_requested, mode?, text?}`, a permission request
    /// `{option_id}`. Returned without an error, the answer is stored.
    pub(crate) fn answer(&self, id: &str, answer: &Value) -> Result<(), PauseError> {
        self.settle_with(id, true, |ask| {
            ask.read(answer)
                .map(|answer| Settled::Answered(answer.masked(&|text| self.mask(text))))
                .map_err(|message| PauseError::InvalidAnswer {
                    message,
                    allowed: ask.allowed(),
                })
        })
    }

    /// Decide on the plan that waits, if one does.
    pub(crate) fn decide_plan(&self, decision: PlanDecision) -> Result<bool, PauseError> {
        let open = self.pending();
        let Some(plan) = open.iter().find(|r| matches!(r.ask, Ask::Plan(_))) else {
            return Ok(false);
        };
        let decided = Settled::Answered(Answer::Plan(decision));
        match self.settle_with(&plan.id, true, |_| Ok(decided)) {
            Ok(()) => Ok(true),
            // Settled just now by someone else.
            Err(PauseError::Unknown(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The user does not want to answer the question `id`.
    pub(crate) fn decline(&self, id: &str) -> Result<(), PauseError> {
        self.settle_with(id, true, |ask| match ask {
            Ask::Question(_) => Ok(Settled::Declined),
            _ => Err(PauseError::InvalidAnswer {
                message: "only a question can be declined".into(),
                allowed: ask.allowed(),
            }),
        })
    }

    /// Take back every open request. After a close no request can be opened any more.
    pub(crate) fn withdraw_all(&self, why: Withdrawal) {
        let ids: Vec<String> = {
            let mut registry = self.registry.lock();
            registry.closed |= why == Withdrawal::Closed;
            let open = registry.open.iter();
            open.map(|open| open.request.id.clone()).collect()
        };
        for id in ids {
            self.settle(&id, why.into());
        }
    }

    /// Take back the open questions: nobody is left who could be shown one.
    pub(crate) fn withdraw_questions(&self) {
        for request in self.pending() {
            if matches!(request.ask, Ask::Question(_)) {
                self.settle(&request.id, Settled::Cancelled);
            }
        }
    }

    /// Take back request `id`, doing `also` in the same step; false, and nothing is done, when it
    /// is not open any more.
    pub(crate) fn withdraw(&self, id: &str, also: impl FnOnce()) -> bool {
        let taken = self.settle_with(id, false, |_| {
            also();
            Ok(Settled::Cancelled)
        });
        !matches!(taken, Err(PauseError::Unknown(_)))
    }

    /// The open requests, oldest first.
    pub(crate) fn pending(&self) -> Vec<PauseRequest> {
        let registry = self.registry.lock();
        let open = registry.open.iter().filter(|open| open.early.is_none());
        open.map(|open| open.request.clone()).collect()
    }
}

/// What a call that waited `limit` in vain says.
pub(crate) fn no_answer(limit: Option<Duration>) -> String {
    let seconds = limit.unwrap_or_default().as_secs();
    format!("No answer within {seconds} seconds.")
}

/// The waiting side of a request. Dropped before the request is settled (the call was cancelled),
/// it settles it as cancelled.
pub(crate) struct Waiter {
    pauses: Arc<Pauses>,
    id: String,
    rx: oneshot::Receiver<Settled>,
}

impl Waiter {
    /// Wait until the request is settled, at most `limit` (`None`: as long as it takes).
    pub(crate) async fn wait(mut self, limit: Option<Duration>) -> Settled {
        if let Some(limit) = limit {
            match tokio::time::timeout(limit, &mut self.rx).await {
                Ok(how) => return how.unwrap_or(Settled::Cancelled),
                // An answer that came first wins: then this settles nothing.
                Err(_) => self.pauses.settle(&self.id, Settled::TimedOut),
            };
        }
        (&mut self.rx).await.unwrap_or(Settled::Cancelled)
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        self.pauses.settle(&self.id, Settled::Cancelled);
    }
}
