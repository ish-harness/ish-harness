//! One pump per session: the single reader of the session's event log on this connection.
//!
//! Per event it decides what the client sees, so a prompt and the between-turn traffic cooperate
//! without sending an event twice or dropping one:
//! * a standard event → `session/update`;
//! * a permission request → the agent-to-client request `session/request_permission`, answered
//!   by a separate task so the pump keeps reading;
//! * an extension event inside a turn → queued, to ride in `_meta.ish.ext` of the next update or
//!   of the prompt response;
//! * an extension event outside a turn → `_ish/session_event` at once;
//! * a turn's end → handed to the `session/prompt` waiting for it (with the queued extensions); with
//!   no prompt waiting, sent as `_ish/session_event`.

use super::link::Link;
use crate::session::{EventCursor, Session};
use ish_data_plane::acp::mapping::{prompt_response, Mapper, Outbound};
use ish_data_plane::acp::method;
use ish_data_plane::events::{kind, UiError};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub(crate) type PromptResult = Result<Value, UiError>;

pub(crate) struct SessionCtx {
    pub session: Arc<Session>,
    /// The `session/prompt` waiting for the running turn's end.
    pub waiter: Mutex<Option<oneshot::Sender<PromptResult>>>,
    pump: Mutex<Option<JoinHandle<()>>>,
}

impl SessionCtx {
    /// Start the pump from the event after `after`.
    pub fn start(
        session: Arc<Session>,
        after: u64,
        link: Link,
        sessions: Arc<Mutex<HashMap<String, Arc<SessionCtx>>>>,
    ) -> Arc<Self> {
        let ctx = Arc::new(Self {
            session: session.clone(),
            waiter: Mutex::new(None),
            pump: Mutex::new(None),
        });
        let cursor = session.events(Some(after));
        let task = tokio::spawn(run(ctx.clone(), cursor, link, sessions));
        *ctx.pump.lock() = Some(task);
        ctx
    }

    pub fn stop(&self) {
        if let Some(task) = self.pump.lock().take() {
            task.abort();
        }
        self.waiter.lock().take();
    }
}

async fn run(
    ctx: Arc<SessionCtx>,
    mut cursor: EventCursor,
    link: Link,
    sessions: Arc<Mutex<HashMap<String, Arc<SessionCtx>>>>,
) {
    let session_id = ctx.session.id().to_string();
    let mut mapper = Mapper::live();
    let mut in_turn = false;
    while let Some(event) = cursor.next().await {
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
    let mut map = sessions.lock();
    if map
        .get(&session_id)
        .is_some_and(|current| Arc::ptr_eq(current, &ctx))
    {
        map.remove(&session_id);
    }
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
/// dismissal (`cancelled`) or a failed request cancels the turn; an option the session rejects is
/// logged and the request stays pending (the client can still answer another way).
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
            }
        }
        _ => session.cancel(),
    }
}
