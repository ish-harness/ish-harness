//! Cancellation subscriptions for host bindings. Callbacks are owned by the host
//! or by this registry when the host is Rust.

use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

/// A cancellation token's ordered subscriptions.
pub struct HostListeners<T> {
    token: u64,
    state: Mutex<Subscriptions<T>>,
}

struct Subscriptions<T> {
    next: u64,
    fired: bool,
    entries: BTreeMap<u64, T>,
}

impl<T> HostListeners<T> {
    pub fn new(token: u64) -> Self {
        Self {
            token,
            state: Mutex::new(Subscriptions {
                next: 1,
                fired: false,
                entries: BTreeMap::new(),
            }),
        }
    }

    /// Returns the subscription id, or the callback when it must run immediately.
    pub fn subscribe(&self, callback: T) -> Result<u64, T> {
        let mut state = self.state.lock();
        if state.fired || super::c_api::ish_ffi_cancellation_token_is_cancelled_id(self.token) != 0
        {
            return Err(callback);
        }
        let id = state.next;
        state.next += 1;
        state.entries.insert(id, callback);
        Ok(id)
    }

    pub fn remove(&self, id: u64) {
        self.state.lock().entries.remove(&id);
    }

    /// Cancels the token and takes the callbacks, in subscription order.
    pub fn cancel(&self) -> Vec<T> {
        super::c_api::ish_ffi_cancellation_token_cancel_id(self.token);
        let mut state = self.state.lock();
        state.fired = true;
        std::mem::take(&mut state.entries).into_values().collect()
    }

    /// Discards subscriptions when a request finishes without cancellation.
    pub fn retire(&self) {
        self.state.lock().entries.clear();
    }

    /// Waits for a cancellation delivered through this registry.
    pub fn wait(&self, limit: Duration) -> bool {
        let Ok(token) = super::c_api::token_by_id(self.token) else {
            return false;
        };
        let token = token.token.clone();
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        super::shared_ffi_runtime().spawn(async move {
            let cancelled = tokio::time::timeout(limit, token.cancelled()).await.is_ok();
            let _ = send.send(cancelled);
        });
        receive.recv().unwrap_or(false)
    }
}

/// A numeric binding for hosts whose callbacks cannot cross the ABI.
pub(super) fn listener_command(command: Value) -> Result<Value, String> {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, OnceLock};

    static CELLS: OnceLock<Mutex<HashMap<u64, Arc<HostListeners<()>>>>> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let cells = CELLS.get_or_init(Default::default);
    let action = command["action"].as_str().ok_or("missing action")?;
    if action == "new" {
        let token = command["token"].as_u64().ok_or("missing token")?;
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        cells.lock().insert(id, Arc::new(HostListeners::new(token)));
        return Ok(json!({"id": id}));
    }
    let id = command["id"].as_u64().ok_or("missing listener cell")?;
    let cell = if action == "dispose" {
        cells.lock().remove(&id)
    } else {
        cells.lock().get(&id).cloned()
    };
    // A cancellation notice can arrive after the request has retired its listeners.
    let cell = match cell {
        Some(cell) => cell,
        None if action == "cancel" => return Ok(json!({"subscriptions": []})),
        None => return Err("unknown listener cell".into()),
    };
    match action {
        "add" => Ok(json!({"subscription": cell.subscribe(()).ok()})),
        "remove" => {
            cell.remove(
                command["subscription"]
                    .as_u64()
                    .ok_or("missing subscription")?,
            );
            Ok(Value::Null)
        }
        "cancel" => {
            // The host keeps the callable for each subscription id.
            let ids = cell.take_ids();
            Ok(json!({"subscriptions": ids}))
        }
        "wait" => {
            let milliseconds = command["milliseconds"]
                .as_u64()
                .ok_or("missing wait duration")?;
            Ok(Value::Bool(cell.wait(Duration::from_millis(milliseconds))))
        }
        "retire" | "dispose" => {
            cell.retire();
            Ok(Value::Null)
        }
        _ => Err("unknown listener action".into()),
    }
}

impl HostListeners<()> {
    fn take_ids(&self) -> Vec<u64> {
        super::c_api::ish_ffi_cancellation_token_cancel_id(self.token);
        let mut state = self.state.lock();
        state.fired = true;
        std::mem::take(&mut state.entries).into_keys().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{listener_command, HostListeners};
    use crate::ffi::c_api::{
        ish_ffi_cancellation_token_create, ish_ffi_cancellation_token_release,
    };

    #[test]
    fn cancellation_after_disposal_has_no_callbacks() {
        let token = ish_ffi_cancellation_token_create();
        let cell = listener_command(serde_json::json!({"action": "new", "token": token})).unwrap()
            ["id"]
            .as_u64()
            .unwrap();
        listener_command(serde_json::json!({"action": "add", "id": cell})).unwrap();
        listener_command(serde_json::json!({"action": "dispose", "id": cell})).unwrap();
        assert_eq!(
            listener_command(serde_json::json!({"action": "cancel", "id": cell})).unwrap(),
            serde_json::json!({"subscriptions": []})
        );
        assert!(listener_command(serde_json::json!({"action": "add", "id": cell})).is_err());
        ish_ffi_cancellation_token_release(token);
    }

    #[test]
    fn cancellation_takes_callbacks_once_and_retirement_drops_them() {
        let token = ish_ffi_cancellation_token_create();
        let listeners = HostListeners::new(token);
        let removed = listeners.subscribe(1).unwrap();
        listeners.subscribe(2).unwrap();
        listeners.remove(removed);
        assert_eq!(listeners.cancel(), vec![2]);
        assert_eq!(listeners.subscribe(3), Err(3));
        assert!(listeners.cancel().is_empty());
        ish_ffi_cancellation_token_release(token);
    }
    #[test]
    fn wait_observes_parent_cancellation() {
        use crate::ffi::c_api::cancellation_child;
        use std::time::Duration;
        let parent = ish_ffi_cancellation_token_create();
        let child = cancellation_child(parent).unwrap();
        let listeners = HostListeners::<()>::new(child);
        let cancel = std::thread::spawn(move || {
            crate::ffi::c_api::ish_ffi_cancellation_token_cancel_id(parent);
        });
        assert!(listeners.wait(Duration::from_secs(5)));
        cancel.join().unwrap();
        ish_ffi_cancellation_token_release(child);
        ish_ffi_cancellation_token_release(parent);
    }
}
