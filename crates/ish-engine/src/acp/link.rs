//! The write side of an ACP connection and the registry of requests ish sent to the client.
//!
//! Every message ish sends goes through one channel to one writer task, so lines never
//! interleave. Requests to the client (`session/request_permission`, `fs/*`, `terminal/*`) get a
//! monotonically increasing integer id; the read loop routes the client's responses back by id
//! with [`Link::resolve`], so a request never blocks the read loop.

use ish_data_plane::acp::jsonrpc::{self, RpcError};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

type Waiting = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// Sends messages to the client and tracks the requests waiting for its answer.
#[derive(Clone)]
pub struct Link {
    out: mpsc::UnboundedSender<Value>,
    next_id: Arc<AtomicI64>,
    waiting: Waiting,
}

/// Removes a waiting request when its future is dropped before the answer arrived.
struct WaitGuard {
    waiting: Waiting,
    id: i64,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        self.waiting.lock().remove(&self.id);
    }
}

impl Link {
    pub fn new(out: mpsc::UnboundedSender<Value>) -> Self {
        Self {
            out,
            next_id: Arc::new(AtomicI64::new(1)),
            waiting: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Queue one message for the writer. Returns `false` when the connection is gone.
    pub fn send(&self, message: Value) -> bool {
        self.out.send(message).is_ok()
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
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().insert(id, tx);
        let _guard = WaitGuard {
            waiting: self.waiting.clone(),
            id,
        };
        if !self.send(jsonrpc::request(&Value::from(id), method, params)) {
            return Err(connection_closed());
        }
        rx.await.unwrap_or_else(|_| Err(connection_closed()))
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
        let drained: Vec<_> = self.waiting.lock().drain().collect();
        for (_, tx) in drained {
            let _ = tx.send(Err(connection_closed()));
        }
    }
}

fn connection_closed() -> RpcError {
    RpcError::new(jsonrpc::INTERNAL_ERROR, "the ACP connection closed")
}
