//! The write side of an ACP connection and the registry of requests ish sent to the client.
//!
//! Every message ish sends goes through one channel to one writer task, so lines never
//! interleave. Requests to the client (`session/request_permission`, `fs/*`, `terminal/*`) get a
//! monotonically increasing integer id; the read loop routes the client's responses back by id
//! with [`Link::resolve`], so a request never blocks the read loop.

use ish_data_plane::acp::jsonrpc::{self, RpcError};
use ish_data_plane::acp::method;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Notify};

type Waiting = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// The bytes a client has not read yet past which the server stops producing updates (see
/// [`Link::room`]).
pub const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;

/// The lines queued for the writer: how many bytes wait, and a signal when some are written.
#[derive(Default)]
pub(crate) struct Queued {
    bytes: AtomicUsize,
    written: Notify,
}

impl Queued {
    /// The writer wrote `bytes` of the queue.
    pub(crate) fn written(&self, bytes: usize) {
        self.bytes.fetch_sub(bytes, Ordering::SeqCst);
        self.written.notify_waiters();
    }
}

/// Sends messages to the client and tracks the requests waiting for its answer.
#[derive(Clone)]
pub struct Link {
    out: mpsc::UnboundedSender<Vec<u8>>,
    pub(crate) queued: Arc<Queued>,
    limit: usize,
    next_id: Arc<AtomicI64>,
    waiting: Waiting,
}

/// Removes a waiting request when its future is dropped before the answer arrived.
struct WaitGuard {
    waiting: Waiting,
    id: i64,
}

/// A request the client was sent and has not answered yet.
pub(crate) struct Sent {
    guard: WaitGuard,
    answer: oneshot::Receiver<Result<Value, RpcError>>,
}

impl Sent {
    pub(crate) fn id(&self) -> i64 {
        self.guard.id
    }

    pub(crate) async fn answer(self) -> Result<Value, RpcError> {
        self.reply()
            .await
            .unwrap_or_else(|| Err(connection_closed()))
    }

    /// What the client answered; `None` when it did not: the connection ended, or the request was
    /// taken back.
    pub(crate) async fn reply(self) -> Option<Result<Value, RpcError>> {
        self.answer.await.ok()
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        self.waiting.lock().remove(&self.id);
    }
}

impl Link {
    /// A link whose lines (each a message and its line end) go to `out`; `limit`: see
    /// [`Link::room`].
    pub fn new(out: mpsc::UnboundedSender<Vec<u8>>, limit: usize) -> Self {
        Self {
            out,
            queued: Arc::default(),
            limit,
            next_id: Arc::new(AtomicI64::new(1)),
            waiting: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Queue one message for the writer. Returns `false` when the connection is gone.
    pub fn send(&self, message: Value) -> bool {
        let mut line = serde_json::to_vec(&message).unwrap_or_default();
        line.push(b'\n');
        self.queued.bytes.fetch_add(line.len(), Ordering::SeqCst);
        self.out.send(line).is_ok()
    }

    /// [`Self::room`], given up (`false`) when nothing at all is written for `stall`.
    pub(crate) async fn room_unless_stalled(&self, times: usize, stall: Duration) -> bool {
        loop {
            let written = self.queued.written.notified();
            tokio::pin!(written);
            written.as_mut().enable();
            if self.queued.bytes.load(Ordering::SeqCst) <= self.limit.saturating_mul(times) {
                return true;
            }
            tokio::select! {
                _ = written => {}
                _ = self.out.closed() => return true,
                _ = tokio::time::sleep(stall) => return false,
            }
        }
    }

    /// The result of `writer`, or `None` when it wrote nothing at all for `stall`.
    pub(crate) async fn finish_unless_stalled<T>(
        &self,
        writer: &mut tokio::task::JoinHandle<T>,
        stall: Duration,
    ) -> Option<Result<T, tokio::task::JoinError>> {
        loop {
            let written = self.queued.written.notified();
            tokio::pin!(written);
            written.as_mut().enable();
            tokio::select! {
                ended = &mut *writer => return Some(ended),
                _ = written => {}
                _ = tokio::time::sleep(stall) => return None,
            }
        }
    }

    /// Wait until at most `times` the limit of bytes wait to be written (or the writer is gone).
    /// Whoever produces messages from something it can read later waits here, so a client that
    /// stops reading does not make the queue grow.
    pub(crate) async fn room(&self, times: usize) {
        loop {
            let written = self.queued.written.notified();
            tokio::pin!(written);
            written.as_mut().enable();
            if self.queued.bytes.load(Ordering::SeqCst) <= self.limit.saturating_mul(times) {
                return;
            }
            tokio::select! {
                _ = written => {}
                _ = self.out.closed() => return,
            }
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.send(jsonrpc::notification(method, params));
    }

    pub fn respond(&self, id: &Value, result: Value) {
        self.send(jsonrpc::result(id, result));
    }

    pub fn respond_error(&self, id: &Value, error: &RpcError) {
        self.send(jsonrpc::error(id, error));
    }

    /// Send a request to the client and wait for its response.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.start_request(method, params)?.answer().await
    }

    /// Send a request to the client; the answer is waited for separately.
    pub(crate) fn start_request(&self, method: &str, params: Value) -> Result<Sent, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, answer) = oneshot::channel();
        self.waiting.lock().insert(id, tx);
        let guard = WaitGuard {
            waiting: self.waiting.clone(),
            id,
        };
        if !self.send(jsonrpc::request(&Value::from(id), method, params)) {
            return Err(connection_closed());
        }
        Ok(Sent { guard, answer })
    }

    /// Take back a request the client has not answered: it is told, and a later answer is dropped.
    pub(crate) fn withdraw(&self, id: i64) {
        if self.waiting.lock().remove(&id).is_some() {
            self.notify(method::CANCEL_REQUEST, json!({ "requestId": id }));
        }
    }

    /// Send a request whose answer nobody waits for (it is dropped when it comes).
    pub(crate) fn request_unanswered(&self, method: &str, params: Value) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.send(jsonrpc::request(&Value::from(id), method, params));
    }

    /// Route the client's response to the request waiting for it. An answer nobody waits for
    /// (a request that was abandoned) is dropped.
    pub fn resolve(&self, id: &Value, outcome: Result<Value, RpcError>) {
        let Some(id) = id.as_i64() else { return };
        if let Some(tx) = self.waiting.lock().remove(&id) {
            let _ = tx.send(outcome);
        }
    }

    /// Fail every request still waiting (the connection ended).
    pub fn fail_all(&self) {
        self.waiting.lock().clear();
    }
}

fn connection_closed() -> RpcError {
    RpcError::new(jsonrpc::INTERNAL_ERROR, "the ACP connection closed")
}
