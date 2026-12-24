//! One pump per session: the single reader of the session's event log on this connection.
//!
//! Per event it decides what the client sees, so a prompt and the between-turn traffic cooperate
//! without sending an event twice or dropping one:
//! * a standard event → `session/update`;
//! * a permission request or a plan → the agent-to-client request `session/request_permission`, a
//!   question → `elicitation/create`; a separate task waits for the answer, so the pump keeps
//!   reading. One that was answered elsewhere is taken back with `$/cancel_request`;
//! * the start of a turn this client did not send → its prompt, as `user_message_chunk`;
//! * an extension event inside a turn → queued, to ride in `_meta.ish.ext` of the next update or
//!   of the prompt response (`data.details.ext` when the turn failed);
//! * an extension event outside a turn → `_ish/session_event` at once;
//! * a turn's end → handed to the `session/prompt` waiting for it (with the queued extensions); with
//!   no prompt waiting, sent as `_ish/session_event`.
//!
//! A `session/load` is served by the pump too ([`Replay`]): it replays the log up to the last
//! event it delivered, the load is answered, and it goes on with the event after that one. Every
//! event therefore reaches the client once and in log order, also when a turn runs during the load.
//! A `session/resume` sends the state as it is now in place of the replay, and reads no more of the log
//! than that and the running turn. Both ask again what is still open.

use super::link::Link;
use crate::session::{EventCursor, Session, SessionHost};
use ish_data_plane::acp::client::{plan_answer, question_answer, ClientCaps};
use ish_data_plane::acp::mapping::{prompt_response, Mapper, Outbound};
use ish_data_plane::acp::method;
use ish_data_plane::events::{
    history_view_visible, kind, CoreEvent, PermissionOption, QuestionAnswer, UiError,
};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(crate) type PromptResult = Result<Value, UiError>;

/// How long the pump of a session that closed may take to deliver the rest of its log before a
/// new pump of the same session id takes over.
const DRAIN: Duration = Duration::from_secs(5);

/// What answers a load or a resume. It gets the sequence of the last event the client was sent.
pub(crate) type LoadAnswer = Box<dyn FnOnce(Result<u64, UiError>) + Send>;

/// A `session/load` or `session/resume` for the pump to serve: for a load it sends the history view
/// of the log up to the last event it delivered, then it calls `answer` (which queues the response,
/// or its error when the log cannot be read), then goes on with the events after it.
pub(crate) struct Replay {
    pub host: SessionHost,
    /// False for a resume: the client has the history.
    pub shown: bool,
    pub answer: LoadAnswer,
}

/// The `session/prompt` waiting for the end of its turn.
pub(crate) struct PromptWaiter {
    pub turn_id: String,
    pub done: oneshot::Sender<PromptResult>,
}

pub(crate) struct SessionCtx {
    pub session: Arc<Session>,
    pub waiter: Mutex<Option<PromptWaiter>>,
    /// This connection among the clients of the session ([`Session::attach_client`]).
    client: u64,
    caps: ClientCaps,
    /// The open requests the client was sent: the core's request id, and the id on the wire.
    asked: Mutex<HashMap<String, i64>>,
    pump: Mutex<Option<JoinHandle<()>>>,
    replays: mpsc::UnboundedSender<Replay>,
    /// Set by [`SessionCtx::finish`]: the rest of the log is queued without waiting for room.
    draining: CancellationToken,
}

impl SessionCtx {
    /// Start the pump from the event after `after`, serving `first` (the load that opened the
    /// session on this connection) before any live event.
    pub fn start(
        session: Arc<Session>,
        after: u64,
        link: Link,
        caps: ClientCaps,
        sessions: Arc<Mutex<HashMap<String, Arc<SessionCtx>>>>,
        first: Option<Replay>,
    ) -> Arc<Self> {
        let (replays, queued) = mpsc::unbounded_channel();
        let ctx = Arc::new(Self {
            session: session.clone(),
            waiter: Mutex::new(None),
            client: session.attach_client(caps.elicitation_form),
            caps,
            asked: Mutex::default(),
            pump: Mutex::new(None),
            replays,
            draining: CancellationToken::new(),
        });
        if let Some(first) = first {
            let _ = ctx.replays.send(first);
        }
        let cursor = session.events(Some(after));
        let task = tokio::spawn(run(ctx.clone(), cursor, queued, after, link, sessions));
        *ctx.pump.lock() = Some(task);
        ctx
    }

    /// Hand a load to the pump. The replay comes back when the pump has ended.
    pub fn replay(&self, replay: Replay) -> Result<(), Replay> {
        self.replays.send(replay).map_err(|refused| refused.0)
    }

    /// Whether the turn `event` is about was sent by a `session/prompt` of this connection.
    fn is_waited_for(&self, event: &CoreEvent) -> bool {
        let waiter = self.waiter.lock();
        waiter
            .as_ref()
            .is_some_and(|waiter| event.payload["turn_id"] == waiter.turn_id.as_str())
    }

    /// The client left; true when another one still follows the session.
    pub fn detach(&self) -> bool {
        self.session.detach_client(self.client)
    }

    pub fn stop(&self) {
        if let Some(task) = self.pump.lock().take() {
            task.abort();
        }
        self.waiter.lock().take();
    }

    /// Let the pump of a session that closed deliver the rest of its log (bounded), then stop it.
    pub async fn finish(&self) {
        self.draining.cancel();
        let task = self.pump.lock().take();
        if let Some(mut task) = task {
            if tokio::time::timeout(DRAIN, &mut task).await.is_err() {
                task.abort();
            }
        }
        self.waiter.lock().take();
    }
}

/// Wait until the client has read enough of what it was sent: the events wait in the log
/// meanwhile.
async fn room(ctx: &SessionCtx, link: &Link) {
    tokio::select! {
        _ = link.room(1) => {}
        _ = ctx.draining.cancelled() => {}
    }
}

async fn run(
    ctx: Arc<SessionCtx>,
    mut cursor: EventCursor,
    mut replays: mpsc::UnboundedReceiver<Replay>,
    after: u64,
    link: Link,
    sessions: Arc<Mutex<HashMap<String, Arc<SessionCtx>>>>,
) {
    let session_id = ctx.session.id().to_string();
    let mut mapper = named(Mapper::live(), &ctx.session).for_client(ctx.caps);
    let mut in_turn = false;
    // the sequence of the last event this pump handled: a replay ends exactly there
    let mut delivered = after;
    loop {
        room(&ctx, &link).await;
        // a load waiting is served before the next live event (`EventCursor::next` loses nothing
        // when it is dropped while waiting)
        let event = tokio::select! {
            biased;
            Some(replay) = replays.recv() => {
                serve_replay(&ctx, &link, replay, delivered, &mut mapper, &mut in_turn).await;
                continue;
            }
            event = cursor.next() => match event {
                Some(event) => event,
                None => break,
            },
        };
        delivered = event.sequence;
        match event.kind.as_str() {
            kind::TURN_START => {
                in_turn = true;
                let shown = if ctx.is_waited_for(&event) {
                    mapper.map(&event)
                } else {
                    mapper.announce(&event)
                };
                for outbound in shown {
                    deliver(&ctx, &link, outbound);
                }
            }
            kind::TURN_END => {
                in_turn = false;
                let ext = mapper.take_pending();
                let waiter = if ctx.is_waited_for(&event) {
                    ctx.waiter.lock().take()
                } else {
                    None
                };
                match waiter {
                    Some(waiter) => {
                        let _ = waiter.done.send(prompt_response(&event, ext));
                    }
                    None => {
                        for item in ext {
                            send_extension(&link, &session_id, item);
                        }
                        send_extension(&link, &session_id, event.to_json());
                    }
                }
            }
            _ => {
                if let kind::PERMISSION_RESOLVED | kind::QUESTION_RESOLVED | kind::PLAN_RESOLVED =
                    event.kind.as_str()
                {
                    let id = event.payload_str("request_id").unwrap_or_default();
                    if let Some(sent) = ctx.asked.lock().remove(id) {
                        link.withdraw(sent);
                    }
                }
                for outbound in mapper.map(&event) {
                    deliver(&ctx, &link, outbound);
                }
                if !in_turn {
                    for item in mapper.take_pending() {
                        send_extension(&link, &session_id, item);
                    }
                }
            }
        }
    }
    // the session closed: the connection forgets it (a later load starts a fresh pump)
    {
        let mut map = sessions.lock();
        if map
            .get(&session_id)
            .is_some_and(|current| Arc::ptr_eq(current, &ctx))
        {
            map.remove(&session_id);
        }
    }
    // a load that came while the session closed still gets its replay and its answer
    replays.close();
    while let Ok(replay) = replays.try_recv() {
        serve_replay(&ctx, &link, replay, delivered, &mut mapper, &mut in_turn).await;
    }
}

/// Serve one load or resume: send what the client needs of the events up to `delivered`, answer, and
/// leave `mapper` ready for the event after `delivered`. A request that is still open, and that
/// this connection was not sent yet, is asked after the answer.
async fn serve_replay(
    ctx: &Arc<SessionCtx>,
    link: &Link,
    replay: Replay,
    delivered: u64,
    mapper: &mut Mapper,
    in_turn: &mut bool,
) {
    let served = if replay.shown {
        history_shown(ctx, link, &replay.host, delivered).await
    } else {
        state_resumed(ctx, &replay.host, delivered)
    };
    let served = match served {
        Ok(served) => served,
        Err(error) => {
            (replay.answer)(Err(error));
            return;
        }
    };
    (replay.answer)(Ok(delivered));
    let is_new = |event: &&CoreEvent| {
        let request = event.payload_str("request_id").unwrap_or("");
        !ctx.asked.lock().contains_key(request)
    };
    let ask: Vec<&CoreEvent> = served.open.iter().filter(is_new).collect();
    let mut now = named(Mapper::live(), &ctx.session).for_client(ctx.caps);
    // (a plan that is asked is shown with its request)
    let mut state = served.state;
    state.retain(|event| ask.iter().all(|asked| asked.sequence != event.sequence));
    for outbound in now.current_state(&state) {
        deliver(ctx, link, outbound);
    }
    for event in ask {
        for outbound in now.map(event) {
            deliver(ctx, link, outbound);
        }
    }
    *in_turn = served.in_turn;
    *mapper = served.mapper;
}

/// What serving a load or a resume found out.
struct Served {
    /// The state to send, for a client that was not sent the history.
    state: Vec<CoreEvent>,
    open: Vec<CoreEvent>,
    in_turn: bool,
    /// Knows the calls that still run.
    mapper: Mapper,
}

/// Send the history view of the events up to `delivered`. A request in it is shown as its tool
/// call's update.
async fn history_shown(
    ctx: &Arc<SessionCtx>,
    link: &Link,
    host: &SessionHost,
    delivered: u64,
) -> Result<Served, UiError> {
    let stored = host.stored_events(ctx.session.id(), 0)?;
    let seen: Vec<_> = stored
        .into_iter()
        .filter(|event| event.sequence <= delivered)
        .collect();
    let mut events = history_view_visible(&seen, &ctx.session.undone());
    // relative paths of earlier turns are resolved against the folder the session works in now,
    // which a load may have changed
    // extension events the live mapper still held are part of the replay
    let mut replayed = named(Mapper::replay(&events), &ctx.session).for_client(ctx.caps);
    let mut in_turn = false;
    for event in &events {
        match event.kind.as_str() {
            kind::TURN_START => in_turn = true,
            kind::TURN_END => in_turn = false,
            _ => {}
        }
        room(ctx, link).await;
        for outbound in replayed.map(event) {
            match outbound {
                Outbound::Update(params) => link.notify(method::SESSION_UPDATE, params),
                Outbound::Extension(params) => link.notify(method::ISH_SESSION_EVENT, params),
                // a request is shown as its call's update; an open one is asked after the answer
                Outbound::Permission { .. } | Outbound::Question { .. } | Outbound::Plan { .. } => {
                }
            }
        }
    }
    let open = ctx.session.open_requests();
    events.retain(|event| {
        let asks = matches!(
            event.kind.as_str(),
            kind::PERMISSION_REQUESTED | kind::QUESTION_REQUESTED | kind::PLAN_PRESENTED
        );
        let request = event.payload_str("request_id").unwrap_or("");
        asks && open.iter().any(|open| open == request)
    });
    Ok(Served {
        state: Vec::new(),
        open: events,
        in_turn,
        mapper: replayed.follow(),
    })
}

/// The same for a client that has the history: only the state as it is now is read, and of the log
/// the turn that runs, whose calls the next events go on with.
fn state_resumed(ctx: &SessionCtx, host: &SessionHost, delivered: u64) -> Result<Served, UiError> {
    let resumed = host.resumed(&ctx.session, delivered)?;
    let mut replayed = named(Mapper::replay(&resumed.turn), &ctx.session).for_client(ctx.caps);
    for event in &resumed.turn {
        replayed.map(event);
    }
    Ok(Served {
        state: resumed.state,
        open: resumed.open,
        in_turn: !resumed.turn.is_empty(),
        mapper: replayed.follow(),
    })
}

fn send_extension(link: &Link, session_id: &str, event: Value) {
    link.notify(
        method::ISH_SESSION_EVENT,
        json!({"sessionId": session_id, "event": event}),
    );
}

fn deliver(ctx: &Arc<SessionCtx>, link: &Link, outbound: Outbound) {
    match outbound {
        Outbound::Update(params) => link.notify(method::SESSION_UPDATE, params),
        Outbound::Extension(params) => link.notify(method::ISH_SESSION_EVENT, params),
        Outbound::Permission { request_id, params } => {
            ask_client(ctx, link, request_id, params, Asked::Permission)
        }
        Outbound::Question { request_id, params } => {
            ask_client(ctx, link, request_id, params, Asked::Question)
        }
        Outbound::Plan { request_id, params } => {
            ask_client(ctx, link, request_id, params, Asked::Plan)
        }
    }
}

#[derive(Clone, Copy)]
enum Asked {
    Permission,
    Question,
    Plan,
}

/// Send the client a request of the session, and apply its answer when it comes.
fn ask_client(ctx: &Arc<SessionCtx>, link: &Link, request_id: String, params: Value, what: Asked) {
    let method = match what {
        Asked::Permission | Asked::Plan => method::SESSION_REQUEST_PERMISSION,
        Asked::Question => method::ELICITATION_CREATE,
    };
    // A connection that is gone ends its turns itself.
    let Ok(sent) = link.start_request(method, params) else {
        return;
    };
    ctx.asked.lock().insert(request_id.clone(), sent.id());
    let ctx = ctx.clone();
    tokio::spawn(async move {
        // A client that left did not answer: another one may, and without one its turns end.
        let Some(outcome) = sent.reply().await else {
            return;
        };
        let outcome = outcome.map_err(|error| error.message);
        if !ctx.session.open_requests().contains(&request_id) {
            // already resolved (a cancel, or an answer given elsewhere): nothing to apply
            return;
        }
        match what {
            Asked::Permission => answer_from_client(&ctx.session, &request_id, outcome),
            Asked::Question => question_from_client(&ctx.session, &request_id, outcome),
            Asked::Plan => plan_from_client(&ctx.session, &request_id, outcome),
        }
    });
}

/// The option a client selected; `None` when it dismissed the request.
fn selected(outcome: &Value) -> Option<&str> {
    let chosen = outcome.pointer("/outcome/outcome").and_then(Value::as_str) == Some("selected");
    let option = outcome.pointer("/outcome/optionId").and_then(Value::as_str);
    chosen.then(|| option.unwrap_or(""))
}

// The three below come to a request that was open a moment ago. When it was settled meanwhile (the
// time limit, another client), its event has told the client, and the answer changes nothing.

/// The client's answer to a question. One that cannot be used, or an error, counts as declined.
pub(crate) fn question_from_client(
    session: &Session,
    request_id: &str,
    outcome: Result<Value, String>,
) {
    let answered = outcome.and_then(|result| {
        let answer = question_answer(&result).map_err(|error| error.message)?;
        let applied = session.answer_question(request_id, answer);
        applied.map_err(|error| error.message)
    });
    if let Err(why) = answered {
        if !session.open_requests().iter().any(|id| id == request_id) {
            return;
        }
        session.emit(
            kind::WARNING,
            json!({"code": "question_not_answered",
                   "message": format!("the client did not answer a question: {why}")}),
        );
        let declined = QuestionAnswer {
            declined: Some(true),
            ..QuestionAnswer::default()
        };
        if session.answer_question(request_id, declined).is_err() {
            session.cancel_for(request_id);
        }
    }
}

/// The client's answer to a plan. A dismissal or an error cancels the turn, as for a permission.
pub(crate) fn plan_from_client(
    session: &Arc<Session>,
    request_id: &str,
    outcome: Result<Value, String>,
) {
    let answer = outcome
        .ok()
        .and_then(|result| selected(&result).and_then(plan_answer));
    let applied = answer.map(|answer| session.answer_plan(request_id, answer));
    if !matches!(applied, Some(Ok(_))) {
        session.cancel_for(request_id);
    }
}

/// The client's answer to a permission request. A selected option is passed to the session; a
/// dismissal (`cancelled`) or a failed request cancels the turn. An option ish did not offer is
/// logged and rejects the call: the client cannot answer the same request a second time.
pub(crate) fn answer_from_client(
    session: &Session,
    request_id: &str,
    outcome: Result<Value, String>,
) {
    let result = outcome.ok();
    let Some(option) = result.as_ref().and_then(selected) else {
        return session.cancel_for(request_id);
    };
    let Err(error) = session.answer_permission(request_id, option) else {
        return;
    };
    if !session.open_requests().iter().any(|id| id == request_id) {
        return;
    }
    eprintln!(
        "ish acp: permission answer for {request_id} rejected: {}",
        error.message
    );
    let rejected = session.answer_permission(request_id, PermissionOption::REJECT_ONCE);
    if rejected.is_err() {
        session.cancel_for(request_id);
    }
}

/// `mapper` with the names the files of `session` have.
fn named(mapper: Mapper, session: &Session) -> Mapper {
    let (cwd, folders) = session.sandbox_names();
    mapper.with_cwd(cwd.as_deref()).in_sandbox(folders)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::{host_with, ScriptModel, TestFactory};

    /// A client that does not read does not make the queue grow with the session's log: the
    /// events wait in the log and all arrive, in order, once it reads.
    #[tokio::test]
    async fn updates_wait_in_the_log_while_the_client_does_not_read() {
        let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
        let session = host.start_session(Default::default()).await.unwrap();
        let (out, mut lines) = mpsc::unbounded_channel();
        let link = Link::new(out, 1_000);
        let after = session.last_sequence();
        let ctx = SessionCtx::start(
            session.clone(),
            after,
            link.clone(),
            ClientCaps::default(),
            Default::default(),
            None,
        );
        for n in 0..1_000 {
            session
                .set_mode(if n % 2 == 0 { "ask" } else { "auto" })
                .unwrap();
        }
        for _ in 0..10_000 {
            tokio::task::yield_now().await;
        }
        assert!(lines.len() < 20, "{} lines queued", lines.len());
        let mut modes = Vec::new();
        while modes.len() < 1_000 {
            let line = tokio::time::timeout(Duration::from_secs(20), lines.recv())
                .await
                .expect("the pump goes on once there is room")
                .unwrap();
            link.queued.written(line.len());
            let message: Value = serde_json::from_slice(&line).unwrap();
            modes.push(message["params"]["update"]["currentModeId"].clone());
        }
        assert!(modes
            .iter()
            .enumerate()
            .all(|(n, mode)| mode == if n % 2 == 0 { "ask" } else { "auto" }));
        ctx.stop();
    }
}
