//! Ownership and close state for a host binding's handle.

use parking_lot::Mutex;
use serde_json::Value;

/// The subject of a handle that has been closed.
#[derive(Debug, Clone, Copy)]
pub struct HostHandleClosed {
    pub subject: &'static str,
    pub label: Option<&'static str>,
}

struct Open {
    id: String,
    response: Value,
}

/// The state of one host-owned handle. Closing takes ownership before invoking
/// the callback, so a callback may safely use the same handle.
pub struct HostHandle {
    closed: HostHandleClosed,
    unset: bool,
    open: Mutex<Option<Open>>,
    answer: Mutex<Value>,
}

impl HostHandle {
    /// A handle member that has not been set.
    pub fn unset() -> Self {
        Self::new(None, "handle", None, true)
    }

    /// A handle and the response of its creator.
    pub fn open(id: String, response: Value, label: &'static str) -> Self {
        Self::new(Some(Open { id, response }), "handle", Some(label), false)
    }

    /// A handle whose closed error is named by its subject.
    pub fn of_subject(id: String, subject: &'static str) -> Self {
        Self::new(
            Some(Open {
                id,
                response: Value::Null,
            }),
            subject,
            None,
            false,
        )
    }

    fn new(
        open: Option<Open>,
        subject: &'static str,
        label: Option<&'static str>,
        unset: bool,
    ) -> Self {
        Self {
            closed: HostHandleClosed { subject, label },
            unset,
            open: Mutex::new(open),
            answer: Mutex::new(Value::Null),
        }
    }

    pub fn is_unset(&self) -> bool {
        self.unset
    }

    /// The id and creator response, or the subject of the closed handle.
    pub fn read(&self) -> Result<(String, Value), HostHandleClosed> {
        self.open
            .lock()
            .as_ref()
            .map(|open| (open.id.clone(), open.response.clone()))
            .ok_or(self.closed)
    }

    pub fn open_id(&self) -> Option<String> {
        self.open.lock().as_ref().map(|open| open.id.clone())
    }

    /// The answer of the first close, or null before it completes.
    pub fn close_answer(&self) -> Value {
        self.answer.lock().clone()
    }

    /// Record the answer returned by a host-driven close.
    pub fn answered(&self, answer: Value) {
        *self.answer.lock() = answer;
    }

    /// Close once. The callback is made without holding a state lock.
    pub fn close<E>(&self, close: impl FnOnce(&str) -> Result<Value, E>) -> Result<(), E> {
        let open = self.open.lock().take();
        if let Some(open) = open {
            let answer = close(&open.id)?;
            self.answered(answer);
        }
        Ok(())
    }

    /// Release an owned handle that was not closed.
    pub fn release(&self, release: impl FnOnce(&str)) {
        let open = self.open.lock().take();
        if let Some(open) = open {
            release(&open.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::HostHandle;
    use serde_json::json;

    #[test]
    fn close_is_reentrant_and_remembers_the_first_answer() {
        let handle = HostHandle::open("h".into(), json!({"created": 1}), "Example");
        assert_eq!(handle.read().unwrap().1, json!({"created": 1}));
        handle
            .close::<()>(|id| {
                assert_eq!(id, "h");
                assert!(handle.read().is_err());
                Ok(json!({"closed": true}))
            })
            .unwrap();
        handle.close::<()>(|_| panic!("closed twice")).unwrap();
        handle.release(|_| panic!("released after close"));
        assert_eq!(handle.close_answer(), json!({"closed": true}));
    }

    #[test]
    fn release_only_once_and_unset_has_no_handle() {
        let handle = HostHandle::of_subject("s".into(), "stream");
        handle.release(|id| assert_eq!(id, "s"));
        handle.release(|_| panic!("released twice"));
        assert_eq!(handle.read().unwrap_err().subject, "stream");
        assert!(HostHandle::unset().is_unset());
    }
}

/// Handles for bindings that cannot hold a Rust object directly. A binding owns
/// the numeric cell until its finalizer releases it, even after close.
pub(super) fn host_handle_command(command: Value) -> Result<Value, String> {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, OnceLock};

    struct Foreign {
        handle: HostHandle,
        owned: bool,
    }
    static CELLS: OnceLock<Mutex<HashMap<u64, Arc<Foreign>>>> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let cells = CELLS.get_or_init(Default::default);
    let action = command["action"].as_str().ok_or("missing action")?;
    if action == "new" {
        let response = command.get("response").cloned().unwrap_or(Value::Null);
        let handle = command["handle"]
            .as_str()
            .map(|id| {
                HostHandle::new(
                    Some(Open {
                        id: id.to_owned(),
                        response,
                    }),
                    "handle",
                    None,
                    false,
                )
            })
            .unwrap_or_else(HostHandle::unset);
        let owned = command["owned"].as_bool().ok_or("missing ownership")?;
        let cell = Foreign { handle, owned };
        let key = NEXT.fetch_add(1, Ordering::Relaxed);
        cells.lock().insert(key, Arc::new(cell));
        return Ok(serde_json::json!({"id": key}));
    }
    let key = command["id"].as_u64().ok_or("missing cell id")?;
    let cell = if matches!(action, "dispose" | "dispose_native") {
        cells.lock().remove(&key)
    } else {
        cells.lock().get(&key).cloned()
    }
    .ok_or("unknown handle cell")?;
    match action {
        "adopt" => {
            let id = command["handle"]
                .as_str()
                .ok_or("missing handle")?
                .to_owned();
            *cell.handle.open.lock() = Some(Open {
                id,
                response: Value::Null,
            });
            Ok(Value::Null)
        }
        "read" => Ok(serde_json::json!({"handle": cell.handle.open_id()})),
        "closed" => Ok(Value::Bool(cell.handle.open_id().is_none())),
        "member" | "close_member" => {
            let field = command["field"].as_str().ok_or("missing field")?;
            let response = if action == "member" {
                cell.handle
                    .read()
                    .map(|(_, response)| response)
                    .unwrap_or(Value::Null)
            } else {
                cell.handle.close_answer()
            };
            Ok(response
                .get(field)
                .filter(|value| !value.is_null())
                .cloned()
                .or_else(|| command.get("fallback").cloned())
                .unwrap_or(Value::Null))
        }
        "close" | "dispose" => {
            let mut handle = None;
            cell.handle.release(|id| {
                if cell.owned && !id.is_empty() {
                    handle = Some(id.to_owned());
                }
            });
            Ok(serde_json::json!({"handle": handle}))
        }
        "close_native" | "dispose_native" => {
            let mut handle = None;
            cell.handle.release(|id| {
                if cell.owned && !id.is_empty() {
                    handle = Some(id.to_owned());
                }
            });
            let Some(handle) = handle else {
                return Ok(serde_json::json!({"ok": true, "data": null})
                    .to_string()
                    .into());
            };
            let operation = if action == "close_native" {
                "handle.close"
            } else {
                "handle.release"
            };
            let answer = super::ish_invoke_json(
                operation,
                &serde_json::json!({"handle": handle}).to_string(),
            );
            if action == "close_native" {
                if let Ok(envelope) = serde_json::from_str::<Value>(&answer) {
                    if envelope["ok"] == true {
                        cell.handle.answered(envelope["data"].clone());
                    }
                }
                Ok(Value::String(answer))
            } else {
                Ok(Value::Null)
            }
        }
        "dispose_close" => {
            let _ = cell.handle.close::<()>(|id| {
                if !cell.owned || id.is_empty() {
                    return Ok(Value::Null);
                }
                let answer = super::ish_invoke_json(
                    "handle.close",
                    &serde_json::json!({"handle": id}).to_string(),
                );
                let envelope: Value = serde_json::from_str(&answer).map_err(|_| ())?;
                Ok(envelope.get("data").cloned().unwrap_or(Value::Null))
            });
            Ok(Value::Null)
        }
        "answered" => {
            cell.handle
                .answered(command.get("answer").cloned().unwrap_or(Value::Null));
            Ok(Value::Null)
        }
        "answer" => Ok(cell.handle.close_answer()),
        _ => Err("unknown handle cell action".into()),
    }
}

#[cfg(test)]
mod command_tests {
    use super::host_handle_command as command;
    use serde_json::json;

    #[test]
    fn native_close_releases_the_cell_once() {
        let key = command(json!({"action":"new","handle":"missing-handle","owned":true})).unwrap()
            ["id"]
            .clone();
        let close = || command(json!({"action":"close_native","id":key})).unwrap();
        let first: serde_json::Value = serde_json::from_str(close().as_str().unwrap()).unwrap();
        assert_eq!(first["ok"], true);
        assert_eq!(
            command(json!({"action":"answer","id":key})).unwrap(),
            first["data"]
        );
        let repeated: serde_json::Value = serde_json::from_str(close().as_str().unwrap()).unwrap();
        assert_eq!(repeated, json!({"ok":true,"data":null}));
        command(json!({"action":"dispose_native","id":key})).unwrap();
        assert!(command(json!({"action":"read","id":key})).is_err());
    }

    #[test]
    fn foreign_members_follow_creator_and_close_answers() {
        let key = command(json!({"action":"new","handle":"h","owned":true,
            "response":{"value":7,"empty":null}}))
        .unwrap()["id"]
            .clone();
        let member = |action: &str, field: &str| {
            command(json!({
                "action":action,"id":key,"field":field,"fallback":3
            }))
            .unwrap()
        };
        assert_eq!(member("member", "value"), 7);
        assert_eq!(member("member", "empty"), 3);
        assert_eq!(member("member", "missing"), 3);
        command(json!({"action":"close","id":key})).unwrap();
        command(json!({"action":"answered","id":key,"answer":{"warnings":[1]}})).unwrap();
        assert_eq!(member("close_member", "warnings"), json!([1]));
        command(json!({"action":"dispose","id":key})).unwrap();
    }

    #[test]
    fn foreign_handles_close_once_and_dispose() {
        let key = command(json!({"action":"new","handle":"h","owned":true})).unwrap()["id"].clone();
        let call = |action| command(json!({"action":action,"id":key})).unwrap();
        assert_eq!(call("read")["handle"], "h");
        assert_eq!(call("close")["handle"], "h");
        assert!(call("close")["handle"].is_null());
        command(json!({"action":"answered","id":key,"answer":{"ok":true}})).unwrap();
        assert_eq!(call("answer"), json!({"ok":true}));
        assert!(call("dispose")["handle"].is_null());
        assert!(command(json!({"action":"read","id":key})).is_err());

        let borrowed =
            command(json!({"action":"new","handle":"b","owned":false})).unwrap()["id"].clone();
        assert!(command(json!({"action":"dispose","id":borrowed})).unwrap()["handle"].is_null());
    }
}
