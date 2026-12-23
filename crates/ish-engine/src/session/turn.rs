//! One turn of a session: build the agent, run the loop with the session's cancellation token,
//! translate the loop's [`StreamEvent`]s into core events, and end the turn with `turn_end`.

use super::gate::GatedTool;
use super::queue::{Delivery, HoldReason, QueueError, QueueState, QueuedMessage};
use super::store::SessionState;
use super::{ActiveTurn, InFlightCall, Session, TurnAgent, TurnBuild, TurnHooks};
use crate::steering::{Continue, SafePoint, SafePoints, Steer};
use crate::types::{AgentResult, ChatMessage, MessagePart, StreamEvent};
use crate::CoreRunner;
use futures::FutureExt;
use ish_data_plane::approvals::RunSpent;
use ish_data_plane::events::{
    kind, payload, tool_locations, CompactStatus, CompactionTrigger, ContentPart, Mode,
    PermissionResolved, RefusedBy, SessionMeter, StopReason, ToolKind, TurnSource, TurnStart,
    UiError,
};
use ish_data_plane::masking::SecretMasker;
use ish_data_plane::redact::Redactor;
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

tokio::task_local! {
    /// The session whose turn is running on this task: lets a subagent's run forward its events.
    static CURRENT_SESSION: Arc<Session>;
}

/// Forward an event a subagent produced to its parent's session stream. Returns `false` outside a
/// session turn. Each forwarded event gets the parent's next `sequence`, `parent_tool_call_id`,
/// and keeps the subagent's own `sequence` as `child_sequence`.
pub fn forward_child_event(parent_tool_call_id: &str, event: StreamEvent) -> bool {
    CURRENT_SESSION
        .try_with(|session| session.forward_child_event(parent_tool_call_id, event))
        .is_ok()
}

/// The current turn's session, captured so a spawned task can keep forwarding child events:
/// `let scope = current_scope(); tokio::spawn(async move { match scope { Some(s) => s.run(work).await, None => work.await } })`.
#[derive(Clone)]
pub struct SessionScope(Arc<Session>);

impl SessionScope {
    pub(super) fn of(session: &Arc<Session>) -> Self {
        Self(session.clone())
    }

    pub(crate) fn session(&self) -> &Arc<Session> {
        &self.0
    }

    pub async fn run<F: std::future::Future>(&self, future: F) -> F::Output {
        let owner = Some(self.0.id.clone());
        let access = Some(super::plan::access(&self.0));
        CURRENT_SESSION
            .scope(
                self.0.clone(),
                ish_caps::jobs::with_job_owner(owner, crate::access::within(access, future)),
            )
            .await
    }
}

pub fn current_scope() -> Option<SessionScope> {
    CURRENT_SESSION
        .try_with(|session| SessionScope(session.clone()))
        .ok()
}

pub(crate) fn tool_title(tool: &str, arguments: &Value) -> String {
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
        Some(path) => format!("{tool} {path}"),
        None => tool.to_string(),
    }
}

/// The turn slot, as the turn that holds it sees it.
pub(super) struct Slot {
    pub cancel: CancellationToken,
    pub done: Arc<CancellationToken>,
}

/// What a turn starts with.
pub(super) enum Message {
    /// A prompt whose start is recorded.
    Started(Box<StartedTurn>),
    /// The next message of the queue.
    Waiting,
}

/// What building an agent gave. A factory that panics fails its turn like any panic in it.
type Built = std::thread::Result<Result<TurnAgent, UiError>>;

pub(super) struct StartedTurn {
    turn_id: String,
    /// The message is the last one of the stored conversation; otherwise why it cannot be.
    stored: Result<(), crate::CoreRunnerError>,
    agent: Built,
}

/// A message as the model gets it, with the turn it starts.
struct Opening {
    turn_id: String,
    parts: Vec<ContentPart>,
    message: Result<ChatMessage, crate::CoreRunnerError>,
    system_prompt: Option<String>,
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

impl Default for TurnOrigin {
    fn default() -> Self {
        Self {
            source: TurnSource::Prompt,
            message_id: None,
            command: None,
        }
    }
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
        let parts = masked_parts(parts.to_vec(), &masker);
        Self::prepared(parts, limits, system_prompt, masker)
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
            system_prompt,
            origin: TurnOrigin::default(),
        }
    }

    /// Start the turn in `state`: the message is in the conversation as the turn starts.
    fn record(&self, state: &mut SessionState, events: &mut Vec<(String, Value)>) {
        if let Ok(message) = &self.message {
            let first = state.history.first();
            let first = first.and_then(|first| serde_json::from_value(first.clone()).ok());
            let system = self.system_prompt.as_deref();
            // As the run puts it there, so the stored conversation has the positions of the run's.
            if crate::history_shape::lacks_system(first.as_ref(), system) {
                let system = json!(ChatMessage::system(system.unwrap_or_default()));
                if state.history.is_empty() {
                    state.history.push(system);
                } else {
                    let rest = std::mem::take(&mut state.history);
                    state.rewrite_history(std::iter::once(system).chain(rest).collect());
                }
            }
            state.prompt_mark = Some(super::fork::PromptMark {
                turn_id: self.turn_id.clone(),
                epoch: state.history_epoch,
                messages: state.history.len(),
            });
            state.history.push(json!(message));
        }
        events.push((
            kind::TURN_START.to_string(),
            payload(&TurnStart {
                turn_id: self.turn_id.clone(),
                prompt: self.parts.clone(),
                source: self.origin.source,
                message_id: self.origin.message_id.clone(),
                command: self.origin.command.clone(),
            }),
        ));
        if self.origin.command.is_none() {
            state.title_from(&self.parts, events);
        }
    }

    fn started(self, agent: Built) -> StartedTurn {
        StartedTurn {
            turn_id: self.turn_id,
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

/// The safe points of a session's run: each stores the conversation so far.
struct TurnPoints {
    session: Arc<Session>,
    /// The masker the run was built with.
    masker: Hider,
    archives: Arc<Mutex<BTreeMap<String, String>>>,
    kept: Mutex<Kept>,
    /// The steered messages as the loop was given them.
    seen: Mutex<Vec<QueuedMessage>>,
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
            mask_message(message, &self.masker);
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
            drop_secret_reasoning(&mut message, &self.masker);
            json!(message)
        });
        if self.kept.lock().rewritten {
            state.rewrite_history(new.collect());
        } else {
            state.history.extend(new);
        }
        state.context_archives = self.archives.lock().clone();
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
        let steers = self.session.state.lock().queue.steers().to_vec();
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
            spent,
            ..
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
                    let steer = steers.iter().find(|(id, _)| id == &message.id);
                    // One that was changed or removed meanwhile is not the one that was checked.
                    if !state.queue.take(message) {
                        continue;
                    }
                    if let Some((_, checked)) = steer {
                        state.history.push(json!(checked));
                        given.push(checked.clone());
                    }
                }
            }
            state.set_meter(session.meter.read());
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
            state.set_meter(self.session.meter.read());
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

/// What a user sent, with the secrets in its texts masked.
fn masked_parts(mut parts: Vec<ContentPart>, masker: &Hider) -> Vec<ContentPart> {
    let texts = parts.iter_mut().filter_map(|part| match part {
        ContentPart::Text { text } => Some(text),
        ContentPart::Resource { text, .. } => text.as_mut(),
        _ => None,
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
    let clean = |text: &str| masker.mask(text) == text;
    message.content.retain(|part| match part {
        MessagePart::Reasoning {
            text,
            provider_data,
            ..
        } => {
            text.as_deref().is_none_or(clean)
                && provider_data
                    .as_ref()
                    .is_none_or(|data| clean(&data.to_string()))
        }
        _ => true,
    });
}

/// A whole conversation as it is stored.
pub(super) fn masked_history(history: &[ChatMessage], masker: &Hider) -> Vec<Value> {
    let stored = history.iter().map(|message| {
        let mut message = message.clone();
        mask_message(&mut message, masker);
        drop_secret_reasoning(&mut message, masker);
        json!(message)
    });
    stored.collect()
}

pub(super) fn mask_value(value: &mut Value, masker: &Hider) {
    match value {
        Value::String(text) => *text = masker.mask(text),
        Value::Array(items) => items.iter_mut().for_each(|item| mask_value(item, masker)),
        Value::Object(members) => members
            .values_mut()
            .for_each(|member| mask_value(member, masker)),
        _ => {}
    }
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

/// The change a finished edit made to `path`: `None` when the file cannot be shown or is as it was.
fn edit_diff(cwd: Option<&str>, path: &str, old_text: &Option<String>) -> Option<Value> {
    let new_text = read_small(&resolve(cwd, path))?;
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
        let Ok(cwd) = CURRENT_SESSION.try_with(|session| session.cwd()) else {
            return;
        };
        if start {
            if text("name").map(ToolKind::of_tool) != Some(ToolKind::Edit) {
                return;
            }
            let locations = tool_locations(event.data.get("arguments").unwrap_or(&Value::Null));
            if let Some(path) = locations.first().and_then(|l| l["path"].as_str()) {
                let old_text = read_small(&resolve(cwd.as_deref(), path));
                self.0.insert(id.to_string(), (path.to_string(), old_text));
            }
            return;
        }
        let edit = self.0.remove(id);
        let completed = event.data.get("failed").and_then(Value::as_bool) != Some(true)
            && matches!(text("status"), None | Some("completed"));
        if let Some(diff) = edit
            .filter(|_| completed)
            .and_then(|(path, old_text)| edit_diff(cwd.as_deref(), &path, &old_text))
        {
            event.data["diff"] = diff;
        }
    }
}

impl Session {
    pub(crate) fn forward_child_event(&self, parent_tool_call_id: &str, event: StreamEvent) {
        let child_sequence = event.sequence;
        for (kind, payload) in self.translate(event, false) {
            self.emit_with(
                &kind,
                payload,
                Some(parent_tool_call_id.to_string()),
                child_sequence,
            );
        }
    }

    /// Record an event of the running loop.
    pub(crate) fn ingest(&self, event: StreamEvent) {
        for (kind, payload) in self.translate(event, true) {
            self.emit(&kind, payload);
        }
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
                    let cwd = self.cwd();
                    let old_text = if tool_kind == ToolKind::Edit {
                        path.as_ref()
                            .and_then(|p| read_small(&resolve(cwd.as_deref(), p)))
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
                vec![(
                    kind::TOOL_START.to_string(),
                    json!({
                        "id": id, "name": name, "kind": tool_kind.as_str(),
                        "title": tool_title(&name, &arguments),
                        "arguments": arguments, "locations": locations,
                    }),
                )]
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
                    let mut calls = self.in_flight.lock();
                    calls
                        .iter()
                        .position(|c| c.id == id)
                        .map(|i| calls.remove(i))
                } else {
                    None
                };
                let status = match data.get("status").and_then(Value::as_str) {
                    Some(status) => status.to_string(),
                    // The loop marks a call whose tool returned an error; a result's text
                    // (a grep hit, a compiler line) never makes a call failed.
                    None if call
                        .as_ref()
                        .is_some_and(|c| c.refused.is_some() || c.unfinished)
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
                let refused = by_loop.or(call.as_ref().and_then(|c| c.refused));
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
                        .and_then(|path| edit_diff(self.cwd().as_deref(), path, &call.old_text)),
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
            // (a subagent's concerns no conversation a client shows)
            kind::COMPACTION_STARTED => {
                if track && self.compaction.lock().is_none() {
                    let id = uuid::Uuid::new_v4().to_string();
                    self.start_compaction(&id, CompactionTrigger::Automatic);
                }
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
            // the number is the one the model reported
            context_estimated: false,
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
                let turn = Box::pin(session.scoped(session.turn(&slot, message, &begun)));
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
    ) -> Result<(Message, u64), UiError> {
        let agent = self.scoped(async { self.build_agent_caught(cancel) }).await;
        if let Some(refused) = input_refusal(&agent, &parts) {
            return Err(refused);
        }
        let masker = self.hider();
        let mut opening = Opening::new(&agent, &parts, masker).await;
        opening.turn_id = turn_id;
        let (_, events) = self.commit(|state, events| {
            if cancel.is_cancelled() {
                return Err(prompt_cancelled());
            }
            opening.record(state, events);
            Ok(())
        })?;
        let started = Box::new(opening.started(agent));
        Ok((Message::Started(started), events[0].sequence))
    }

    /// `future` as part of a turn of this session: its events, background jobs (listed, ended and
    /// found again after a restart by the session's job host) and tool access are the session's.
    async fn scoped<F: std::future::Future>(self: &Arc<Self>, future: F) -> F::Output {
        SessionScope(self.clone()).run(future).await
    }

    async fn turn(self: &Arc<Self>, slot: &Slot, message: Message, begun: &Mutex<Option<String>>) {
        match message {
            Message::Started(started) => {
                *begun.lock() = Some(started.turn_id.clone());
                self.run_turn(*started, slot).await;
            }
            Message::Waiting => {
                while let Some(message) = self.next_waiting(slot) {
                    let agent = self.build_agent_caught(&slot.cancel);
                    let refused = input_refusal(&agent, &message.parts);
                    let masker = self.hider();
                    let opening = Opening::new(&agent, &message.parts, masker).await;
                    let start = self.commit::<_, UiError>(|state, events| {
                        // Changed, removed or cancelled meanwhile: look again.
                        if slot.cancel.is_cancelled() || !state.queue.take(&message) {
                            return Ok(false);
                        }
                        if refused.is_some() {
                            return Ok(false);
                        }
                        opening.record(state, events);
                        Ok(true)
                    });
                    match start {
                        Ok((false, _)) => continue,
                        Ok((true, _)) => {
                            *begun.lock() = Some(opening.turn_id.clone());
                            self.run_turn(opening.started(agent), slot).await;
                        }
                        Err(_) => {}
                    }
                    return;
                }
            }
        }
    }

    /// The message to start with. A cancel that came before any started holds the queue.
    fn next_waiting(&self, slot: &Slot) -> Option<QueuedMessage> {
        if slot.cancel.is_cancelled() {
            let _ = self.commit::<_, UiError>(|state, _| {
                state.queue.hold(HoldReason::Cancelled);
                Ok(())
            });
        }
        self.refuse_closed().ok()?;
        self.state.lock().queue.next().cloned()
    }

    // ----- the queue -----

    /// Leave a message for the running turn or for after it. Without a running turn it starts one,
    /// unless the queue is held.
    #[cfg_attr(not(test), allow(dead_code))] // no operation calls it yet
    pub(crate) async fn send_message(
        self: &Arc<Self>,
        parts: Vec<ContentPart>,
        delivery: Delivery,
    ) -> Result<QueuedMessage, QueueError> {
        let parts = masked_parts(decodable_prompt(parts).await?, &self.hider());
        self.change_queue(|queue| queue.add(parts, delivery))
    }

    #[cfg_attr(not(test), allow(dead_code))] // no operation calls it yet
    pub(crate) async fn edit_message(
        self: &Arc<Self>,
        id: &str,
        parts: Vec<ContentPart>,
        seen: Option<&str>,
    ) -> Result<QueuedMessage, QueueError> {
        let parts = masked_parts(decodable_prompt(parts).await?, &self.hider());
        self.change_queue(|queue| queue.edit(id, parts, seen))
    }

    /// Change the queue; the change is stored, or did not happen. Then the next message runs, if
    /// one may.
    #[cfg_attr(not(test), allow(dead_code))] // no operation calls it yet
    pub(crate) fn change_queue<T>(
        self: &Arc<Self>,
        change: impl FnOnce(&mut QueueState) -> Result<T, QueueError>,
    ) -> Result<T, QueueError> {
        self.refuse_closed()?;
        let (out, _) = self.commit(|state, _| change(&mut state.queue))?;
        self.run_waiting();
        Ok(out)
    }

    // ----- a running turn -----

    /// Build the running turn again at its next safe point: the mode it was built for changed in a
    /// way that gives it other tools (an approved plan). It goes on as the same turn, from the
    /// same conversation, with what is left of its limits.
    #[cfg_attr(not(test), allow(dead_code))] // no operation calls it yet
    pub(crate) fn rebuild_turn(&self) {
        self.rebuild.store(true, Ordering::SeqCst);
    }

    pub(super) fn hider(&self) -> Hider {
        Hider {
            masker: self.masker.lock().clone(),
            redactor: self.redactor.clone(),
        }
    }

    fn build_agent_caught(&self, cancel: &CancellationToken) -> Built {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.build_agent(cancel)))
    }

    /// The agent for a turn that starts, or goes on, now.
    pub(super) fn build_agent(&self, cancel: &CancellationToken) -> Result<TurnAgent, UiError> {
        self.rebuild.store(false, Ordering::SeqCst);
        let (mode, config, cwd, options, folders, settings, sandbox, unconfined_allowed) = {
            let state = self.state.lock();
            (
                Mode::parse(&state.mode).unwrap_or(Mode::Auto),
                state.config.clone(),
                state.cwd.clone(),
                state.agent.clone(),
                state.folders.clone(),
                state.options.clone(),
                state.sandbox,
                state.unconfined_allowed,
            )
        };
        let build = TurnBuild {
            session_id: &self.id,
            outputs: self.outputs.clone(),
            mode,
            config: &config,
            cwd: cwd.as_deref(),
            folders: &folders,
            settings,
            sandbox,
            unconfined_allowed,
            agent: options.as_ref(),
            client: self.client_backend(),
            closing: self.closing.clone(),
            cancel: cancel.clone(),
        };
        let agent = self.factory().build_turn(&build)?;
        let masker = agent.config.secret_masker.clone();
        self.redactor.learn(self.factory().secrets());
        self.redactor
            .learn(masker.iter().flat_map(SecretMasker::known_secrets));
        // What is read later of a job's output, and what stays of any output in files, is masked as
        // this run masks its results.
        let outputs = Arc::new(masker.clone().unwrap_or_default());
        ish_caps::jobs::set_output_masker(&self.id, &outputs);
        *self.masker.lock() = masker;
        if (self.output_masker.lock().replace(outputs.clone())).is_none() {
            self.mask_earlier_outputs(outputs);
        }
        Ok(agent)
    }

    /// The tools of a run of the session: those its agent has and the MCP servers', behind the
    /// permission gate.
    pub(super) async fn run_tools(
        self: &Arc<Self>,
        mut tools: Vec<Arc<dyn ToolBackend>>,
    ) -> Vec<Arc<dyn ToolBackend>> {
        // MCP tools get names that are unique and short enough for every provider
        let taken = tools.iter().map(|tool| tool.name().to_string()).collect();
        tools.extend(super::mcp::session_tools(&self.mcp.lock().await, &taken));
        let delegation = if self.factory().wraps_client_tools() {
            self.client_backend()
                .map(|client| super::delegate::Delegation {
                    client,
                    session_id: self.id.clone(),
                    cwd: self.cwd(),
                })
        } else {
            None
        };
        tools
            .into_iter()
            .map(|inner| {
                Arc::new(GatedTool::new(inner, self.clone(), delegation.clone()))
                    as Arc<dyn ToolBackend>
            })
            .collect()
    }

    /// Run a turn whose start is recorded; it always ends with exactly one `turn_end`.
    async fn run_turn(self: &Arc<Self>, started: StartedTurn, slot: &Slot) {
        let StartedTurn {
            turn_id,
            stored,
            agent,
        } = started;
        let mut agent = built(agent);
        if let Err(error) = stored {
            let failure = error.event_payload();
            self.emit(kind::ERROR, failure.clone());
            self.end_turn(
                &turn_id,
                TurnOutcome {
                    failure: Some(failure),
                    ..TurnOutcome::new(StopReason::Error)
                },
            );
            return;
        }
        // The first run gets the message as its prompt, a later one goes on from the conversation.
        let mut prompted = true;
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
                    self.end_turn(
                        &turn_id,
                        TurnOutcome {
                            failure: Some(failure),
                            ..TurnOutcome::new(StopReason::Error)
                        },
                    );
                    return;
                }
            };
            // (Boxed: the loop's future is large, and a turn is several layers of calls.)
            let leg = Box::pin(self.run_leg(built, prompted, spent.take(), slot)).await;
            if let Some(failure) = leg.host.as_ref().and_then(|host| host.failure()) {
                self.end_open_calls("failed");
                self.emit(kind::ERROR, failure.clone());
                self.end_turn(
                    &turn_id,
                    TurnOutcome {
                        failure: Some(failure),
                        partial_text: leg.text,
                        ..TurnOutcome::new(StopReason::Error)
                    },
                );
                return;
            }
            match (leg.outcome, leg.rebuild) {
                (Ok(result), Some(so_far)) => {
                    earlier.push(result);
                    spent = Some(so_far);
                    prompted = false;
                    agent = self.build_agent(&slot.cancel);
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
                    self.end_turn(
                        &turn_id,
                        TurnOutcome {
                            result: Some(json),
                            partial_text: leg.text,
                            conversation: Some((history, leg.points)),
                            ..TurnOutcome::new(reason)
                        },
                    );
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
                    self.end_turn(&turn_id, outcome);
                    return;
                }
            }
        }
    }

    /// One run of the loop from the stored conversation.
    async fn run_leg(
        self: &Arc<Self>,
        agent: TurnAgent,
        prompted: bool,
        spent: Option<RunSpent>,
        slot: &Slot,
    ) -> Leg {
        let (history_values, stored_archives) = {
            let state = self.state.lock();
            (state.history.clone(), state.context_archives.clone())
        };
        let mut history: Vec<ChatMessage> = history_values
            .into_iter()
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect();
        let gated = self.run_tools(agent.tools).await;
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
        let open: Vec<InFlightCall> = self.in_flight.lock().drain(..).collect();
        let how = match status {
            "failed" => "failed".to_string(),
            other => format!("was {other}"),
        };
        for call in open {
            self.emit(kind::TOOL_END, {
                let mut payload = json!({"id": call.id, "name": call.name, "status": status,
                           "kind": call.kind.as_str(), "locations": call.locations,
                           "result": format!("the call {how} before it finished")});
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

    /// What the calls of the running turn that finished or were refused answered: a turn that ends
    /// before its loop took these up stores them, and not that the call was cancelled.
    pub(super) fn settled_results(&self) -> std::collections::BTreeMap<String, String> {
        let results = self.host.store.results_of_last_turn(&self.id, true);
        results.unwrap_or_default()
    }

    /// Record how a turn ended. In one write: its conversation, what it cost, what the end does to
    /// the queue, and `turn_end`.
    fn end_turn(self: &Arc<Self>, turn_id: &str, outcome: TurnOutcome) {
        let TurnOutcome {
            reason,
            failure,
            result,
            partial_text,
            conversation,
        } = outcome;
        let had_result = result.is_some();
        let mut result = result.unwrap_or_else(|| {
            json!({"content": partial_text, "stop_reason": reason.as_str(), "tool_calls_count": 0})
        });
        if let Some(object) = result.as_object_mut() {
            object
                .entry("stop_reason")
                .or_insert(json!(reason.as_str()));
            object.insert("jobs".into(), json!(self.jobs()));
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
                if let Some(usages) = result
                    .get("model_usages")
                    .and_then(Value::as_array)
                    .cloned()
                {
                    for usage in usages {
                        let mut usage = json!({
                            "prompt_tokens": usage["prompt_tokens"],
                            "completion_tokens": usage["completion_tokens"],
                            "cached_tokens": usage["cached_prompt_tokens"].as_u64().unwrap_or(0),
                            "cost_usd": usage["estimated_cost_usd"],
                        });
                        self.add_meter(&mut usage);
                        self.emit(kind::USAGE, usage);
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
                state.set_meter(self.meter.read());
                state.queue.turn_ended(reason);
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
        assert_eq!(
            log,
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
