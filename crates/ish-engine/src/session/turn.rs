//! One turn of a session: build the agent, run the loop with the session's cancellation token,
//! translate the loop's [`StreamEvent`]s into core events, and end the turn with `turn_end`.

use super::checkpoints::{Before, TurnCheckpoint};
use super::commands::{Asked, BuiltIn};
use super::gate::GatedTool;
use super::queue::{HoldReason, QueueError, QueueState, QueuedMessage};
use super::queue_ops::TurnOwner;
use super::store::{archive_texts, SessionState};
use super::{ActiveTurn, InFlightCall, Session, SessionFiles, TurnAgent, TurnBuild, TurnHooks};
use crate::steering::{Continue, SafePoint, SafePoints, Steer};
use crate::types::{AgentResult, ChatMessage, MessagePart, StreamEvent};
use crate::CoreRunner;
use futures::FutureExt;
use ish_caps::output_mask::Reach;
use ish_data_plane::approvals::RunSpent;
use ish_data_plane::events::{
    kind, payload, tool_locations, CompactStatus, CompactionTrigger, ContentPart, ForkedFiles,
    Mode, PermissionResolved, RefusedBy, SessionMeter, StopReason, ToolKind, TurnSource, TurnStart,
    UiError,
};
use ish_data_plane::masking::SecretMasker;
use ish_data_plane::redact::{Redactor, StreamRedactor};
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

tokio::task_local! {
    /// The session whose turn is running on this task: lets a subagent's run forward its events.
    static CURRENT_SESSION: Arc<Session>;
}

/// Forward an event a subagent produced to its parent's session stream. `Ok(false)` outside a
/// session turn. Each forwarded event gets the parent's next `sequence`, `parent_tool_call_id`,
/// and keeps the subagent's own `sequence` as `child_sequence`. An event of a kind a session does
/// not know is refused: it would reach no client.
pub fn forward_child_event(parent_tool_call_id: &str, event: StreamEvent) -> Result<bool, UiError> {
    let name = event.event_type.as_str();
    // what a loop sends beside the kinds of a session
    let of_a_loop = matches!(
        name,
        "thinking" | "reasoning" | "done" | "approval_required"
    );
    if !of_a_loop && !kind::ALL.contains(&name) {
        return Err(UiError::invalid_argument(format!(
            "a session has no event of kind '{name}'"
        )));
    }
    Ok(CURRENT_SESSION
        .try_with(|session| session.forward_child_event(parent_tool_call_id, event))
        .is_ok())
}

/// The current turn's session, captured so a spawned task can keep forwarding child events:
/// `let scope = current_scope(); tokio::spawn(async move { match scope { Some(s) => s.run(work).await, None => work.await } })`.
#[derive(Clone)]
pub struct SessionScope {
    session: Arc<Session>,
    /// The call the work is part of ([`ish_caps::jobs::JobOwner::call`]).
    call: Vec<String>,
}

impl SessionScope {
    pub(super) fn of(session: &Arc<Session>) -> Self {
        Self {
            session: session.clone(),
            call: Vec::new(),
        }
    }

    pub(crate) fn session(&self) -> &Arc<Session> {
        &self.session
    }

    pub async fn run<F: std::future::Future>(&self, future: F) -> F::Output {
        let owner = Some(self.session.job_owner(self.call.clone()));
        let access = Some(super::plan::access(&self.session));
        CURRENT_SESSION
            .scope(
                self.session.clone(),
                self.session.reaching(ish_caps::jobs::with_job_owner(
                    owner,
                    crate::access::within(access, future),
                )),
            )
            .await
    }
}

pub fn current_scope() -> Option<SessionScope> {
    CURRENT_SESSION
        .try_with(|session| SessionScope {
            session: session.clone(),
            call: ish_caps::jobs::current_job_owner().map_or_else(Vec::new, |owner| owner.call),
        })
        .ok()
}

/// What a call is shown to a person as. A path in the session's folder `cwd` is shown relative to it, one outside it
/// with its full path; both as the file tools find them ([`resolve`]). One that the model wrote relative stays as it is.
pub(crate) fn tool_title(tool: &str, arguments: &Value, cwd: Option<&str>) -> String {
    let command = arguments.get("command").and_then(Value::as_str);
    if let Some(command) = command {
        let first: String = command
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        return first;
    }
    match tool_locations(arguments)
        .first()
        .and_then(|l| l["path"].as_str().map(str::to_string))
    {
        Some(path) => format!("{tool} {}", shown_path(&path, cwd)),
        None => tool.to_string(),
    }
}

fn shown_path(path: &str, cwd: Option<&str>) -> String {
    let (Some(cwd), true) = (cwd, std::path::Path::new(path).is_absolute()) else {
        return path.to_string();
    };
    let file = resolve(None, path);
    match file.strip_prefix(resolve(None, cwd)) {
        Ok(inside) if inside.as_os_str().is_empty() => ".".to_string(),
        Ok(inside) => inside.to_string_lossy().into_owned(),
        Err(_) => file.to_string_lossy().into_owned(),
    }
}

/// The turn slot, as the turn that holds it sees it.
pub(super) struct Slot {
    pub cancel: CancellationToken,
    pub done: Arc<CancellationToken>,
}

/// The slot of a turn that is being prepared. A prompt that is refused or whose caller goes away
/// (its future is dropped) lets go of it, and what waits behind it runs.
pub(super) struct Preparing {
    session: Arc<Session>,
    slot: Option<Slot>,
}

impl Preparing {
    pub(super) fn new(session: &Arc<Session>, slot: Slot) -> Self {
        Self {
            session: session.clone(),
            slot: Some(slot),
        }
    }

    /// The turn has started: its end lets go of the slot.
    pub(super) fn started(mut self) -> Slot {
        self.slot.take().expect("held until here")
    }
}

impl std::ops::Deref for Preparing {
    type Target = Slot;
    fn deref(&self) -> &Slot {
        self.slot.as_ref().expect("held until it is started")
    }
}

impl Drop for Preparing {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.session.finish_turn(&slot.done);
            // Someone may have left a message behind it.
            self.session.run_waiting();
        }
    }
}

/// What a turn starts with.
pub(super) enum Message {
    /// A prompt whose start is recorded.
    Started(Box<StartedTurn>),
    /// The same for one that is a command.
    Command(Box<CommandTurn>),
    /// The next message of the queue.
    Waiting,
}

/// What building an agent gave. A factory that panics fails its turn like any panic in it.
pub(super) type Built = std::thread::Result<Result<TurnAgent, UiError>>;

/// What a session is set to when a turn starts. The whole turn runs with it; only the mode is read
/// again when the turn is built again.
pub(super) struct TurnSettings {
    config: BTreeMap<String, Value>,
    cwd: Option<String>,
    options: Option<Value>,
    folders: Vec<String>,
    settings: ish_data_plane::events::SessionSettings,
    sandbox: Option<ish_data_plane::events::SandboxMode>,
    unconfined_allowed: bool,
    client: Option<Arc<dyn super::ClientBackend>>,
    /// Set only while the agent of a turn that is to enter another mode is built.
    pub(super) entering: Option<Mode>,
}

pub(super) struct StartedTurn {
    turn_id: String,
    settings: TurnSettings,
    /// The message is the last one of the stored conversation; otherwise why it cannot be.
    stored: Result<(), crate::CoreRunnerError>,
    agent: Built,
}

/// A turn that runs a command and asks no model.
pub(super) struct CommandTurn {
    turn_id: String,
    /// The message, for the log.
    parts: Vec<ContentPart>,
    origin: TurnOrigin,
    command: BuiltIn,
    arguments: Result<String, String>,
}

impl CommandTurn {
    /// Start the turn in `state`. The conversation has nothing of it.
    fn record(&self, state: &mut SessionState, events: &mut Vec<(String, Value)>) {
        mark_prompt(state, &self.turn_id);
        events.push(start_event(&self.turn_id, &self.parts, &self.origin));
    }
}

fn mark_prompt(state: &mut SessionState, turn_id: &str) {
    state.prompt_mark = Some(super::fork::PromptMark {
        turn_id: turn_id.to_string(),
        epoch: state.history_epoch,
        messages: state.history.len(),
        undone: state.undone.clone(),
    });
}

fn start_event(turn_id: &str, parts: &[ContentPart], origin: &TurnOrigin) -> (String, Value) {
    let start = TurnStart {
        turn_id: turn_id.to_string(),
        prompt: parts.to_vec(),
        source: origin.source,
        message_id: origin.message_id.clone(),
        command: origin.command.clone(),
    };
    (kind::TURN_START.to_string(), payload(&start))
}

/// A message as the model gets it, with the turn it starts.
struct Opening {
    turn_id: String,
    parts: Vec<ContentPart>,
    message: Result<ChatMessage, crate::CoreRunnerError>,
    system_prompt: Option<String>,
    /// A copy of a session has none of the files that one's sandbox holds.
    files_stay_behind: bool,
    origin: TurnOrigin,
}

/// What starts a turn: a prompt, unless it says otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TurnOrigin {
    pub(super) source: TurnSource,
    /// The waiting message that starts it.
    pub(super) message_id: Option<String>,
    /// The command it runs, without the slash.
    pub(super) command: Option<String>,
}

impl TurnOrigin {
    fn prompt() -> Self {
        Self {
            source: TurnSource::Prompt,
            message_id: None,
            command: None,
        }
    }

    fn queued(message: &QueuedMessage) -> Self {
        Self {
            source: TurnSource::Queue,
            message_id: Some(message.id.clone()),
            command: None,
        }
    }

    fn command(self, name: &str) -> Self {
        Self {
            source: TurnSource::Command,
            command: Some(name.to_string()),
            ..self
        }
    }
}

/// The most files the line of [`told_of`] names.
const NAMED_FILES: usize = 50;

/// `message`, with a line before it that names the files the user took back since the last one.
fn told_of(restored: &[String], message: &ChatMessage) -> ChatMessage {
    let mut message = message.clone();
    if !restored.is_empty() {
        // a name cannot end the line, or add one
        let plain = |name: &String| {
            name.replace(
                |c: char| c.is_control() || "]\u{2028}\u{2029}".contains(c),
                "?",
            )
        };
        let named = restored.iter().take(NAMED_FILES).map(plain);
        let mut names = named.collect::<Vec<_>>().join(", ");
        if restored.len() > NAMED_FILES {
            names.push_str(&format!(" and {} more", restored.len() - NAMED_FILES));
        }
        let line = format!(
            "[The user took these files back to an earlier state since your last message; read \
             them again before you rely on what they held: {names}]"
        );
        message.content.insert(0, MessagePart::text(line));
    }
    message
}

impl Opening {
    /// `parts` for `agent`: within its model's image limits (those of an unknown model when there
    /// is no agent), with the secrets it knows masked.
    fn new(
        agent: &Built,
        parts: &[ContentPart],
        masker: Hider,
    ) -> impl std::future::Future<Output = Self> + Send + 'static {
        let agent = agent.as_ref().ok().and_then(|agent| agent.as_ref().ok());
        let limits = agent.and_then(|agent| agent.model.resolved_limits().image_limits);
        let system_prompt = agent.and_then(|agent| agent.system_prompt.clone());
        let files_stay_behind =
            agent.is_some_and(|agent| agent.config.files.forked() == ForkedFiles::SandboxNotCopied);
        let parts = masked_parts(parts.to_vec(), &masker);
        let opening = Self::prepared(parts, limits, system_prompt, masker);
        async move {
            Self {
                files_stay_behind,
                ..opening.await
            }
        }
    }

    async fn prepared(
        given: Vec<ContentPart>,
        limits: Option<ish_models::limits::ImageLimits>,
        system_prompt: Option<String>,
        masker: Hider,
    ) -> Self {
        let parts = message_parts(&given);
        let has_image = |part: &MessagePart| matches!(part, MessagePart::Image { .. });
        let parts = if parts.iter().any(has_image) {
            tokio::task::spawn_blocking(move || crate::prepare_prompt(parts, limits))
                .await
                .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
        } else {
            crate::prepare_prompt(parts, limits)
        };
        let message = parts.map(|parts| {
            let mut message = ChatMessage::with_parts("user", parts);
            mask_message(&mut message, &masker);
            message
        });
        Self {
            turn_id: uuid::Uuid::new_v4().to_string(),
            parts: given,
            message,
            // as it is stored; the run is told the agent's own
            system_prompt: system_prompt.map(|system| masker.mask(&system)),
            files_stay_behind: false,
            origin: TurnOrigin::prompt(),
        }
    }

    /// Start the turn in `state`: the message is in the conversation as the turn starts.
    fn record(
        &self,
        state: &mut SessionState,
        events: &mut Vec<(String, Value)>,
        checkpoint: Option<&TurnCheckpoint>,
    ) {
        let before = Before::of(state);
        if let Some(checkpoint) = checkpoint {
            checkpoint.end_restores(state);
        }
        if let Ok(message) = &self.message {
            let first = state.history.first();
            let first = first.and_then(|first| ChatMessage::deserialize(&**first).ok());
            let system = self.system_prompt.as_deref();
            // As the run puts it there, so the stored conversation has the positions of the run's.
            if crate::history_shape::lacks_system(first.as_ref(), system) {
                let system = json!(ChatMessage::system(system.unwrap_or_default()));
                if state.history.is_empty() {
                    state.history.push(system.into());
                } else {
                    let rest = std::mem::take(&mut state.history);
                    state.rewrite_history(std::iter::once(system.into()).chain(rest).collect());
                }
            }
            let restored = std::mem::take(&mut state.restored_files);
            mark_prompt(state, &self.turn_id);
            let mut message = told_of(&restored, message);
            let copied = state.forked_from.as_ref().map(|from| &from.session_id);
            if self.files_stay_behind && copied != state.told_of_files.as_ref() {
                state.told_of_files = copied.cloned();
                let note = MessagePart::Text {
                    text: super::apart::FORK_NOTE.into(),
                };
                message.content.insert(0, note);
            }
            state.history.push(json!(message).into());
        }
        events.push(start_event(&self.turn_id, &self.parts, &self.origin));
        if let Some(checkpoint) = checkpoint {
            checkpoint.record(&self.turn_id, &self.parts, before, state, events);
        }
        if self.origin.command.is_none() {
            state.title_from(&self.parts, events);
        }
    }

    fn started(self, agent: Built, settings: TurnSettings) -> StartedTurn {
        StartedTurn {
            turn_id: self.turn_id,
            settings,
            stored: self.message.map(drop),
            agent,
        }
    }
}

struct TurnOutcome {
    reason: StopReason,
    failure: Option<Value>,
    result: Option<Value>,
    partial_text: String,
    /// What the run returned. Without it (the run failed) the conversation stays as it was last
    /// stored.
    conversation: Option<(Vec<ChatMessage>, Arc<TurnPoints>)>,
}

impl TurnOutcome {
    fn new(reason: StopReason) -> Self {
        Self {
            reason,
            failure: None,
            result: None,
            partial_text: String::new(),
            conversation: None,
        }
    }
}

/// What one run of the loop starts from.
struct LegStart {
    /// The conversation; its messages are stored, in these positions.
    history: Vec<ChatMessage>,
    /// Its last message is the prompt.
    prompted: bool,
    spent: Option<RunSpent>,
    cwd: Option<String>,
}

/// How one run of the loop ended.
struct Leg {
    outcome: Result<AgentResult, crate::CoreRunnerError>,
    /// It stopped to be built again, having used this much.
    rebuild: Option<RunSpent>,
    text: String,
    points: Arc<TurnPoints>,
    host: Option<Arc<dyn TurnHooks>>,
    /// Kept until the end of the turn is recorded: letting go of its model and tools can take
    /// time, and nobody waits for that.
    _runner: CoreRunner,
}

/// The key of the session's own run among its [`ChunkStream`]s; a subagent's is its parent call.
const OWN_STREAM: &str = "";

/// The text a run streams, in chunks.
#[derive(Default)]
pub(super) struct ChunkStream {
    open: Option<OpenChunks>,
    /// The number of the last event a subagent's run sent.
    seen: Option<u64>,
    /// The number its next recorded event gets: a chunk may be held back, or show as two.
    next: Option<u64>,
}

/// An event of a subagent: its kind, its payload and its number in the run.
type ChildEvent = (String, Value, Option<u64>);

/// Chunks of one text: of one kind and one attempt, with nothing between them.
struct OpenChunks {
    kind: &'static str,
    attempt: Value,
    redactor: StreamRedactor,
}

impl ChunkStream {
    /// What can be shown now that `chunk` came.
    fn push(
        &mut self,
        kind: &'static str,
        chunk: &Value,
        redactor: &Redactor,
    ) -> Vec<(&'static str, Value)> {
        let attempt = &chunk["attempt"];
        let same = |open: &OpenChunks| open.kind == kind && open.attempt == *attempt;
        let mut shown = Vec::new();
        if !self.open.as_ref().is_some_and(same) {
            shown.extend(self.rest());
        }
        let open = self.open.get_or_insert_with(|| OpenChunks {
            kind,
            attempt: attempt.clone(),
            redactor: StreamRedactor::new(redactor),
        });
        let text = open
            .redactor
            .push(chunk["text"].as_str().unwrap_or_default());
        shown.extend(open.shown(text));
        shown
    }

    fn numbered(&mut self, kind: String, payload: Value) -> ChildEvent {
        let number = self.next;
        self.next = number.map(|number| number + 1);
        (kind, payload, number)
    }

    /// [`Self::rest`] of a subagent's text.
    fn end(&mut self) -> Option<ChildEvent> {
        let (kind, payload) = self.rest()?;
        Some(self.numbered(kind.to_string(), payload))
    }

    /// The text ended: what was held back of it.
    fn rest(&mut self) -> Option<(&'static str, Value)> {
        let mut open = self.open.take()?;
        let text = open.redactor.finish();
        open.shown(text)
    }
}

impl OpenChunks {
    fn shown(&self, text: String) -> Option<(&'static str, Value)> {
        let payload = || json!({"text": text, "attempt": self.attempt});
        (!text.is_empty()).then(|| (self.kind, payload()))
    }
}

/// The safe points of a session's run: each stores the conversation so far.
struct TurnPoints {
    session: Arc<Session>,
    /// The masker the run was built with.
    masker: Hider,
    archives: Arc<Mutex<BTreeMap<String, String>>>,
    kept: Mutex<Kept>,
    /// The steered messages as the loop was given them.
    seen: Mutex<Vec<Arc<QueuedMessage>>>,
    rebuild: Mutex<Option<RunSpent>>,
}

/// How much of the run's history is stored.
struct Kept {
    /// So many messages from its start, in the same positions.
    messages: usize,
    /// It was rewritten since: none of it is.
    rewritten: bool,
}

impl TurnPoints {
    /// Mask what is new in the run's history, so that the run goes on with what is stored.
    /// (Reasoning is the exception: a provider refuses reasoning that was changed or left out of a
    /// step it belongs to, so the run keeps it, and one that holds a secret is not stored.)
    fn mask_new(&self, history: &mut [ChatMessage]) {
        let from = self.stored(history.len());
        for message in &mut history[from..] {
            // the run is told its system prompt as it is; the stored copy is masked by `keep`
            if message.role == "system" {
                continue;
            }
            mask_message(message, &self.masker);
            for part in &mut message.content {
                if holds_secret(part, &self.masker) {
                    mark_secret(part);
                }
            }
        }
    }

    fn stored(&self, length: usize) -> usize {
        let kept = self.kept.lock();
        if kept.rewritten {
            0
        } else {
            kept.messages.min(length)
        }
    }

    /// Put `history`, masked, into `state`: what is new is appended, a rewritten one replaces it.
    fn keep(&self, history: &[ChatMessage], state: &mut SessionState) {
        let from = self.stored(history.len());
        let new = history[from..].iter().map(|message| {
            let mut message = message.clone();
            if message.role == "system" {
                mask_message(&mut message, &self.masker);
            }
            drop_secret_reasoning(&mut message, &self.masker);
            Arc::new(json!(message))
        });
        if self.kept.lock().rewritten {
            state.rewrite_history(new.collect());
        } else {
            state.history.extend(new);
        }
        state.set_archives(&self.archives.lock());
    }

    fn is_kept(&self, messages: usize) {
        *self.kept.lock() = Kept {
            messages,
            rewritten: false,
        };
    }
}

impl SafePoints for TurnPoints {
    fn waiting(&self) -> Vec<Steer> {
        // The turn runs with what its owner may use; a message of someone else gets its own.
        let owner = self.session.turn_owner.lock().origin.clone();
        let mut steers = self.session.state.lock().queue.steers().to_vec();
        steers.retain(|message| message.origin == owner);
        let messages = steers.iter().map(|message| Steer {
            id: message.id.clone(),
            parts: message_parts(&message.parts),
        });
        let messages = messages.collect();
        *self.seen.lock() = steers;
        messages
    }

    fn reached(&self, point: SafePoint<'_>) -> Continue {
        let session = &self.session;
        let rebuild = session.rebuild.load(Ordering::SeqCst);
        let SafePoint {
            history,
            mut steers,
            refused,
            spent,
        } = point;
        self.mask_new(history);
        for (_, message) in &mut steers {
            mask_message(message, &self.masker);
        }
        let seen = std::mem::take(&mut *self.seen.lock());
        let stored = session.commit::<_, UiError>(|state, _events| {
            self.keep(history, state);
            let mut given = Vec::new();
            // (A turn that is built again takes them right after.)
            if !rebuild {
                for message in &seen {
                    if refused.iter().any(|(id, _)| id == &message.id) {
                        state.queue.block(message);
                        continue;
                    }
                    let steer = steers.iter().find(|(id, _)| id == &message.id);
                    // One that was changed or removed meanwhile is not the one that was checked.
                    if !state.queue.take(message) {
                        continue;
                    }
                    if let Some((_, checked)) = steer {
                        state.history.push(json!(checked).into());
                        given.push(checked.clone());
                    }
                }
            }
            Ok(given)
        });
        // Not stored: nothing was given, and the run goes on as it is.
        let Ok((given, _)) = stored else {
            return Continue::On;
        };
        history.extend(given);
        self.is_kept(history.len());
        if rebuild {
            *self.rebuild.lock() = Some(spent);
            return Continue::Rebuild;
        }
        Continue::On
    }

    fn calling(&self, history: &mut Vec<ChatMessage>) {
        self.mask_new(history);
        let stored = self.session.commit::<_, UiError>(|state, _events| {
            self.keep(history, state);
            Ok(())
        });
        if stored.is_ok() {
            self.is_kept(history.len());
        }
    }

    fn rewritten(&self) {
        self.kept.lock().rewritten = true;
    }
}

/// Hides secrets in the session's conversation: what the run's own masker knows gets its names, all
/// else is redacted.
#[derive(Clone)]
pub(super) struct Hider {
    masker: Option<SecretMasker>,
    redactor: Redactor,
}

impl Hider {
    pub(super) fn mask(&self, text: &str) -> String {
        match &self.masker {
            Some(masker) => self.redactor.mask(&masker.mask(text)),
            None => self.redactor.mask(text),
        }
    }
}

/// The stored system prompt, masked, is the agent's own again for the run.
fn told_as_given(history: &mut [ChatMessage], prompt: Option<&str>, masker: &Hider) {
    let (Some(first), Some(prompt)) = (history.first_mut(), prompt) else {
        return;
    };
    // (a token is another after a restart)
    let plain = |message: &ChatMessage| {
        let mut text = json!(message.content).to_string();
        while let Some(at) = text.find("[SECRET:") {
            let end = text[at..].find(']').map_or(text.len(), |end| at + end + 1);
            text.replace_range(at..end, "[redacted]");
        }
        text
    };
    let given = ChatMessage::system(prompt);
    let mut stored = given.clone();
    mask_message(&mut stored, masker);
    if first.role == "system" && plain(first) == plain(&stored) {
        *first = given;
    }
}

/// What a user sent, with the secrets in its texts masked.
fn masked_parts(mut parts: Vec<ContentPart>, masker: &Hider) -> Vec<ContentPart> {
    let texts = parts.iter_mut().flat_map(|part| match part {
        ContentPart::Text { text } => vec![text],
        ContentPart::Image { uri, .. } => uri.iter_mut().collect(),
        ContentPart::ResourceLink {
            uri,
            name,
            description,
            ..
        } => [uri, name].into_iter().chain(description).collect(),
        ContentPart::Resource { uri, text, .. } => std::iter::once(uri).chain(text).collect(),
    });
    for text in texts {
        *text = masker.mask(text);
    }
    parts
}

/// Mask the secrets in the text and the call arguments of a message.
fn mask_message(message: &mut ChatMessage, masker: &Hider) {
    for part in &mut message.content {
        if let MessagePart::Text { text } = part {
            *text = masker.mask(text);
        }
    }
    for call in message.tool_calls.iter_mut().flatten() {
        mask_value(&mut call.arguments, masker);
    }
}

/// Leave out reasoning that holds a secret: a provider refuses reasoning that was changed.
fn drop_secret_reasoning(message: &mut ChatMessage, masker: &Hider) {
    message.content.retain(|part| !holds_secret(part, masker));
}

/// Whether `part` is reasoning with a secret in any field of it.
fn holds_secret(part: &MessagePart, masker: &Hider) -> bool {
    fn any(value: &Value, masker: &Hider) -> bool {
        let secret = |text: &str| masker.mask(text) != text;
        match value {
            Value::String(text) => secret(text),
            Value::Array(items) => items.iter().any(|item| any(item, masker)),
            Value::Object(members) => members
                .iter()
                .any(|(name, member)| secret(&format!("{name}:")) || any(member, masker)),
            _ => false,
        }
    }
    matches!(part, MessagePart::Reasoning { .. }) && any(&json!(part), masker)
}

fn mark_secret(part: &mut MessagePart) {
    if let MessagePart::Reasoning { provider_data, .. } = part {
        let data = provider_data.get_or_insert_with(|| json!({}));
        if let Some(data) = data.as_object_mut() {
            data.insert(ish_models::HOLDS_SECRET.into(), json!(true));
        }
    }
}

/// A whole conversation as it is stored.
pub(super) fn masked_history(history: &[ChatMessage], masker: &Hider) -> Vec<Arc<Value>> {
    let stored = history.iter().map(|message| {
        let mut message = message.clone();
        mask_message(&mut message, masker);
        drop_secret_reasoning(&mut message, masker);
        Arc::new(json!(message))
    });
    stored.collect()
}

/// Mask `value` as the events that carry it are masked, so also a member whose name says it is a
/// secret (`password`, `api_key`, ...), and then what else is masked in the conversation.
pub(super) fn mask_value(value: &mut Value, masker: &Hider) {
    // first the names the run's own masker gives, which the rest keeps
    if let Some(run) = &masker.masker {
        crate::runner::batch::mask_texts(value, &|text| run.mask(text));
    }
    masker.redactor.mask_value(value);
    crate::runner::batch::mask_texts(value, &|text| masker.mask(text));
}

fn built(agent: Built) -> Result<TurnAgent, UiError> {
    agent.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// `details.kind` of the error a prompt gets that was cancelled before its turn started.
const PROMPT_CANCELLED: &str = "cancelled";

fn prompt_cancelled() -> UiError {
    UiError::invalid_request("the prompt was cancelled before its turn started")
        .with_details(json!({"kind": PROMPT_CANCELLED}))
}

/// Whether `error` says that the prompt was cancelled before its turn started.
pub(crate) fn is_prompt_cancelled(error: &UiError) -> bool {
    error.details["kind"] == PROMPT_CANCELLED
}

/// Put `state` in `mode`, as part of the write that accepts a prompt: whether it was in another.
fn switch_to(mode: Mode, state: &mut SessionState, events: &mut Vec<(String, Value)>) -> bool {
    if super::mode_of(state) == mode {
        return false;
    }
    state.mode = mode.as_str().to_string();
    events.push((
        kind::MODE_CHANGED.into(),
        json!({"mode": mode.as_str(), "reason": "set"}),
    ));
    true
}

/// Why the `input` guardrail of `agent` does not let a message through, if it does not.
fn input_refusal(agent: &Built, parts: &[ContentPart]) -> Option<UiError> {
    let agent = agent.as_ref().ok()?.as_ref().ok()?;
    let text = crate::types::parts_text(&message_parts(parts));
    let violation = agent.config.guardrails.check_typed("input", &text).err()?;
    let error = crate::CoreRunnerError::GuardrailViolation(violation);
    let details = error.event_payload()["details"].clone();
    Some(
        UiError::new(
            ish_data_plane::events::UiErrorCode::InvalidArgument,
            error.to_string(),
        )
        .with_details(details),
    )
}

/// `parts` as the message `agent` gets, with `skill` in their place when they are the command of
/// one. `Err`: the `input` guardrail does not let it through.
fn opening(
    agent: &Built,
    parts: Vec<ContentPart>,
    skill: Option<Vec<ContentPart>>,
    origin: TurnOrigin,
    masker: Hider,
) -> Result<impl std::future::Future<Output = Opening> + Send + 'static, UiError> {
    // What is hidden is hidden from the check too.
    let parts = masked_parts(parts, &masker);
    let read = skill.map(|skill| masked_parts(skill, &masker));
    let read = read.as_deref().unwrap_or(&parts);
    if let Some(refused) = input_refusal(agent, read) {
        return Err(refused);
    }
    let opening = Opening::new(agent, read, masker);
    Ok(async move {
        Opening {
            parts,
            origin,
            ..opening.await
        }
    })
}

/// Senders whose secrets are remembered for the messages they leave (the last ones a turn was built for).
const MASKERS: usize = 16;

const DIFF_FILE_CAP: u64 = 1024 * 1024;

/// The file a call names, as the file tools find it: against the session's folder, with `.` and
/// `..` folded by name (`src/new/../f.txt` is `src/f.txt` even when `src/new` does not exist).
fn resolve(cwd: Option<&str>, path: &str) -> std::path::PathBuf {
    use std::path::Component;
    let path = std::path::Path::new(path);
    let joined = match cwd {
        Some(cwd) if path.is_relative() => std::path::Path::new(cwd).join(path),
        _ => path.to_path_buf(),
    };
    let mut out = std::path::PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `details.kind` of the error a prompt is refused with when one of its images cannot be used.
const INVALID_IMAGE: &str = "invalid_image";

/// The prompt's parts, once every image among them is known to be one: it has data, its media
/// type is an image type, and it decodes. A prompt with any other image is refused here, before
/// its turn starts: nothing of it is stored and no model is called.
pub(super) async fn decodable_prompt(parts: Vec<ContentPart>) -> Result<Vec<ContentPart>, UiError> {
    if !parts
        .iter()
        .any(|part| matches!(part, ContentPart::Image { .. }))
    {
        return Ok(parts);
    }
    let checked = tokio::task::spawn_blocking(move || {
        // decoding only: the limits of the turn's model are applied when the turn builds its message
        let mut policy = ish_models::images::ImagePolicy::new(true, None);
        policy.max_edge_px = u32::MAX;
        policy.max_bytes = u64::MAX;
        let invalid = parts
            .iter()
            .enumerate()
            .find_map(|(index, part)| match part {
                ContentPart::Image {
                    data, mime_type, ..
                } => {
                    let reason = if data.trim().is_empty() {
                        Some("the image has no data".to_string())
                    } else if !mime_type.starts_with("image/") {
                        Some(format!("'{mime_type}' is not an image media type"))
                    } else {
                        decoding(|| ish_models::images::prepare_image(mime_type, data, &policy))
                            .err()
                    };
                    reason.map(|reason| (index, reason))
                }
                _ => None,
            });
        (parts, invalid)
    })
    .await;
    match checked {
        Ok((parts, None)) => Ok(parts),
        Ok((_, Some((index, reason)))) => Err(UiError::new(
            ish_data_plane::events::UiErrorCode::InvalidArgument,
            format!("prompt part {index} is an image that cannot be used: {reason}"),
        )
        .with_details(json!({"kind": INVALID_IMAGE, "index": index, "reason": reason}))),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => Err(UiError::invalid_request(format!(
            "the prompt's images were not checked: {error}"
        ))),
    }
}

/// Run an image decode: a decoder that panics on an image refuses that image, instead of taking
/// the caller (and over ACP the whole server) with it. This holds where panics unwind (debug and
/// test builds): the release profile sets `panic = "abort"`, and there such a panic ends the
/// process.
fn decoding<T>(decode: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode))
        .unwrap_or_else(|_| Err("the image could not be decoded".to_string()))
}

/// The prompt as the loop takes it: each run of text-like parts as one text part (joined as
/// `prompt_text` joins them) and each image as it came. The run holds the images to the model's
/// limits.
pub(super) fn message_parts(parts: &[ContentPart]) -> Vec<MessagePart> {
    let mut content: Vec<MessagePart> = Vec::new();
    let mut after_text = false;
    for part in parts {
        match part {
            ContentPart::Image {
                data, mime_type, ..
            } => {
                content.push(MessagePart::image(mime_type.clone(), data.clone()));
                after_text = false;
            }
            other => {
                let Some(text) = other.model_text() else {
                    continue;
                };
                match content.last_mut() {
                    Some(MessagePart::Text { text: joined }) if after_text => {
                        joined.push_str("\n\n");
                        joined.push_str(&text);
                    }
                    _ => content.push(MessagePart::text(text)),
                }
                after_text = true;
            }
        }
    }
    content
}

fn read_small(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > DIFF_FILE_CAP {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// The text of `path` before an edit, where it can be looked up: on this machine alone.
fn text_before(session: &Session, path: &str) -> Option<String> {
    match session.factory().files() {
        SessionFiles::Machine => read_small(&resolve(session.cwd().as_deref(), path)),
        SessionFiles::Sandbox(_) | SessionFiles::Several(_) => None,
    }
}

/// The change a finished edit made to `path`: `None` when the file cannot be shown or is as it was.
fn edit_diff(session: &Session, path: &str, old_text: &Option<String>) -> Option<Value> {
    let cwd = session.cwd();
    let (old_text, new_text) = match session.factory().files() {
        SessionFiles::Machine => (
            old_text.clone(),
            read_small(&resolve(cwd.as_deref(), path))?,
        ),
        SessionFiles::Sandbox(sandbox) => {
            let change = sandbox.take_change(session.id(), cwd.as_deref(), path)?;
            (change.old_text, change.new_text)
        }
        SessionFiles::Several(_) => return None,
    };
    (old_text.as_ref() != Some(&new_text))
        .then(|| json!({"path": path, "old_text": old_text, "new_text": new_text}))
}

/// The edits one subagent run has in progress: the text of each file before its call, by call id, so
/// the call's end shows the change as an edit of the session's own does.
#[derive(Default)]
pub(crate) struct ChildEdits(std::collections::HashMap<String, (String, Option<String>)>);

impl ChildEdits {
    /// Notes the start of an edit, and gives its end the `diff`. Nothing outside a session turn.
    pub(crate) fn note(&mut self, event: &mut StreamEvent) {
        let (start, end) = (
            event.event_type == "tool_start",
            event.event_type == "tool_end",
        );
        let text = |key: &str| event.data.get(key).and_then(Value::as_str);
        let Some(id) = text("id").filter(|_| start || end) else {
            return;
        };
        let Ok(session) = CURRENT_SESSION.try_with(|session| session.clone()) else {
            return;
        };
        if start {
            if text("name").map(ToolKind::of_tool) != Some(ToolKind::Edit) {
                return;
            }
            let locations = tool_locations(event.data.get("arguments").unwrap_or(&Value::Null));
            if let Some(path) = locations.first().and_then(|l| l["path"].as_str()) {
                let old_text = text_before(&session, path);
                self.0.insert(id.to_string(), (path.to_string(), old_text));
            }
            return;
        }
        let edit = self.0.remove(id);
        let completed = event.data.get("failed").and_then(Value::as_bool) != Some(true)
            && matches!(text("status"), None | Some("completed"));
        if let Some(diff) = edit
            .filter(|_| completed)
            .and_then(|(path, old_text)| edit_diff(&session, &path, &old_text))
        {
            event.data["diff"] = diff;
        }
    }
}

/// The compactions among a subagent's events, which no other event of the session tells, each
/// with its place: the tool calls that had ended before it.
fn compactions_of(events: &Value) -> Vec<Value> {
    let mut ended = 0u64;
    let mut out = Vec::new();
    for event in events.as_array().into_iter().flatten() {
        match event["event_type"].as_str() {
            Some("tool_end") => ended += 1,
            Some(kind::COMPACTION) => {
                let mut compaction = event["data"].clone();
                if let Some(members) = compaction.as_object_mut() {
                    members.insert("after_tool_calls".into(), json!(ended));
                    out.push(compaction);
                }
            }
            _ => {}
        }
    }
    out
}

impl Session {
    pub(crate) fn forward_child_event(&self, parent_tool_call_id: &str, event: StreamEvent) {
        let (last, number) = (event.event_type == "done", event.sequence);
        if event.event_type == "tool_end" {
            let call = event.data["id"].as_str().unwrap_or_default();
            self.live_calls.end(Some(parent_tool_call_id), call);
        }
        if event.event_type == "subagent" {
            let call = event.data["parent_call_id"].as_str().unwrap_or_default();
            self.end_stream(call);
        }
        let events = {
            let mut streams = self.streams.lock();
            let mut stream = streams.remove(parent_tool_call_id).unwrap_or_default();
            let mut events = Vec::new();
            // Another run under the same call: its numbers begin again.
            if stream
                .seen
                .is_none_or(|seen| number.is_some_and(|number| number <= seen))
            {
                events.extend(stream.end());
                stream.next = number;
            }
            stream.seen = number;
            for (kind, payload) in self.translate_masked(&mut stream, event, false) {
                events.push(stream.numbered(kind, payload));
            }
            if last {
                events.extend(stream.end());
            } else {
                streams.insert(parent_tool_call_id.to_string(), stream);
            }
            events
        };
        self.emit_child(parent_tool_call_id, events);
    }

    fn emit_child(&self, parent_tool_call_id: &str, events: Vec<ChildEvent>) {
        for (kind, payload, sequence) in events {
            let parent = Some(parent_tool_call_id.to_string());
            self.emit_with(&kind, payload, parent, sequence);
        }
    }

    /// The run under `call` is over, maybe without saying so: show what was held back of it.
    fn end_stream(&self, call: &str) {
        let child = self.streams.lock().remove(call);
        let rest = child.and_then(|mut stream| stream.end());
        self.emit_child(call, rest.into_iter().collect());
    }

    /// Record an event of the running loop.
    pub(crate) fn ingest(&self, event: StreamEvent) {
        if event.event_type == "tool_end" {
            let call = event.data["id"].as_str().unwrap_or_default();
            self.live_calls.end(None, call);
            self.end_stream(call);
        }
        if event.event_type == "subagent" {
            // all it sent is in the log before the event that says it ended
            self.end_stream(event.data["parent_call_id"].as_str().unwrap_or_default());
        }
        let mut stream = self.streams.lock().remove(OWN_STREAM).unwrap_or_default();
        for (kind, payload) in self.translate_masked(&mut stream, event, true) {
            self.emit(&kind, payload);
        }
        self.streams.lock().insert(OWN_STREAM.to_string(), stream);
    }

    /// The run is over: show what was held back of its last chunk.
    fn end_of_chunks(&self) {
        let own = self.streams.lock().remove(OWN_STREAM);
        self.streams.lock().clear();
        for (kind, payload) in own.and_then(|mut stream| stream.rest()).into_iter() {
            self.emit(kind, payload);
        }
    }

    /// [`Self::translate`], with the chunks of a text masked as one text: a secret that arrives in
    /// two of them is hidden too.
    fn translate_masked(
        &self,
        stream: &mut ChunkStream,
        event: StreamEvent,
        track: bool,
    ) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        for (kind, payload) in self.translate(event, track) {
            let chunk = [kind::TOKEN, kind::THOUGHT]
                .into_iter()
                .find(|k| *k == kind);
            let shown = match chunk {
                Some(kind) => stream.push(kind, &payload, &self.redactor),
                // It comes in the middle of a text.
                None if kind == kind::WARNING => Vec::new(),
                None => stream.rest().into_iter().collect(),
            };
            out.extend(shown.into_iter().map(|(kind, p)| (kind.to_string(), p)));
            if chunk.is_none() {
                out.push((kind, payload));
            }
        }
        out
    }

    /// Loop event → core events `(kind, payload)`. `track` records the call for diffs and the
    /// permission gate (the session's own calls, not a subagent's).
    pub(super) fn translate(&self, event: StreamEvent, track: bool) -> Vec<(String, Value)> {
        let data = event.data;
        match event.event_type.as_str() {
            "token" | "thought" | "thinking" | "reasoning" => {
                let kind = if event.event_type == "token" {
                    kind::TOKEN
                } else {
                    kind::THOUGHT
                };
                let (text, attempt) = match &data {
                    Value::String(text) => (text.clone(), 1),
                    other => (
                        other
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        other.get("attempt").and_then(Value::as_u64).unwrap_or(1),
                    ),
                };
                vec![(kind.to_string(), json!({"text": text, "attempt": attempt}))]
            }
            "tool_start" => {
                let name = data
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let id = data
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let arguments = data.get("arguments").cloned().unwrap_or(Value::Null);
                let tool_kind = ToolKind::of_tool(&name);
                let locations = tool_locations(&arguments);
                if track {
                    let path = locations
                        .first()
                        .and_then(|l| l["path"].as_str())
                        .map(str::to_string);
                    let old_text = if tool_kind == ToolKind::Edit {
                        path.as_ref().and_then(|path| text_before(self, path))
                    } else {
                        None
                    };
                    self.in_flight.lock().push(InFlightCall {
                        id: id.clone(),
                        name: name.clone(),
                        path,
                        old_text,
                        kind: tool_kind,
                        locations: locations.clone(),
                        gated: false,
                        refused: None,
                        terminal_id: None,
                        signal: None,
                        unfinished: false,
                    });
                }
                let confinement = track
                    .then(|| self.call_confinement(&id, &name, &arguments))
                    .flatten();
                let mut started = json!({
                    "id": id, "name": name, "kind": tool_kind.as_str(),
                    "title": tool_title(&name, &arguments, self.turn_cwd().as_deref()),
                    "arguments": arguments, "locations": locations,
                });
                if let Some(confinement) = confinement {
                    started["confinement"] = json!(confinement);
                }
                vec![(kind::TOOL_START.to_string(), started)]
            }
            "tool_end" => {
                let name = data
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let id = data
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let result = data.get("result").cloned().unwrap_or(Value::Null);
                let call = if track {
                    self.call_confinement_ends(&id);
                    let mut calls = self.in_flight.lock();
                    calls
                        .iter()
                        .position(|c| c.id == id)
                        .map(|i| calls.remove(i))
                } else {
                    None
                };
                let refused = match &call {
                    Some(call) => call.refused,
                    None => self.call_hooks.refused_children.lock().remove(&id),
                };
                let status = match data.get("status").and_then(Value::as_str) {
                    Some(status) => status.to_string(),
                    // The loop marks a call whose tool returned an error; a result's text
                    // (a grep hit, a compiler line) never makes a call failed.
                    None if call.as_ref().is_some_and(|c| c.unfinished)
                        || refused.is_some()
                        || data.get("failed").and_then(Value::as_bool) == Some(true) =>
                    {
                        "failed".to_string()
                    }
                    None => "completed".to_string(),
                };
                let tool_kind = call
                    .as_ref()
                    .map(|c| c.kind)
                    .unwrap_or_else(|| ToolKind::of_tool(&name));
                let locations = call
                    .as_ref()
                    .map(|c| c.locations.clone())
                    .unwrap_or_else(|| {
                        tool_locations(data.get("arguments").unwrap_or(&Value::Null))
                    });
                let mut payload = Map::new();
                payload.insert("id".into(), json!(id));
                payload.insert("name".into(), json!(name));
                payload.insert("status".into(), json!(status));
                payload.insert("kind".into(), json!(tool_kind.as_str()));
                payload.insert("locations".into(), Value::Array(locations));
                payload.insert("result".into(), result);
                if let Some(path) = data.get("raw_output_path").filter(|p| !p.is_null()) {
                    payload.insert("raw_output_path".into(), path.clone());
                }
                if let Some(terminal) = call.as_ref().and_then(|c| c.terminal_id.as_ref()) {
                    payload.insert("terminal_id".into(), json!(terminal));
                }
                // refused by the loop, or by the session, which has said so itself
                let by_loop = data.get("refused").and_then(Value::as_str);
                let by_loop = by_loop.and_then(RefusedBy::parse);
                let refused = by_loop.or(refused);
                if let Some(refused) = refused {
                    payload.insert("refused".into(), json!(refused));
                }
                if let Some(signal) = call.as_ref().and_then(|c| c.signal.as_ref()) {
                    payload.insert("signal".into(), json!(signal));
                }
                let mut out = Vec::new();
                let diff = match &call {
                    Some(call) if status == "completed" && call.kind == ToolKind::Edit => call
                        .path
                        .as_ref()
                        .and_then(|path| edit_diff(self, path, &call.old_text)),
                    Some(_) => None,
                    // a subagent's: its run found the change ([`ChildEdits`])
                    None => data.get("diff").cloned(),
                };
                if let Some(diff) = diff {
                    payload.insert("diff".into(), diff);
                }
                if let Some(outcome) = by_loop.and_then(RefusedBy::outcome) {
                    let resolved = PermissionResolved {
                        request_id: None,
                        tool_call_id: Some(id.clone()),
                        outcome,
                        rule_id: None,
                        hook_id: None,
                    };
                    out.push((
                        kind::PERMISSION_RESOLVED.to_string(),
                        ish_data_plane::events::payload(&resolved),
                    ));
                }
                out.push((kind::TOOL_END.to_string(), Value::Object(payload)));
                if name == "update_plan" && status == "completed" {
                    if let Some(entries) =
                        plan_entries(data.get("arguments"), &self.last_arguments(&id))
                    {
                        out.push((kind::PLAN.to_string(), json!({"entries": entries})));
                    }
                }
                out
            }
            // the loop's final event: the session ends the turn itself with `turn_end`
            "done" | "approval_required" => Vec::new(),
            // What the run did is told by its own events, under the call: its history and its events
            // are for an agent stream, and are not repeated here.
            "subagent" => {
                let task = data["history"].as_array().and_then(|history| {
                    let asked = history.iter().find(|message| message["role"] == "user")?;
                    serde_json::from_value::<crate::types::ChatMessage>(asked.clone()).ok()
                });
                let mut payload = json!({
                    "tool_call_id": data["parent_call_id"],
                    "name": data["name"],
                    "task": task.map(|message| message.text()).unwrap_or_default(),
                    "content": data["content"],
                    "stop_reason": data["stop_reason"],
                });
                let compactions = compactions_of(&data["events"]);
                if !compactions.is_empty() {
                    payload["compactions"] = json!(compactions);
                }
                vec![(kind::SUBAGENT.to_string(), payload)]
            }
            // (a subagent's concerns no conversation a client shows)
            kind::COMPACTION_STARTED => {
                if track && self.compaction.lock().is_none() {
                    let id = uuid::Uuid::new_v4().to_string();
                    self.start_compaction(&id, CompactionTrigger::Automatic);
                }
                Vec::new()
            }
            other if !kind::ALL.contains(&other) => {
                // A kind the loop sends and a session does not know reaches no client.
                debug_assert!(false, "the session does not know the loop event `{other}`");
                Vec::new()
            }
            other => {
                if other == kind::USAGE {
                    self.usage_streamed.store(true, Ordering::SeqCst);
                }
                let mut payload = match data {
                    Value::Object(_) => data,
                    Value::Null => json!({}),
                    value => json!({"value": value}),
                };
                if other == kind::USAGE {
                    self.add_meter(&mut payload);
                }
                if other == kind::COMPACTION {
                    if !track {
                        return Vec::new();
                    }
                    let open = self.compaction.lock().take();
                    if let Some(event) = payload.as_object_mut() {
                        let id = open.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                        event.entry("compaction_id").or_insert(json!(id));
                        event.entry("status").or_insert(json!("completed"));
                    }
                }
                vec![(other.to_string(), payload)]
            }
        }
    }

    /// Where the session stands, beside what one model call used.
    fn add_meter(&self, usage: &mut Value) {
        let now = self.meter.read();
        let stands = json!(SessionMeter {
            context_used: now.used,
            context_estimated: now.estimated,
            context_window: now.window,
            session_cost_usd: now.cost_usd(),
        });
        if let (Some(usage), Value::Object(stands)) = (usage.as_object_mut(), stands) {
            usage.extend(stands);
        }
    }

    fn last_arguments(&self, id: &str) -> Value {
        self.plan_arguments.lock().remove(id).unwrap_or(Value::Null)
    }

    /// Whether a message may start a turn now, and with what.
    ///
    /// The order of a turn, each step before the next: the end of the turn before it (one write:
    /// conversation, meter, queue, `turn_end`; the slot passes on under the same lock), the
    /// `input` guardrail on this turn's message, its start (one write: the message leaves the
    /// queue, `turn_start`), the first model request. A process that ends before the start leaves
    /// a queued message waiting.
    pub(super) fn spawn_turn(
        self: &Arc<Self>,
        slot: Slot,
        message: Message,
    ) -> tokio::task::JoinHandle<()> {
        let session = self.clone();
        let life = self.host.life.upgrade();
        let runtime = tokio::runtime::Handle::try_current();
        runtime
            .unwrap_or_else(|_| self.runtime.clone())
            .spawn(async move {
                let _life = life;
                let begun = Mutex::new(None);
                // Boxed before the scopes too: each layer holds the future it wraps by value, and a turn's is large enough
                // for those copies to fill a worker thread's stack in a debug build.
                let turn = Box::pin(session.turn(&slot, message, &begun));
                let turn = Box::pin(session.scoped(turn));
                // A turn that panics (a tool, a model backend, the loop itself) still ends: its open
                // calls and its `turn_end` are logged, the turn slot is freed and the session takes
                // the next prompt. Only where panics unwind (debug and test builds): a release
                // build has `panic = "abort"`, so a panic ends the process there, as it does in a
                // close ([`CloseFinish`]).
                if let Err(panic) = std::panic::AssertUnwindSafe(turn).catch_unwind().await {
                    if let Some(turn_id) = begun.lock().take() {
                        session.end_panicked_turn(&turn_id, &slot.done, panic.as_ref());
                    }
                }
                // `end_turn` already let the turn go as it recorded `turn_end`; this covers a turn
                // that never reached it, and never touches a turn started since
                session.finish_turn(&slot.done);
                session.run_waiting();
            })
    }

    /// Start a turn for the next waiting message, unless a turn runs (its end does this) or the
    /// queue is held.
    pub(crate) fn run_waiting(self: &Arc<Self>) {
        let slot = {
            let mut active = self.active.lock();
            if active.is_none() {
                self.no_turn_to_steer();
            }
            if active.is_some()
                || self.refuse_closed().is_err()
                || self.state.lock().queue.next().is_none()
            {
                return;
            }
            let (turn, slot) = ActiveTurn::new(CancellationToken::new());
            *active = Some(turn);
            slot
        };
        self.spawn_turn(slot, Message::Waiting);
    }

    /// Start a prompt's turn, whose slot is held: `Err` when it does not start (it is refused, or
    /// was cancelled before), and then nothing of it is stored. The sequence is that of `turn_start`.
    pub(super) async fn start_prompt(
        self: &Arc<Self>,
        parts: Vec<ContentPart>,
        cancel: &CancellationToken,
        turn_id: String,
        origin: Option<Value>,
    ) -> Result<(Message, u64), UiError> {
        // The session enters a command's mode in the write that accepts the prompt, not before.
        let mut entering = None;
        let (begins, skill) = match self.asked(&parts) {
            Asked::Text => (TurnOrigin::prompt(), None),
            Asked::Prompt { name, parts, mode } => {
                entering = mode;
                (TurnOrigin::prompt().command(&name), Some(parts))
            }
            Asked::BuiltIn { command, arguments } => {
                self.turn_owner.lock().origin = origin;
                let mut turn = self.command_turn(parts, TurnOrigin::prompt(), command, arguments);
                turn.turn_id = turn_id;
                let (_, events) = self.commit(|state, events| {
                    if cancel.is_cancelled() {
                        return Err(prompt_cancelled());
                    }
                    turn.record(state, events);
                    Ok(())
                })?;
                return Ok((Message::Command(Box::new(turn)), events[0].sequence));
            }
        };
        let ready = Box::pin(self.ready_agent(origin.as_ref(), cancel, entering));
        let (settings, agent) = self.scoped(ready).await;
        // A turn that has no agent fails: it leaves the mode.
        let entering = entering.filter(|_| matches!(agent, Ok(Ok(_))));
        self.turn_owner.lock().origin = origin;
        let mut opening = opening(&agent, parts, skill, begins, self.hider())?.await;
        opening.turn_id = turn_id;
        let checkpoint = self.prepare_checkpoint(&agent).await;
        let ((switched, first), events) = self.commit(|state, events| {
            if cancel.is_cancelled() {
                return Err(prompt_cancelled());
            }
            let switched = entering.is_some_and(|mode| switch_to(mode, state, events));
            let first = events.len();
            opening.record(state, events, checkpoint.as_ref());
            Ok((switched, first))
        })?;
        if switched {
            self.sandbox_changed();
        }
        self.checkpoint_begun(checkpoint.as_ref()).await;
        let started = Box::new(opening.started(agent, settings));
        Ok((Message::Started(started), events[first].sequence))
    }

    /// `future` as part of a turn of this session: its events, background jobs (listed, ended and
    /// found again after a restart by the session's job host) and tool access are the session's.
    async fn scoped<F: std::future::Future>(self: &Arc<Self>, future: F) -> F::Output {
        SessionScope {
            session: self.clone(),
            call: Vec::new(),
        }
        .run(future)
        .await
    }

    async fn turn(self: &Arc<Self>, slot: &Slot, message: Message, begun: &Mutex<Option<String>>) {
        match message {
            Message::Started(started) => {
                *begun.lock() = Some(started.turn_id.clone());
                self.run_turn(*started, slot).await;
            }
            Message::Command(turn) => {
                *begun.lock() = Some(turn.turn_id.clone());
                self.run_command(*turn, slot).await;
            }
            Message::Waiting => {
                while let Some(message) = self.next_waiting(slot) {
                    self.turn_owner.lock().origin = message.origin.clone();
                    let begins = TurnOrigin::queued(&message);
                    let mut entering = None;
                    let (begins, skill) = match self.asked(&message.parts) {
                        Asked::Text => (begins, None),
                        Asked::Prompt { name, parts, mode } => {
                            entering = mode;
                            (begins.command(&name), Some(parts))
                        }
                        Asked::BuiltIn { command, arguments } => {
                            let parts = message.parts.clone();
                            let turn = self.command_turn(parts, begins, command, arguments);
                            let start = self.commit::<_, UiError>(|state, events| {
                                let taken =
                                    !slot.cancel.is_cancelled() && state.queue.take(&message);
                                if taken {
                                    turn.record(state, events);
                                }
                                Ok(taken)
                            });
                            match start {
                                Ok((false, _)) => continue,
                                Ok((true, _)) => {
                                    *begun.lock() = Some(turn.turn_id.clone());
                                    self.run_command(turn, slot).await;
                                }
                                Err(_) => {}
                            }
                            return;
                        }
                    };
                    let origin = message.origin.as_ref();
                    let ready = Box::pin(self.ready_agent(origin, &slot.cancel, entering));
                    let (settings, agent) = ready.await;
                    let entering = entering.filter(|_| matches!(agent, Ok(Ok(_))));
                    let parts = message.parts.clone();
                    let opening = match opening(&agent, parts, skill, begins, self.hider()) {
                        Ok(opening) => Some(opening.await),
                        Err(_) => None,
                    };
                    // a message the guardrails refuse starts no turn
                    let checkpoint = match &opening {
                        None => None,
                        Some(_) => self.prepare_checkpoint(&agent).await,
                    };
                    let mut switched = false;
                    let start = self.commit::<_, UiError>(|state, events| {
                        // Changed, removed or cancelled meanwhile: look again.
                        if slot.cancel.is_cancelled() {
                            return Ok(None);
                        }
                        let Some(opening) = opening else {
                            state.queue.block(&message);
                            return Ok(None);
                        };
                        if !state.queue.take(&message) {
                            return Ok(None);
                        }
                        switched = entering.is_some_and(|mode| switch_to(mode, state, events));
                        opening.record(state, events, checkpoint.as_ref());
                        Ok(Some(opening))
                    });
                    match start {
                        Ok((None, _)) => continue,
                        Ok((Some(opening), _)) => {
                            if switched {
                                self.sandbox_changed();
                            }
                            *begun.lock() = Some(opening.turn_id.clone());
                            self.checkpoint_begun(checkpoint.as_ref()).await;
                            self.run_turn(opening.started(agent, settings), slot).await;
                        }
                        Err(_) => {}
                    }
                    return;
                }
            }
        }
    }

    fn command_turn(
        &self,
        parts: Vec<ContentPart>,
        begins: TurnOrigin,
        command: BuiltIn,
        arguments: Result<String, String>,
    ) -> CommandTurn {
        CommandTurn {
            turn_id: uuid::Uuid::new_v4().to_string(),
            parts: masked_parts(parts, &self.hider()),
            origin: begins.command(command.name()),
            command,
            arguments,
        }
    }

    /// Run a command whose start is recorded. It says why when it fails: only a cancel ends the
    /// turn in another way.
    async fn run_command(self: &Arc<Self>, turn: CommandTurn, slot: &Slot) {
        let said = self.run_built_in(turn.command, turn.arguments, &slot.cancel);
        let text = said.await;
        self.emit(kind::TOKEN, json!({"text": text, "attempt": 1}));
        let reason = if slot.cancel.is_cancelled() {
            StopReason::Cancelled
        } else {
            StopReason::EndTurn
        };
        self.end_turn(
            &turn.turn_id,
            TurnOutcome {
                partial_text: text,
                ..TurnOutcome::new(reason)
            },
        )
        .await;
    }

    /// The message to start with. A cancel that came before any started holds the queue.
    fn next_waiting(&self, slot: &Slot) -> Option<Arc<QueuedMessage>> {
        if slot.cancel.is_cancelled() {
            let _ = self.commit::<_, UiError>(|state, _| {
                state.queue.hold(HoldReason::Cancelled);
                Ok(())
            });
        }
        self.refuse_closed().ok()?;
        self.no_turn_to_steer();
        self.state.lock().queue.next().cloned()
    }

    /// No running turn can take a message (any more): the steered ones are queued.
    fn no_turn_to_steer(&self) {
        if !self.state.lock().queue.steers().is_empty() {
            let _ = self.commit::<_, UiError>(|state, _| {
                state.queue.no_turn();
                Ok(())
            });
        }
    }

    // ----- the queue -----

    /// `parts` as a message of `origin` is kept: images checked, and masked with what the turns
    /// built for `origin` know. Before the first one an agent is built to say what there is to
    /// hide.
    pub(super) async fn accepted_parts(
        self: &Arc<Self>,
        parts: Vec<ContentPart>,
        origin: Option<&Value>,
    ) -> Result<Vec<ContentPart>, UiError> {
        let parts = decodable_prompt(parts).await?;
        let known = |session: &Self| {
            let maskers = session.maskers.lock();
            let mut of = maskers.iter().filter(|(who, _)| who.as_ref() == origin);
            of.next().map(|(_, masker)| masker.clone())
        };
        let masker = match known(self) {
            Some(masker) => masker,
            None => {
                let (settings, cancel) = (self.turn_settings(), CancellationToken::new());
                let build = async { self.build_agent_caught(&settings, origin, &cancel) };
                built(self.scoped(build).await)?.config.secret_masker
            }
        };
        let masker = Hider {
            masker,
            redactor: self.redactor.clone(),
        };
        Ok(masked_parts(parts, &masker))
    }

    /// Change the queue; the change is stored, or did not happen. Then the next message runs, if
    /// one may.
    pub(crate) fn change_queue<T>(
        self: &Arc<Self>,
        change: impl FnOnce(&mut QueueState) -> Result<T, QueueError>,
    ) -> Result<T, QueueError> {
        self.change_queue_of(|queue, _| change(queue))
    }

    /// `change` is told whose turn runs, if one does, which stays so until the change is stored.
    pub(super) fn change_queue_of<T>(
        self: &Arc<Self>,
        change: impl FnOnce(&mut QueueState, Option<&TurnOwner>) -> Result<T, QueueError>,
    ) -> Result<T, QueueError> {
        self.refuse_closed()?;
        let out = {
            let active = self.active.lock();
            let turn = active.as_ref().filter(|turn| !turn.compaction);
            let owner = turn.map(|_| self.turn_owner.lock().clone());
            self.commit(|state, _| change(&mut state.queue, owner.as_ref()))?
                .0
        };
        self.run_waiting();
        Ok(out)
    }

    // ----- a running turn -----

    /// Build the running turn again at its next safe point: the mode it was built for changed in a
    /// way that gives it other tools (an approved plan). It goes on as the same turn, from the
    /// same conversation, with what is left of its limits.
    pub(crate) fn rebuild_turn(&self) {
        self.rebuild.store(true, Ordering::SeqCst);
    }

    pub(super) fn hider(&self) -> Hider {
        Hider {
            masker: self.masker.lock().clone(),
            redactor: self.redactor.clone(),
        }
    }

    /// `text` as the session stores it.
    pub(super) fn mask(&self, text: &str) -> String {
        self.hider().mask(text)
    }

    pub(super) fn turn_settings(&self) -> TurnSettings {
        let client = self.client_backend();
        let state = self.state.lock();
        TurnSettings {
            config: state.config.clone(),
            cwd: state.cwd.clone(),
            options: state.agent.clone(),
            folders: state.folders.clone(),
            settings: state.options.clone(),
            sandbox: state.sandbox,
            unconfined_allowed: state.unconfined_allowed,
            client,
            entering: None,
        }
    }

    /// The agent of a run that is no message's: a compaction, or one that only says what to mask.
    pub(super) fn agent_now(&self, cancel: &CancellationToken) -> Result<TurnAgent, UiError> {
        let origin = self.turn_owner.lock().origin.clone();
        built(self.build_turn_agent(&self.turn_settings(), origin.as_ref(), cancel))
    }

    /// The agent for a turn that starts, or goes on, now. What the session stores is masked with
    /// what it knows from here on.
    pub(super) fn build_turn_agent(
        &self,
        settings: &TurnSettings,
        origin: Option<&Value>,
        cancel: &CancellationToken,
    ) -> Built {
        self.rebuild.store(false, Ordering::SeqCst);
        let agent = self
            .build_agent_caught(settings, origin, cancel)
            .map(|built| {
                built.map(|mut agent| {
                    self.name_folders(&mut agent);
                    agent
                })
            });
        if let Ok(Ok(agent)) = &agent {
            *self.masker.lock() = agent.config.secret_masker.clone();
        }
        agent
    }

    fn build_agent_caught(
        &self,
        settings: &TurnSettings,
        origin: Option<&Value>,
        cancel: &CancellationToken,
    ) -> Built {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.build_agent(settings, origin, cancel)
        }))
    }

    fn build_agent(
        &self,
        settings: &TurnSettings,
        origin: Option<&Value>,
        cancel: &CancellationToken,
    ) -> Result<TurnAgent, UiError> {
        let folders = self.factory().files().present(&settings.folders);
        let build = TurnBuild {
            session_id: &self.id,
            outputs: self.outputs.clone(),
            mode: settings.entering.unwrap_or_else(|| self.mode()),
            config: &settings.config,
            cwd: settings.cwd.as_deref(),
            folders: &folders,
            settings: settings.settings.clone(),
            sandbox: settings.sandbox.or_else(|| {
                let mode = settings.entering.unwrap_or_else(|| self.mode());
                self.sandbox_of_settings_in(settings.unconfined_allowed, mode)
            }),
            unconfined_allowed: settings.unconfined_allowed,
            agent: settings.options.as_ref(),
            client: settings.client.clone(),
            closing: self.closing.clone(),
            cancel: cancel.clone(),
            origin,
        };
        let agent = self.factory().build_turn(&build)?;
        let masker = agent.config.secret_masker.clone();
        self.redactor.learn(self.factory().secrets());
        if let Some(masker) = &masker {
            self.redactor.follow(masker);
        }
        // What is read later of a job's output, and what stays of any output in files, hides what the
        // events hide.
        let outputs = Arc::new(self.redactor.clone());
        ish_caps::jobs::set_output_masker(&self.id, &outputs, Reach::Session);
        {
            let mut maskers = self.maskers.lock();
            maskers.retain(|(who, _)| who.as_ref() != origin);
            maskers.insert(0, (origin.cloned(), masker));
            maskers.truncate(MASKERS);
        }
        *self.output_masker.lock() = Some(outputs);
        self.hide_new_secrets();
        Ok(agent)
    }

    /// The tools of a run of the session: those its agent has and the MCP servers', behind the
    /// permission gate.
    pub(super) async fn run_tools(
        self: &Arc<Self>,
        mut tools: Vec<Arc<dyn ToolBackend>>,
        cwd: Option<String>,
    ) -> Vec<Arc<dyn ToolBackend>> {
        for asking in super::plan::asking_tools(self) {
            // (A tool the host brought under this name is the one it wants.)
            if !tools.iter().any(|tool| tool.name() == asking.name()) {
                tools.push(asking);
            }
        }
        // MCP tools get names that are unique and short enough for every provider
        let taken = tools.iter().map(|tool| tool.name().to_string()).collect();
        let servers: BTreeMap<_, _> = {
            let connections = self.mcp.lock().await;
            tools.extend(super::mcp::session_tools(&connections, &taken));
            connections.iter().flat_map(|c| c.calls()).collect()
        };
        let delegation = if self.factory().wraps_client_tools() {
            self.client_backend()
                .map(|client| super::delegate::Delegation {
                    client,
                    session_id: self.id.clone(),
                    cwd: cwd.clone(),
                })
        } else {
            None
        };
        tools
            .into_iter()
            .map(|inner| {
                let server = servers.get(inner.name());
                let gated = GatedTool::new(inner, self.clone(), delegation.clone());
                Arc::new(gated.of_server(server)) as Arc<dyn ToolBackend>
            })
            .collect()
    }

    /// Run a turn whose start is recorded; it always ends with exactly one `turn_end`.
    async fn run_turn(self: &Arc<Self>, started: StartedTurn, slot: &Slot) {
        let StartedTurn {
            turn_id,
            settings,
            stored,
            agent,
        } = started;
        *self.settings.turn_id.lock() = Some(turn_id.clone());
        self.sandbox_turn_starts(settings.cwd.clone(), settings.folders.clone());
        Box::pin(self.prompt_hooks(&slot.cancel)).await;
        let mut agent = built(agent);
        let conversation = stored
            .map_err(|error| error.event_payload())
            .and_then(|()| self.conversation().map_err(|error| json!(error)));
        let mut history = Vec::new();
        if let Err(failure) = conversation.map(|stored| history = stored) {
            self.emit(kind::ERROR, failure.clone());
            self.end_with_hooks(
                &turn_id,
                TurnOutcome {
                    failure: Some(failure),
                    ..TurnOutcome::new(StopReason::Error)
                },
            )
            .await;
            return;
        }
        // What a folder holds may have changed since the last look.
        self.sandbox_look();
        // The first run gets the message as its prompt, a later one goes on from the conversation.
        let mut prompted = true;
        let origin = self.turn_owner.lock().origin.clone();
        let mut spent = None;
        // What the legs of a rebuilt turn before the last one say in their results.
        let mut earlier: Vec<AgentResult> = Vec::new();
        loop {
            let built = match agent {
                Ok(built) => built,
                Err(error) => {
                    let mut failure = json!(error);
                    failure["code"] = json!(error.code.as_str());
                    self.emit(kind::ERROR, failure.clone());
                    self.end_with_hooks(
                        &turn_id,
                        TurnOutcome {
                            failure: Some(failure),
                            ..TurnOutcome::new(StopReason::Error)
                        },
                    )
                    .await;
                    return;
                }
            };
            // (Boxed: the loop's future is large, and a turn is several layers of calls.)
            let from = LegStart {
                history: std::mem::take(&mut history),
                prompted,
                spent: spent.take(),
                cwd: settings.cwd.clone(),
            };
            let leg = Box::pin(self.run_leg(built, from, slot)).await;
            if let Some(failure) = leg.host.as_ref().and_then(|host| host.failure()) {
                self.end_open_calls("failed");
                self.emit(kind::ERROR, failure.clone());
                self.end_with_hooks(
                    &turn_id,
                    TurnOutcome {
                        failure: Some(failure),
                        partial_text: leg.text,
                        ..TurnOutcome::new(StopReason::Error)
                    },
                )
                .await;
                return;
            }
            match (leg.outcome, leg.rebuild) {
                (Ok(mut result), Some(so_far)) => {
                    // From what the run has, not from the store: that is masked, and has no
                    // reasoning which holds a secret, though the provider wants it back.
                    history = std::mem::take(&mut result.history);
                    earlier.push(result);
                    spent = Some(so_far);
                    prompted = false;
                    let again = self.build_turn_agent(&settings, origin.as_ref(), &slot.cancel);
                    agent = again.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                }
                (Ok(mut result), None) => {
                    let mut usages = Vec::new();
                    let mut warnings = Vec::new();
                    for leg in earlier {
                        usages.extend(leg.model_usages);
                        warnings.extend(leg.warnings);
                    }
                    usages.append(&mut result.model_usages);
                    warnings.append(&mut result.warnings);
                    result.model_usages = usages;
                    result.warnings = warnings;
                    if result.stop_reason == crate::types::StopReason::Cancelled {
                        self.end_open_calls("cancelled");
                    }
                    let history = std::mem::take(&mut result.history);
                    let mut json = serde_json::to_value(&result).unwrap_or(Value::Null);
                    if let Some(object) = json.as_object_mut() {
                        object.remove("history");
                    }
                    let reason = json
                        .get("stop_reason")
                        .and_then(Value::as_str)
                        .and_then(StopReason::parse)
                        .unwrap_or(StopReason::EndTurn);
                    self.end_with_hooks(
                        &turn_id,
                        TurnOutcome {
                            result: Some(json),
                            partial_text: leg.text,
                            conversation: Some((history, leg.points)),
                            ..TurnOutcome::new(reason)
                        },
                    )
                    .await;
                    return;
                }
                (Err(error), _) => {
                    let cancelled = error.is_cancelled() || slot.cancel.is_cancelled();
                    self.end_open_calls(if cancelled { "cancelled" } else { "failed" });
                    let mut outcome = TurnOutcome::new(match error {
                        _ if cancelled => StopReason::Cancelled,
                        crate::CoreRunnerError::ContextOverflow(_) => StopReason::ContextOverflow,
                        _ => StopReason::Error,
                    });
                    if !cancelled {
                        let mut failure = error.event_payload();
                        if let Some(host) = &leg.host {
                            failure = host.error_payload(failure);
                        }
                        self.emit(kind::ERROR, failure.clone());
                        outcome.failure = Some(failure);
                    }
                    outcome.partial_text = leg.text;
                    self.end_with_hooks(&turn_id, outcome).await;
                    return;
                }
            }
        }
    }

    /// Runs the hooks for the end of a turn, then ends it.
    async fn end_with_hooks(self: &Arc<Self>, turn_id: &str, outcome: TurnOutcome) {
        Box::pin(self.turn_end_hooks(outcome.reason.as_str())).await;
        self.settings_turn_over();
        self.end_turn(turn_id, outcome).await;
    }

    /// The stored conversation. A message that cannot be read fails the turn: without it the agent
    /// would go on from something that was never said.
    fn conversation(&self) -> Result<Vec<ChatMessage>, UiError> {
        let stored = self.state.lock().history.clone();
        let read = stored.iter().enumerate().map(|(index, message)| {
            ChatMessage::deserialize(&**message).map_err(|error| {
                super::ui_store_error_text(format!(
                    "message {index} of the stored conversation cannot be read: {error}"
                ))
            })
        });
        read.collect()
    }

    /// One run of the loop.
    async fn run_leg(self: &Arc<Self>, agent: TurnAgent, from: LegStart, slot: &Slot) -> Leg {
        let LegStart {
            mut history,
            prompted,
            spent,
            cwd,
        } = from;
        let archives = self.state.lock().context_archives.clone();
        let stored_archives = archive_texts(&archives);
        let mut tools: Vec<Arc<dyn ToolBackend>> = agent.tools;
        for asking in super::plan::asking_tools(self) {
            // (A tool the host brought under this name is the one it wants.)
            if !tools.iter().any(|tool| tool.name() == asking.name()) {
                tools.push(asking);
            }
        }
        self.turn_has_tools(&tools);
        let gated = self.run_tools(tools, cwd.clone()).await;
        told_as_given(&mut history, agent.system_prompt.as_deref(), &self.hider());
        let barrier = agent.config.artifact_barrier.clone().unwrap_or_default();
        // The session keeps its compaction archives: a summary in the stored history points at
        // them, and every turn can read them.
        let archives = Arc::new(Mutex::new(stored_archives));
        let points = Arc::new(TurnPoints {
            session: self.clone(),
            masker: self.hider(),
            archives: archives.clone(),
            kept: Mutex::new(Kept {
                messages: history.len(),
                // (The run would put its system prompt before it.)
                rewritten: crate::history_shape::lacks_system(
                    history.first(),
                    agent.system_prompt.as_deref(),
                ),
            }),
            seen: Mutex::default(),
            rebuild: Mutex::default(),
        });
        let mut run_config = agent.config;
        run_config.context_archives = Some(archives.clone());
        run_config.safe_points = Some(points.clone());
        run_config.meter = Some(self.meter.clone());
        run_config.spent = spent;
        let usage_scope = run_config.usage_scope.clone();
        let runner = CoreRunner::with_config(
            agent.model,
            gated,
            run_config.max_turns,
            barrier,
            run_config,
        );
        let prompt = match prompted.then(|| history.pop()).flatten() {
            Some(message) => message.content,
            None => Vec::new(),
        };
        let partial = Arc::new(Mutex::new(String::new()));
        let sink_partial = partial.clone();
        let session = self.clone();
        // Chunks get the attempt of the model call they belong to; the partial text keeps only
        // the current attempt's chunks of the call in progress.
        let mut attempts = crate::turn_loop::ChunkAttempts::default();
        let mut call_start = 0usize;
        let host = agent.host;
        let told = host.clone();
        let mut on_event = move |event: StreamEvent| {
            if let Some(host) = &told {
                host.event(&event);
            }
            let event = attempts.number(event);
            match event.event_type.as_str() {
                "stream_retry" => sink_partial.lock().truncate(call_start),
                "usage" | "compaction" => call_start = sink_partial.lock().len(),
                _ => {}
            }
            if event.event_type == "token" {
                if let Some(text) = event.data.as_str() {
                    sink_partial.lock().push_str(text);
                } else if let Some(text) = event.data.get("text").and_then(Value::as_str) {
                    sink_partial.lock().push_str(text);
                }
            }
            if event.event_type == "tool_start"
                && event.data.get("name") == Some(&json!("update_plan"))
            {
                if let Some(id) = event.data.get("id").and_then(Value::as_str) {
                    session.plan_arguments.lock().insert(
                        id.to_string(),
                        event.data.get("arguments").cloned().unwrap_or(Value::Null),
                    );
                }
            }
            session.ingest(event);
        };
        let run = Box::pin(runner.run_with_parts_streaming_cancellable(
            uuid::Uuid::new_v4().to_string(),
            agent.system_prompt,
            prompt,
            Some(history),
            &mut on_event,
            slot.cancel.clone(),
        ));
        let outcome = Box::pin(self.meter.measure(usage_scope.as_deref(), run)).await;
        let text = partial.lock().clone();
        self.end_of_chunks();
        // What the turn still asked of the host is over before its end is logged.
        if let Some(host) = &host {
            host.finish();
        }
        let rebuild = points.rebuild.lock().take();
        Leg {
            outcome,
            rebuild,
            text,
            points,
            host,
            _runner: runner,
        }
    }

    /// Calls the loop started and never ended (a cancel aborted them): end them.
    pub(super) fn end_open_calls(&self, status: &str) {
        self.call_hooks.clear();
        let compaction = match status {
            "cancelled" => CompactStatus::Cancelled,
            _ => CompactStatus::Failed,
        };
        self.end_compaction(compaction, "the turn ended before it was done");
        self.live_calls.end_all();
        let open: Vec<InFlightCall> = self.in_flight.lock().drain(..).collect();
        let result = crate::history_shape::unfinished_call_result(status);
        for call in open {
            self.emit(kind::TOOL_END, {
                let mut payload = json!({"id": call.id, "name": call.name, "status": status,
                           "kind": call.kind.as_str(), "locations": call.locations,
                           "result": result});
                if let Some(terminal) = call.terminal_id {
                    payload["terminal_id"] = json!(terminal);
                }
                if let Some(signal) = call.signal {
                    payload["signal"] = json!(signal);
                }
                payload
            });
        }
    }

    /// What the calls of the running turn that finished, failed or were refused answered: a turn that ends
    /// before its loop took these up stores them, and not that the call was cancelled.
    pub(super) fn settled_results(&self) -> std::collections::BTreeMap<String, String> {
        let results = self.host.store.results_of_last_turn(&self.id, true);
        results.unwrap_or_default()
    }

    /// A warning of the turn: told as an event and kept with the warnings of its result.
    fn warn_of_turn(&self, result: &mut Value, code: &str, message: String) {
        let warning = json!({"code": code, "message": message});
        self.emit(kind::WARNING, warning.clone());
        if let Some(object) = result.as_object_mut() {
            let warnings = object.entry("warnings").or_insert_with(|| json!([]));
            if let Some(warnings) = warnings.as_array_mut() {
                warnings.push(warning);
            }
        }
    }

    /// Record how a turn ended. In one write: its conversation, what it cost, what the end does to
    /// the queue, the files it changed, and `turn_end`.
    async fn end_turn(self: &Arc<Self>, turn_id: &str, outcome: TurnOutcome) {
        let TurnOutcome {
            reason,
            failure,
            result,
            partial_text,
            conversation,
        } = outcome;
        self.sandbox_turn_ended();
        let files = self.files_changed(turn_id).await;
        let had_result = result.is_some();
        let mut result = result.unwrap_or_else(|| {
            json!({"content": partial_text, "stop_reason": reason.as_str(), "tool_calls_count": 0})
        });
        if let Some(object) = result.as_object_mut() {
            object
                .entry("stop_reason")
                .or_insert(json!(reason.as_str()));
            object.insert("jobs".into(), json!(self.jobs_listed().await));
            // The run reports the warnings of its own store, which may be this one.
            let known = object.get("warnings").and_then(Value::as_array);
            let mut warnings = known.cloned().unwrap_or_default();
            for warning in self.host.store.warnings().iter().map(|w| json!(w)) {
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
            if !warnings.is_empty() {
                object.insert("warnings".into(), Value::Array(warnings));
            }
        }
        // usage fallback: a loop that reported per-call usage only in its result
        if had_result {
            let streamed_usage = self.usage_streamed.swap(false, Ordering::SeqCst);
            if !streamed_usage {
                for usage in result_usages(&result) {
                    match usage {
                        Ok(mut usage) => {
                            self.add_meter(&mut usage);
                            self.emit(kind::USAGE, usage);
                        }
                        Err(why) => self.warn_of_turn(&mut result, "usage_unreadable", why),
                    }
                }
            }
        }
        let mut payload =
            json!({"turn_id": turn_id, "stop_reason": reason.as_str(), "result": result});
        if let Some(failure) = failure {
            payload["message"] = failure["message"].clone();
            payload["error"] = failure;
        }
        let conversation = conversation.map(|(mut history, points)| {
            points.mask_new(&mut history);
            (history, points)
        });
        let settled = match reason {
            StopReason::EndTurn => Default::default(),
            _ => self.settled_results(),
        };
        // The turn stops being the running one as its end is recorded (both under the turn lock):
        // a prompt sent as soon as the end arrives finds the session free, and a close sees either
        // the running turn or its end already in the log. When a message waits, the slot passes to
        // it under the same lock: nothing gets in between.
        let (finished, next) = {
            let mut active = self.active.lock();
            let finished = active.take();
            let ended = self.commit::<_, UiError>(|state, events| {
                if let Some((history, points)) = &conversation {
                    points.keep(history, state);
                }
                state
                    .answer_open_calls_from(&settled, crate::history_shape::UNFINISHED_CALL_RESULT);
                state.queue.turn_ended(reason);
                if let Some(files) = files {
                    files.record(state, events);
                }
                events.push((kind::TURN_END.to_string(), payload));
                Ok(state.queue.next().is_some())
            });
            let next = matches!(ended, Ok((true, _))) && self.refuse_closed().is_ok();
            let slot = next.then(|| {
                let (turn, slot) = ActiveTurn::new(CancellationToken::new());
                *active = Some(turn);
                slot
            });
            (finished, slot)
        };
        if let Some(turn) = finished {
            turn.done.cancel();
            self.turn_over.notify_waiters();
        }
        if let Some(slot) = next {
            self.spawn_turn(slot, Message::Waiting);
        }
    }
}

fn plan_entries(arguments: Option<&Value>, remembered: &Value) -> Option<Vec<Value>> {
    let steps = arguments
        .and_then(|a| a.get("steps"))
        .or_else(|| remembered.get("steps"))?
        .as_array()?;
    Some(
        steps
            .iter()
            .map(|step| {
                let content = step
                    .get("title")
                    .or_else(|| step.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let status = step
                    .get("status")
                    .and_then(Value::as_str)
                    .filter(|s| matches!(*s, "pending" | "in_progress" | "completed"))
                    .unwrap_or("pending");
                json!({"content": content, "priority": "medium", "status": status})
            })
            .collect(),
    )
}

/// The `usage` event of each call a run's result names, for a loop that streamed none: the members a
/// streamed one has. A call whose usage cannot be read is named in its place.
fn result_usages(result: &Value) -> Vec<Result<Value, String>> {
    let usages = result.get("model_usages").and_then(Value::as_array);
    let read = |(at, usage): (usize, &Value)| {
        <crate::types::ModelUsage as serde::Deserialize>::deserialize(usage)
            .map(|usage| crate::turn_loop::usage_data(&usage))
            .map_err(|error| {
                format!(
                    "the usage of model call {} could not be read, and no usage event tells it: {error}",
                    at + 1
                )
            })
    };
    usages.into_iter().flatten().enumerate().map(read).collect()
}

#[cfg(test)]
mod result_usage_tests {
    use super::result_usages;
    use serde_json::json;

    #[test]
    fn a_usage_read_from_a_result_has_every_member_of_a_streamed_one() {
        let used = crate::types::ModelUsage {
            prompt_tokens: 300,
            cached_prompt_tokens: 100,
            cache_write_tokens: 40,
            completion_tokens: 20,
            reasoning_tokens: 8,
            total_tokens: 320,
            estimated_cost_usd: Some(0.5),
            ..Default::default()
        };
        assert_eq!(
            result_usages(&json!({ "model_usages": [used] })),
            vec![Ok(json!({
                "prompt_tokens": 300,
                "completion_tokens": 20,
                "cached_tokens": 100,
                "cache_write_tokens": 40,
                "reasoning_tokens": 8,
                "cost_usd": 0.5,
            }))]
        );
    }

    #[tokio::test]
    async fn a_turn_that_streamed_no_usage_tells_each_call_it_can_read_and_warns_of_the_others() {
        use super::super::tests::{host_with, ScriptModel, TestFactory};
        use super::super::SessionOptions;
        use super::{StopReason, TurnOutcome};
        use std::sync::atomic::Ordering;

        let factory = TestFactory::new(ScriptModel::new(vec![]), Vec::new());
        let (host, _) = host_with(factory);
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let used = |prompt_tokens: u64| crate::types::ModelUsage {
            prompt_tokens,
            ..Default::default()
        };
        let result = json!({"model_usages": [used(1), {"prompt_tokens": "many"}, used(3)]});
        assert!(!session.usage_streamed.load(Ordering::SeqCst));
        let outcome = TurnOutcome {
            result: Some(result),
            ..TurnOutcome::new(StopReason::EndTurn)
        };
        session.end_turn("t1", outcome).await;
        let log = host.stored_events(session.id(), 0).unwrap();
        let of = |kind: &str| {
            let found = log.iter().filter(|event| event.kind == kind);
            found.map(|event| &event.payload).collect::<Vec<_>>()
        };
        let told: Vec<_> = of("usage")
            .iter()
            .map(|u| u["prompt_tokens"].clone())
            .collect();
        assert_eq!(told, [json!(1), json!(3)]);
        let warnings = of("warning");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0]["code"], "usage_unreadable");
        let message = warnings[0]["message"].as_str().unwrap();
        assert!(message.contains("model call 2 "), "{message}");
        assert_eq!(of("turn_end")[0]["result"]["warnings"][0], *warnings[0]);
    }
}

#[cfg(test)]
mod attempt_tests {
    use super::super::tests::{host_with, text};
    use super::super::{SessionFactory, SessionOptions, TurnAgent, TurnBuild, UiError};
    use crate::models::{ModelBackend, ModelCallOptions, ModelError, ModelEvent, ModelReply};
    use crate::types::{ChatMessage, ModelResponse};
    use crate::RunnerConfig;
    use serde_json::{json, Value};
    use std::sync::Arc;

    /// A model whose first attempt is overloaded mid-stream and whose retry answers.
    struct OverloadedOnce;

    #[async_trait::async_trait]
    impl ModelBackend for OverloadedOnce {
        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            Err("the model answers through `call`".into())
        }

        async fn call(
            &self,
            _history: &[ChatMessage],
            _tools: &[Value],
            _schema: Option<&Value>,
            _options: &ModelCallOptions,
            on_event: &mut (dyn FnMut(ModelEvent) + Send),
        ) -> Result<ModelReply, ModelError> {
            on_event(ModelEvent::Reasoning {
                attempt: 0,
                text: "thinking".into(),
            });
            on_event(ModelEvent::Text {
                attempt: 0,
                text: "half an ans".into(),
            });
            on_event(ModelEvent::Retry {
                attempt: 1,
                reason: "overloaded".into(),
                status: Some(529),
                delay_ms: 0,
                usage: None,
            });
            on_event(ModelEvent::Text {
                attempt: 1,
                text: "the answer".into(),
            });
            let response: ModelResponse = serde_json::from_value(json!({
                "content": "the answer", "tool_calls": [],
                "prompt_tokens": 10, "cached_prompt_tokens": 0, "cache_write_tokens": 0,
                "completion_tokens": 5, "reasoning_tokens": 0, "total_tokens": 15,
                "latency_ms": 0.0, "provider": "mock", "model": "mock",
                "estimated_cost_usd": null
            }))
            .unwrap();
            let mut reply = ModelReply::from_response(response);
            reply.attempt = 1;
            Ok(reply)
        }
    }

    struct Factory;

    impl SessionFactory for Factory {
        fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
            Ok(TurnAgent {
                model: Arc::new(OverloadedOnce),
                tools: vec![],
                config: RunnerConfig::default(),
                system_prompt: None,
                host: None,
            })
        }
    }

    #[tokio::test]
    async fn a_retried_attempts_chunks_carry_its_number_in_the_session_log() {
        let (host, _) = host_with(Arc::new(Factory));
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let mut turn = session.prompt(text("go")).await.unwrap();
        while turn.next().await.is_some() {}
        let log: Vec<(String, Value)> = host
            .stored_events(session.id(), 0)
            .unwrap()
            .into_iter()
            .filter(|e| matches!(e.kind.as_str(), "token" | "thought" | "stream_retry"))
            .map(|e| {
                let value = if e.kind == "stream_retry" {
                    json!(e.payload["attempt"])
                } else {
                    json!([e.payload["text"], e.payload["attempt"]])
                };
                (e.kind, value)
            })
            .collect();
        // The end of a chunk that a secret can begin with shows with what comes after it.
        let mut joined: Vec<(String, Value)> = Vec::new();
        for (kind, value) in log {
            match joined.last_mut() {
                Some((last, text)) if *last == kind && value.is_array() && text[1] == value[1] => {
                    let all = [&text[0], &value[0]].map(|t| t.as_str().unwrap()).concat();
                    text[0] = json!(all);
                }
                _ => joined.push((kind, value)),
            }
        }
        assert_eq!(
            joined,
            vec![
                ("thought".to_string(), json!(["thinking", 1])),
                ("token".to_string(), json!(["half an ans", 1])),
                ("stream_retry".to_string(), json!(2)),
                ("token".to_string(), json!(["the answer", 2])),
            ]
        );
    }

    /// The database file is a link, whose target ish leaves as it is: every turn says so, once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_turn_reports_that_its_session_store_is_not_private() {
        use super::super::{ProcessJobs, SessionHost, SessionHostConfig, SessionStore};
        let dir = tempfile::tempdir().unwrap();
        let (target, link) = (dir.path().join("real.db"), dir.path().join("sessions.db"));
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let host = SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open(&link).unwrap()),
            factory: Arc::new(Factory),
            jobs: ProcessJobs::new(),
        });
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        let mut turn = session.prompt(text("go")).await.unwrap();
        while turn.next().await.is_some() {}
        let events = host.stored_events(session.id(), 0).unwrap();
        let end = events.iter().find(|e| e.kind == "turn_end").unwrap();
        let warnings = end.payload["result"]["warnings"].as_array().unwrap();
        let stored = warnings.iter().filter(|w| w["code"] == "store_not_private");
        assert_eq!(stored.count(), 1, "{warnings:?}");
    }
}

#[cfg(test)]
mod masking_tests {
    use super::drop_secret_reasoning;
    use super::{Hider, Redactor};
    use crate::types::{ChatMessage, MessagePart};
    use ish_data_plane::masking::SecretMasker;

    #[test]
    fn reasoning_with_a_secret_in_any_field_is_left_out() {
        let secret = "hunter2-very-private";
        let thought = |signature: Option<&str>, encrypted: Option<&str>| MessagePart::Reasoning {
            text: None,
            signature: signature.map(Into::into),
            encrypted: encrypted.map(Into::into),
            provider_data: None,
        };
        let masker = Hider {
            masker: Some(SecretMasker::new(vec![secret.into()])),
            redactor: Redactor::default(),
        };
        let content = vec![
            thought(Some(secret), None),
            thought(None, Some(secret)),
            MessagePart::text("a"),
        ];
        let mut message = ChatMessage::with_parts("assistant", content);
        drop_secret_reasoning(&mut message, &masker);
        assert_eq!(message.content, [MessagePart::text("a")]);
    }

    #[test]
    fn reasoning_with_a_secret_is_left_out_and_the_rest_is_kept_as_it_came() {
        let thought = |text: &str| MessagePart::Reasoning {
            text: Some(text.into()),
            signature: Some("signed".into()),
            encrypted: None,
            provider_data: None,
        };
        let secret = "hunter2-very-private";
        let content = vec![
            thought(&format!("{secret} it is")),
            thought("clean"),
            MessagePart::text("the answer"),
        ];
        let kept = content[1..].to_vec();
        let masker = Hider {
            masker: Some(SecretMasker::new(vec![secret.into()])),
            redactor: Redactor::default(),
        };
        let mut message = ChatMessage::with_parts("assistant", content);
        drop_secret_reasoning(&mut message, &masker);
        assert_eq!(message.content, kept);
    }
}

#[cfg(test)]
mod title_tests {
    use super::tool_title;
    use serde_json::json;

    #[test]
    fn a_title_names_a_file_of_the_folder_relative_to_it() {
        let root = if cfg!(windows) { "C:/" } else { "/" };
        let at = |path: &str| {
            let path = format!("{root}{path}");
            path.replace('/', std::path::MAIN_SEPARATOR_STR)
        };
        let own = |path: &str| path.replace('/', std::path::MAIN_SEPARATOR_STR);
        let ws = at("ws");
        let title = |path: &str, cwd: Option<&str>| tool_title("edit", &json!({"path": path}), cwd);
        for (path, shown) in [
            (at("ws/src/a.rs"), own("src/a.rs")),
            (at("ws/new/.././src/a.rs"), own("src/a.rs")),
            (at("ws"), ".".into()),
            (at("ws/src/.."), ".".into()),
            (at("other/a.rs"), at("other/a.rs")),
            (at("ws/../other/a.rs"), at("other/a.rs")),
            (at("ws-other/a.rs"), at("ws-other/a.rs")),
            ("src/../a.rs".into(), "src/../a.rs".into()),
        ] {
            assert_eq!(title(&path, Some(&ws)), format!("edit {shown}"), "{path}");
        }
        let inside = at("ws/src/a.rs");
        assert_eq!(title(&inside, None), format!("edit {inside}"));
        let command = json!({"command": format!("cat {inside}\nls")});
        let shown = tool_title("bash", &command, Some(&ws));
        assert_eq!(shown, format!("cat {inside}"));
        assert_eq!(tool_title("task", &json!({}), Some(&ws)), "task");
    }
}

#[cfg(test)]
mod decoding_tests {
    use super::decoding;

    #[test]
    fn a_decoder_that_panics_refuses_the_image() {
        let refused = decoding(|| -> Result<(), String> { panic!("decoder bug") });
        assert_eq!(refused, Err("the image could not be decoded".to_string()));
        assert_eq!(decoding(|| Ok(1)), Ok(1));
        assert_eq!(
            decoding(|| Err::<(), _>("bad".to_string())),
            Err("bad".to_string())
        );
    }
}
