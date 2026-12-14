//! The SDK runtime: the JSON codec, the native call, the completion session and the cancellation bridge.
//! Rust links the core in-process, so there is no library to load; everything else follows the runtime
//! description (sdks/generator/describe/runtime.json) exactly as the other five SDKs do.

use crate::error::Error;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
pub use serde_json::Value as Json;
pub use tokio_util::sync::CancellationToken;

/// A boxed future, the result of an asynchronous handler.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// A 64-bit float that also carries NaN and the infinities to Rust, which refuses them with its own error.
#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd)]
pub struct Float(pub f64);

const NON_FINITE: [(&str, &str); 3] = [
    ("\"\\u0000ish:NaN\\u0000\"", "NaN"),
    ("\"\\u0000ish:+Inf\\u0000\"", "Infinity"),
    ("\"\\u0000ish:-Inf\\u0000\"", "-Infinity"),
];

impl Serialize for Float {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            v if v.is_nan() => serializer.serialize_str("\u{0}ish:NaN\u{0}"),
            v if v == f64::INFINITY => serializer.serialize_str("\u{0}ish:+Inf\u{0}"),
            v if v == f64::NEG_INFINITY => serializer.serialize_str("\u{0}ish:-Inf\u{0}"),
            v => serializer.serialize_f64(v),
        }
    }
}

impl<'de> Deserialize<'de> for Float {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        f64::deserialize(deserializer).map(Float)
    }
}

impl From<f64> for Float {
    fn from(value: f64) -> Self {
        Float(value)
    }
}

pub(crate) fn encode<T: Serialize + ?Sized>(value: &T) -> Result<String, Error> {
    let mut text = serde_json::to_string(value).map_err(|e| Error::invalid_argument(e.to_string()))?;
    for (mark, token) in NON_FINITE {
        if text.contains(mark) {
            text = text.replace(mark, token);
        }
    }
    Ok(text)
}

pub(crate) fn encode_value<T: Serialize + ?Sized>(value: &T) -> Result<Json, Error> {
    serde_json::to_value(value).map_err(|e| Error::invalid_argument(e.to_string()))
}

pub(crate) fn decode<T: DeserializeOwned>(value: Json) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|e| Error::invalid_argument(e.to_string()))
}

fn cstring(text: &str) -> Result<CString, Error> {
    CString::new(text).map_err(|_| Error::invalid_argument("text contains a NUL byte"))
}

unsafe fn take(text: *mut c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    let owned = CStr::from_ptr(text).to_string_lossy().into_owned();
    ish_core::ffi::ish_ffi_free(text);
    Some(owned)
}

/// The answer of a native call: `{"ok": true, "data"}` is the data, anything else the typed error of its code.
pub(crate) fn open_envelope(text: Option<String>) -> Result<Json, Error> {
    let Some(text) = text else {
        return Err(Error::new(None, "native call returned NULL"));
    };
    let envelope: Json = serde_json::from_str(&text).map_err(|e| Error::new(None, e.to_string()))?;
    if envelope["ok"].as_bool() == Some(true) {
        return Ok(envelope.get("data").cloned().unwrap_or(Json::Null));
    }
    Err(Error::from_envelope(&envelope))
}

pub(crate) fn native_call(operation: &str, payload: &str) -> Result<Json, Error> {
    let (op, body) = (cstring(operation)?, cstring(payload)?);
    open_envelope(unsafe { take(ish_core::ffi::ish_ffi_call(op.as_ptr(), body.as_ptr())) })
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime"))
}

pub(crate) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Result<T, Error> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(e) => Err(Error::new(None, e.to_string())),
    }
}

/// The Rust core's own error for a state the host found (client closed, handler not registered, ...).
pub(crate) fn require(subject: &str, state: &str, name: Option<&str>) -> Error {
    let mut payload = serde_json::json!({"subject": subject, "state": state});
    if let Some(name) = name {
        payload["name"] = Json::String(name.to_string());
    }
    match native_call("host.state.require", &payload.to_string()) {
        Err(error) => error,
        Ok(_) => Error::new(None, format!("{subject} is {state}")),
    }
}

/// The state shared by a client and everything made from it.
pub(crate) struct Core {
    pub(crate) closed: AtomicBool,
}

// ---- the completion session -------------------------------------------------------------------------------

/// What a route does with one request.
pub(crate) enum Work {
    Ready(Result<Json, Error>),
    Pending(BoxFuture<Result<Json, Error>>),
}

pub(crate) type Route = Arc<dyn Fn(&str, Json, CancellationToken, u64) -> Work + Send + Sync>;

/// The handlers of one call (or of a retained session) by callback name, and what ends it.
pub(crate) struct Session {
    routes: HashMap<String, Route>,
    fallback: Option<Route>,
    pending: Mutex<HashMap<u64, CancellationToken>>,
    allow_async: bool,
    done: Mutex<Option<std::sync::mpsc::Sender<String>>>,
    closed: Vec<String>,
    on_closed: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    last_failure: Mutex<HashMap<u64, Error>>,
}

impl Session {
    pub(crate) fn new(routes: HashMap<String, Route>, fallback: Option<Route>, allow_async: bool, closed: Vec<String>) -> Arc<Session> {
        Arc::new(Session { routes, fallback, pending: Mutex::new(HashMap::new()), allow_async, done: Mutex::new(None), closed, on_closed: Mutex::new(None), last_failure: Mutex::new(HashMap::new()) })
    }

    /// The pointer Rust keeps as `user_data`: one strong count, released by the terminal notice.
    pub(crate) fn user_data(self: &Arc<Self>) -> *mut c_void {
        Arc::into_raw(Arc::clone(self)) as *mut c_void
    }

    /// Runs `action` once the session's closed notice arrived.
    pub(crate) fn on_closed(&self, action: Box<dyn FnOnce() + Send>) {
        if let Ok(mut slot) = self.on_closed.lock() {
            *slot = Some(action);
        }
    }

    /// The error object of a failed request, for the cause of the call's error.
    pub(crate) fn failure(&self, id: u64) -> Option<Error> {
        self.last_failure.lock().ok()?.remove(&id)
    }
}

unsafe extern "C" fn notify(id: u64, name: *const c_char, args: *const c_char, user_data: *mut c_void) {
    let (name, args) = (CStr::from_ptr(name).to_string_lossy().into_owned(), CStr::from_ptr(args).to_string_lossy().into_owned());
    Arc::increment_strong_count(user_data as *const Session);
    let session = Arc::from_raw(user_data as *const Session);
    if id != 0 {
        std::thread::spawn(move || serve(session, id, name, args));
        return;
    }
    match name.as_str() {
        "__ish_cancel" => {
            let id = serde_json::from_str::<Json>(&args).ok().and_then(|v| v["id"].as_u64());
            if let Some(token) = id.and_then(|id| session.pending.lock().ok().and_then(|p| p.get(&id).cloned())) {
                token.cancel();
            }
        }
        "__ish_done" => {
            if let Some(tx) = session.done.lock().ok().and_then(|mut d| d.take()) {
                let _ = tx.send(args);
            }
            Arc::decrement_strong_count(user_data as *const Session);
        }
        other if session.closed.iter().any(|n| n == other) => {
            if let Some(action) = session.on_closed.lock().ok().and_then(|mut a| a.take()) {
                action();
            }
            Arc::decrement_strong_count(user_data as *const Session)
        }
        _ => {}
    }
}

fn report(error: &Error) -> String {
    let mut report = serde_json::json!({"type": error.type_name(), "message": error.message()});
    if let Some(code) = error.code() {
        report["code"] = Json::String(code.to_string());
        report["details"] = error.details().clone();
    }
    report.to_string()
}

fn serve(session: Arc<Session>, id: u64, name: String, args: String) {
    let cancel = CancellationToken::new();
    if let Ok(mut pending) = session.pending.lock() {
        pending.insert(id, cancel.clone());
    }
    let outcome = match serde_json::from_str::<Json>(&args) {
        Err(e) => Work::Ready(Err(Error::invalid_argument(e.to_string()))),
        Ok(value) => match session.routes.get(&name).or(session.fallback.as_ref()) {
            Some(route) => route(&name, value, cancel, id),
            None => Work::Ready(Err(require("handler", "not_registered", Some(&name)))),
        },
    };
    let result = match outcome {
        Work::Ready(result) => result,
        Work::Pending(future) if session.allow_async => runtime().block_on(future),
        Work::Pending(_) => {
            ish_core::ffi::ish_ffi_callback_reject_async(id);
            session.pending.lock().ok().map(|mut p| p.remove(&id));
            return;
        }
    };
    let status = match result.and_then(|value| encode(&value)) {
        Ok(text) => {
            let text = cstring(&text).unwrap_or_default();
            unsafe { ish_core::ffi::ish_ffi_callback_complete(id, text.as_ptr()) }
        }
        Err(error) => {
            let text = cstring(&report(&error)).unwrap_or_default();
            if let Ok(mut failures) = session.last_failure.lock() {
                failures.insert(id, error);
            }
            unsafe { ish_core::ffi::ish_ffi_callback_fail(id, text.as_ptr()) }
        }
    };
    let _ = status;
    if let Ok(mut pending) = session.pending.lock() {
        pending.remove(&id);
    }
}

/// The cancellation primitive bridged to a native token for the length of one call.
pub(crate) struct NativeToken {
    id: u64,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl NativeToken {
    pub(crate) fn new(cancel: Option<&CancellationToken>) -> NativeToken {
        let id = ish_core::ffi::ish_ffi_cancellation_token_create();
        let Some(cancel) = cancel else { return NativeToken { id, stop: None } };
        if cancel.is_cancelled() {
            ish_core::ffi::ish_ffi_cancellation_token_cancel_id(id);
            return NativeToken { id, stop: None };
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let cancel = cancel.clone();
        runtime().spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => { ish_core::ffi::ish_ffi_cancellation_token_cancel_id(id); }
                _ = rx => {}
            }
        });
        NativeToken { id, stop: Some(tx) }
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    #[allow(dead_code)]
    pub(crate) fn fail(&self, message: &str) {
        if let Ok(text) = cstring(message) {
            unsafe { ish_core::ffi::ish_ffi_cancellation_token_fail_id(self.id, text.as_ptr()) };
        }
    }
}

impl Drop for NativeToken {
    fn drop(&mut self) {
        drop(self.stop.take());
        ish_core::ffi::ish_ffi_cancellation_token_release(self.id);
    }
}

/// Start a completion entry point on a Rust thread and return the receiver of its response envelope.
pub(crate) fn spawn_entry(
    entry: &str,
    payload: &str,
    session: &Arc<Session>,
    token: &NativeToken,
    timeout_ms: u32,
    mask: u32,
) -> Result<std::sync::mpsc::Receiver<String>, Error> {
    let (tx, rx) = std::sync::mpsc::channel();
    if let Ok(mut done) = session.done.lock() {
        *done = Some(tx);
    }
    let (entry, payload) = (cstring(entry)?, cstring(payload)?);
    let user_data = session.user_data();
    let status = unsafe {
        ish_core::ffi::ish_ffi_spawn_completion(entry.as_ptr(), payload.as_ptr(), None, Some(notify), user_data, token.id(), timeout_ms, mask)
    };
    if status != 0 {
        unsafe { Arc::decrement_strong_count(user_data as *const Session) };
        return Err(Error::new(None, format!("ish_ffi_spawn_completion failed with status {status}")));
    }
    Ok(rx)
}

/// Run a completion entry point to its end.
pub(crate) fn run_entry(
    entry: &str,
    payload: &str,
    session: Arc<Session>,
    cancel: Option<&CancellationToken>,
    timeout_ms: u32,
    mask: u32,
) -> Result<Json, Error> {
    let token = NativeToken::new(cancel);
    let rx = spawn_entry(entry, payload, &session, &token, timeout_ms, mask)?;
    let envelope = rx.recv().map_err(|_| Error::new(None, "the call ended without an answer"))?;
    open_envelope(Some(envelope)).map_err(|error| error.with_cause(&session))
}

/// Open a retained session: the entry point returns the opened object at once and the session lives until its closed notice.
pub(crate) fn open_retained(
    open: unsafe extern "C" fn(*const c_char, Option<unsafe extern "C" fn(u64, *const c_char, *const c_char, *mut c_void)>, *mut c_void, u32) -> *mut c_char,
    payload: &str,
    session: Arc<Session>,
    timeout_ms: u32,
) -> Result<Json, Error> {
    let payload = cstring(payload)?;
    let user_data = session.user_data();
    let answer = unsafe { take(open(payload.as_ptr(), Some(notify), user_data, timeout_ms)) };
    let result = open_envelope(answer);
    if result.is_err() {
        unsafe { Arc::decrement_strong_count(user_data as *const Session) };
    }
    result
}

/// Stream one chunk of a host model answer.
pub struct ModelChunks {
    pub(crate) id: u64,
}

impl ModelChunks {
    /// Sends one partial text of the answer; the completion's result is the final value.
    pub fn send(&self, text: &str) -> Result<(), Error> {
        let text = cstring(text)?;
        unsafe { ish_core::ffi::ish_ffi_callback_chunk(self.id, text.as_ptr()) };
        Ok(())
    }
}

pub(crate) fn json_args<T: DeserializeOwned>(value: Json) -> Result<T, Error> {
    decode(value)
}

/// The handle of a class: released by `close` (when owned) or, as the finalizer, when the last clone is dropped.
pub(crate) struct HandleCell {
    id: String,
    owned: bool,
    closed: AtomicBool,
    label: &'static str,
}

impl HandleCell {
    pub(crate) fn new(id: String, owned: bool, label: &'static str) -> HandleCell {
        HandleCell { id, owned, closed: AtomicBool::new(false), label }
    }

    pub(crate) fn id(&self) -> Result<&str, Error> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(require("handle", "closed", Some(self.label)));
        }
        Ok(&self.id)
    }

    pub(crate) fn close(&self) -> Result<(), Error> {
        if self.closed.swap(true, Ordering::SeqCst) || !self.owned {
            return Ok(());
        }
        native_call("handle.close", &serde_json::json!({"handle": self.id}).to_string()).map(|_| ())
    }
}

impl Drop for HandleCell {
    fn drop(&mut self) {
        if self.owned && !self.closed.load(Ordering::SeqCst) {
            let _ = native_call("handle.close", &serde_json::json!({"handle": self.id}).to_string());
        }
    }
}
