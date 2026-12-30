//! Ownership and close state for a host binding's handle.

use parking_lot::Mutex;
use serde_json::Value;

/// The subject of a handle that has been closed.
#[derive(Debug, Clone, Copy)]
struct HostHandleClosed {
    subject: &'static str,
    label: Option<&'static str>,
}

struct Open {
    id: String,
    response: Value,
}

impl HostHandleClosed {
    fn refusal(self) -> String {
        let refused = super::host_argument_checks::require_state(&serde_json::json!(
            {"subject": self.subject, "state": "closed", "name": self.label}
        ));
        super::error_envelope(refused.expect_err("a closed handle is refused")).to_string()
    }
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

    /// The id and creator response, or the failure envelope of a use of the closed handle (`HostRequire`'s).
    pub fn read(&self) -> Result<(String, Value), String> {
        self.open
            .lock()
            .as_ref()
            .map(|open| (open.id.clone(), open.response.clone()))
            .ok_or_else(|| self.closed.refusal())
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
    fn a_closed_handle_is_read_as_the_failure_host_require_answers() {
        let handle = HostHandle::open("h".into(), json!(null), "Example");
        handle.release(|_| {});
        let refused: serde_json::Value = serde_json::from_str(&handle.read().unwrap_err()).unwrap();
        let required = super::super::host_argument_checks::require_answer(
            &json!({"subject": "handle", "state": "closed", "name": "Example"}),
        )
        .unwrap();
        assert_eq!(refused, required["failure"]);
        assert_eq!(refused["code"], "handle_closed");
        assert_eq!(refused["error"], "Example is closed");
    }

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
    fn a_native_release_answers_an_envelope_and_a_closed_cell_needs_none() {
        let run = |command: serde_json::Value| super::host_handle_command(command).unwrap();
        let cell = run(json!({"action": "new", "handle": "", "owned": true}))["id"].clone();
        assert_eq!(
            run(json!({"action": "finalize", "id": cell})),
            json!({"release": false})
        );
        assert!(super::host_handle_command(json!({"action": "read", "id": cell})).is_err());
        let cell = run(json!({"action": "new", "handle": "h-1", "owned": true}))["id"].clone();
        assert_eq!(
            run(json!({"action": "finalize", "id": cell})),
            json!({"release": true})
        );
        assert!(run(json!({"action": "close", "id": cell}))["handle"] == "h-1");
        assert_eq!(
            run(json!({"action": "dispose_native", "id": cell})),
            json!(super::closed_envelope())
        );
        assert_eq!(
            run(json!({"action": "dispose_native", "id": 0})),
            json!(super::closed_envelope())
        );
    }

    #[test]
    fn a_member_asked_for_with_a_subject_is_refused_on_a_closed_handle() {
        let run = |command| super::host_handle_command(command);
        let new =
            json!({"action": "new", "handle": "h-2", "owned": true, "response": {"path": "p"}});
        let cell = run(new).unwrap()["id"].clone();
        let member = json!({"action": "member", "id": cell, "field": "path", "subject": "handle", "name": "Memory"});
        assert_eq!(run(member.clone()).unwrap(), json!("p"));
        run(json!({"action": "close", "id": cell})).unwrap();
        assert!(run(member).is_err());
    }

    #[test]
    fn release_only_once_and_unset_has_no_handle() {
        let handle = HostHandle::of_subject("s".into(), "stream");
        handle.release(|id| assert_eq!(id, "s"));
        handle.release(|_| panic!("released twice"));
        let refused: serde_json::Value = serde_json::from_str(&handle.read().unwrap_err()).unwrap();
        assert_eq!(refused["code"], "stream_closed");
        assert!(HostHandle::unset().is_unset());
    }
}

struct Foreign {
    handle: HostHandle,
    owned: bool,
    /// A host cancelled the loop over this cell's stream while it was running.
    cancelled: std::sync::atomic::AtomicBool,
}

fn cells() -> &'static Mutex<std::collections::HashMap<u64, std::sync::Arc<Foreign>>> {
    static CELLS: std::sync::OnceLock<
        Mutex<std::collections::HashMap<u64, std::sync::Arc<Foreign>>>,
    > = std::sync::OnceLock::new();
    CELLS.get_or_init(Default::default)
}

/// The refusal every later use of a cancelled loop's stream answers.
pub(super) fn cancelled_iteration() -> String {
    super::coded_error("stream_cancelled", "the loop over the stream was cancelled")
}

/// Whether a host cancelled the loop over the stream that `cell` holds.
pub(super) fn iteration_cancelled(cell: u64) -> bool {
    cells()
        .lock()
        .get(&cell)
        .is_some_and(|cell| cell.cancelled.load(std::sync::atomic::Ordering::SeqCst))
}

/// Marks `cell` as `cancel_iteration` of a live stream does, for a test with no stream.
#[cfg(test)]
pub(super) fn cancel_for_test(cell: u64) {
    cells().lock()[&cell]
        .cancelled
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Handles for bindings that cannot hold a Rust object directly. A binding owns
/// the numeric cell until its finalizer releases it, even after close.
pub(super) fn host_handle_command(command: Value) -> Result<Value, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    static NEXT: AtomicU64 = AtomicU64::new(1);
    let cells = cells();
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
        let cell = Foreign {
            handle,
            owned,
            cancelled: Default::default(),
        };
        let key = NEXT.fetch_add(1, Ordering::Relaxed);
        cells.lock().insert(key, Arc::new(cell));
        return Ok(serde_json::json!({"id": key}));
    }
    let key = command["id"].as_u64().ok_or("missing cell id")?;
    // Key 0 is a handle member nobody has set: a host's zero value holds no cell.
    if key == 0 {
        return unset_cell(action, &command);
    }
    let cell = if matches!(action, "dispose" | "dispose_native") {
        cells.lock().remove(&key)
    } else {
        cells.lock().get(&key).cloned()
    }
    .ok_or("unknown handle cell")?;
    match action {
        // A collected object's handle: with nothing left to release the cell goes here; otherwise the host makes
        // `dispose_native` as it makes a blocking command, since releasing may call it back.
        "finalize" => {
            let release = cell.owned && cell.handle.open_id().is_some_and(|id| !id.is_empty());
            if !release {
                cells.lock().remove(&key);
            }
            Ok(serde_json::json!({"release": release}))
        }
        // The host cancelled its loop over this stream: Rust stops the subscription, answers whether that closes
        // the stream, and refuses the loop's later pulls and uses as cancelled, whether the close has run or not.
        "cancel_iteration" => {
            let close = cell
                .handle
                .open_id()
                .is_some_and(|id| super::foreign_stream::cancel(&id));
            if close {
                cell.cancelled
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(serde_json::json!({"close": close}))
        }
        // A loop over this stream was left: one that has not stopped is closed. A close that fails has no caller.
        "leave" => {
            let closed = cell
                .handle
                .open_id()
                .is_some_and(|id| super::foreign_stream::unstopped(&id));
            if closed {
                if let Err(failed) = super::foreign_stream::close_cell(key) {
                    super::c_api::unheard(&failed.to_string());
                }
            }
            let answer = super::success_envelope(serde_json::json!({ "closed": closed }));
            Ok(answer.to_string().into())
        }
        "read" | "member"
            if command.get("subject").is_some()
                && cell.cancelled.load(std::sync::atomic::Ordering::SeqCst) =>
        {
            Err(cancelled_iteration())
        }
        "read" => match cell.handle.open_id() {
            None if command.get("subject").is_some() => required(&command, "handle"),
            id => Ok(serde_json::json!({"handle": id})),
        },
        "closed" => Ok(Value::Bool(cell.handle.open_id().is_none())),
        // A member asked for with a subject is refused on a closed handle, as a read of the handle is.
        "member" if command.get("subject").is_some() && cell.handle.open_id().is_none() => {
            required(&command, "handle")
        }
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
                return Ok(closed_envelope());
            };
            let operation = if action == "close_native" {
                "handle.close"
            } else {
                "handle.release"
            };
            let answer = if action == "close_native" {
                close_held(&handle)
            } else {
                super::ish_invoke_json_from_host(
                    operation,
                    &serde_json::json!({"handle": handle}).to_string(),
                )
            };
            if action == "close_native" {
                if let Ok(envelope) = serde_json::from_str::<Value>(&answer) {
                    if envelope["ok"] == true {
                        cell.handle.answered(envelope["data"].clone());
                    }
                }
                Ok(Value::String(answer))
            } else {
                release_answered(&answer);
                Ok(closed_envelope())
            }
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

/// The envelope a native close or release answers when there is nothing left to do.
fn closed_envelope() -> Value {
    serde_json::json!({"ok": true, "data": null})
        .to_string()
        .into()
}

/// The error of a use of a closed handle: the subject and name the host's class uses (`subject` and `name`), or `unset`.
fn required(command: &Value, unset: &str) -> Result<Value, String> {
    let subject = command["subject"].as_str().unwrap_or(unset);
    let name = match command.get("subject") {
        // A handle with no label of its own has no name.
        Some(_) => command["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .map_or(Value::Null, Value::from),
        None => Value::from(subject),
    };
    super::host_argument_checks::require_state(&serde_json::json!(
        {"subject": subject, "state": "closed", "name": name}
    ))
}

fn unset_cell(action: &str, command: &Value) -> Result<Value, String> {
    let closed = HostHandle::unset().closed;
    match action {
        "read" => required(command, closed.subject),
        "closed" => Ok(Value::Bool(true)),
        "member" | "close_member" => Ok(Value::Null),
        "close_native" | "dispose_native" => Ok(closed_envelope()),
        "finalize" => Ok(serde_json::json!({"release": false})),
        "answer" => Ok(Value::Null),
        _ => Err("unknown handle cell action".into()),
    }
}

/// What `handle.release` answered. A release has no caller: what it failed with goes to the warnings.
fn release_answered(answer: &str) {
    if serde_json::from_str::<Value>(answer).is_ok_and(|a| a["ok"] != true) {
        super::c_api::unheard(answer);
    }
}

/// The envelope of a host's `close()` of its open handle `handle`: `handle.close`, except that a
/// stream whose native handle is already released answers as `agent.stream.close` does (`stream_closed`).
pub fn close_held(handle: &str) -> String {
    super::stream::close_refusal(handle).unwrap_or_else(|| {
        super::ish_invoke_json_from_host(
            "handle.close",
            &serde_json::json!({"handle": handle}).to_string(),
        )
    })
}

#[cfg(test)]
mod close_held_tests {
    use super::close_held;
    use serde_json::{json, Value};

    #[test]
    fn a_stream_released_before_the_close_is_stream_closed() {
        let opened: Value =
            serde_json::from_str(&super::super::ish_invoke_json("agent.stream.open", "{}"))
                .unwrap();
        let handle = opened["data"]["stream"].as_str().expect("a stream handle");
        let close = || serde_json::from_str::<Value>(&close_held(handle)).unwrap();
        assert_eq!(close()["ok"], json!(true));
        assert_eq!(close()["code"], json!("stream_closed"));
    }
}

#[cfg(test)]
mod release_tests {
    use super::{host_handle_command as command, release_answered};
    use crate::ffi::log_capture::Warnings;
    use serde_json::json;

    #[test]
    fn a_release_that_fails_is_a_warning_and_one_that_succeeds_is_not() {
        let log = Warnings::default();
        tracing::subscriber::with_default(log.clone(), || {
            let cell = command(json!({"action":"new","handle":"missing-handle","owned":true}))
                .unwrap()["id"]
                .clone();
            command(json!({"action":"dispose_native","id":cell})).unwrap();
            release_answered(r#"{"ok":true,"data":{"closed":true}}"#);
        });
        assert!(log.fields().is_empty(), "{:?}", log.fields());

        tracing::subscriber::with_default(log.clone(), || {
            release_answered(r#"{"ok":false,"code":"io_error","error":"the release failed"}"#);
        });
        let warned = log.fields();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("nobody was waiting for"), "{warned:?}");
        assert!(warned[0].contains("the release failed"), "{warned:?}");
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
    fn an_unset_handle_is_closed() {
        let call = |action| command(json!({"action":action,"id":0}));
        assert!(call("read").unwrap_err().contains("closed"));
        assert_eq!(call("closed").unwrap(), true);
        assert!(call("member").unwrap().is_null());
        assert_eq!(call("close_native").unwrap(), r#"{"ok":true,"data":null}"#);
        assert!(call("answer").unwrap().is_null());
    }

    #[test]
    fn foreign_members_follow_creator_and_close_answers() {
        let key = command(json!({"action":"new","handle":"h","owned":true,
            "response":{"value":7,"empty":null}}))
        .unwrap()["id"]
            .clone();
        let member = |action: &str, field: &str| {
            command(json!({"action":action,"id":key,"field":field})).unwrap()
        };
        assert_eq!(member("member", "value"), 7);
        assert!(member("member", "empty").is_null());
        assert!(member("member", "missing").is_null());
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
