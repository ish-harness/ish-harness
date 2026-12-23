//! One pump per session: the single reader of the session's event log on this connection.
//!
//! Per event it decides what the client sees, so a prompt and the between-turn traffic cooperate
//! without sending an event twice or dropping one:
//! * a standard event → `session/update`;
//! * a permission request → the agent-to-client request `session/request_permission`, answered
//!   by a separate task so the pump keeps reading;
//! * an extension event inside a turn → queued, to ride in `_meta.ish.ext` of the next update or
//!   of the prompt response (`data.details.ext` when the turn failed);
//! * an extension event outside a turn → `_ish/session_event` at once;
//! * a turn's end → handed to the `session/prompt` waiting for it (with the queued extensions); with
//!   no prompt waiting, sent as `_ish/session_event`.
//!
//! A `session/load` is served by the pump too ([`Replay`]): it replays the log up to the last
//! event it delivered, the load is answered, and it goes on with the event after that one. Every
//! event therefore reaches the client once and in log order, also when a turn runs during the load.

use super::link::Link;
use crate::session::{EventCursor, Session, SessionHost};
use ish_data_plane::acp::mapping::{prompt_response, Mapper, Outbound};
use ish_data_plane::acp::method;
use ish_data_plane::events::{history_view, kind, UiError};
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

/// A `session/load` for the pump to serve: it sends the history view of the log up to the last
/// event it delivered, then calls `answer` (which queues the load's response, or its error when
/// the log cannot be read), then goes on with the events after it.
pub(crate) struct Replay {
    pub host: SessionHost,
    pub answer: Box<dyn FnOnce(Result<(), UiError>) + Send>,
}

pub(crate) struct SessionCtx {
    pub session: Arc<Session>,
    /// The `session/prompt` waiting for the running turn's end.
    pub waiter: Mutex<Option<oneshot::Sender<PromptResult>>>,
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
        sessions: Arc<Mutex<HashMap<String, Arc<SessionCtx>>>>,
        first: Option<Replay>,
    ) -> Arc<Self> {
        let (replays, queued) = mpsc::unbounded_channel();
        let ctx = Arc::new(Self {
            session: session.clone(),
            waiter: Mutex::new(None),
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
    let mut mapper = Mapper::live().with_cwd(ctx.session.cwd().as_deref());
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
                mapper.map(&event);
            }
            kind::TURN_END => {
                in_turn = false;
                let ext = mapper.take_pending();
                let waiter = ctx.waiter.lock().take();
                match waiter {
                    Some(tx) => {
                        let _ = tx.send(prompt_response(&event, ext));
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

/// Serve one load: replay the history view of the events up to `delivered`, answer, and leave
/// `mapper` ready for the event after `delivered`. A permission request in the replay is shown as
/// its tool call's update and never asked again.
async fn serve_replay(
    ctx: &Arc<SessionCtx>,
    link: &Link,
    replay: Replay,
    delivered: u64,
    mapper: &mut Mapper,
    in_turn: &mut bool,
) {
    let stored = match replay.host.stored_events(ctx.session.id(), 0) {
        Ok(stored) => stored,
        Err(error) => {
            (replay.answer)(Err(error));
            return;
        }
    };
    let seen: Vec<_> = stored
        .into_iter()
        .filter(|event| event.sequence <= delivered)
        .collect();
    let events = history_view(&seen);
    // relative paths of earlier turns are resolved against the folder the session works in now,
    // which a load may have changed
    // extension events the live mapper still held are part of the replay
    let mut replayed = Mapper::replay(&events).with_cwd(ctx.session.cwd().as_deref());
    *in_turn = false;
    for event in &events {
        match event.kind.as_str() {
            kind::TURN_START => *in_turn = true,
            kind::TURN_END => *in_turn = false,
            _ => {}
        }
        room(ctx, link).await;
        for outbound in replayed.map(event) {
            match outbound {
                Outbound::Update(params) => link.notify(method::SESSION_UPDATE, params),
                Outbound::Extension(params) => link.notify(method::ISH_SESSION_EVENT, params),
                Outbound::Permission { .. } => {}
            }
        }
    }
    (replay.answer)(Ok(()));
    *mapper = replayed.follow();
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
            let session = ctx.session.clone();
            let link = link.clone();
            tokio::spawn(async move { ask_client(session, link, request_id, params).await });
        }
    }
}

/// Send `session/request_permission` and apply the client's answer to the session.
async fn ask_client(session: Arc<Session>, link: Link, request_id: String, params: Value) {
    let outcome = link
        .request(method::SESSION_REQUEST_PERMISSION, params)
        .await;
    answer_from_client(&session, &request_id, outcome.map_err(|e| e.message));
}

/// The client's answer to a permission request. A selected option is passed to the session; a
/// dismissal (`cancelled`) or a failed request cancels the turn. An option ish did not offer is
/// logged and rejects the call: the client cannot answer the same request a second time.
pub(crate) fn answer_from_client(
    session: &Session,
    request_id: &str,
    outcome: Result<Value, String>,
) {
    let pending = session
        .pending_permissions()
        .iter()
        .any(|id| id == request_id);
    if !pending {
        // already resolved (a cancel withdrew it): nothing to apply
        return;
    }
    let result = match outcome {
        Ok(result) => result,
        Err(_) => {
            session.cancel();
            return;
        }
    };
    match result.pointer("/outcome/outcome").and_then(Value::as_str) {
        Some("selected") => {
            let option = result
                .pointer("/outcome/optionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Err(error) = session.answer_permission(request_id, option) {
                eprintln!(
                    "ish acp: permission answer for {request_id} rejected: {}",
                    error.message
                );
                if session
                    .answer_permission(request_id, "reject_once")
                    .is_err()
                {
                    // withdrawn meanwhile (a cancel): nothing is left waiting
                    session.cancel();
                }
            }
        }
        _ => session.cancel(),
    }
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
