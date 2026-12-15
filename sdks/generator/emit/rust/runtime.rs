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
        let value = self.0;
        let marks = [(value.is_nan(), "\u{0}ish:NaN\u{0}"), (value == f64::INFINITY, "\u{0}ish:+Inf\u{0}"), (value == f64::NEG_INFINITY, "\u{0}ish:-Inf\u{0}")];
        match marks.iter().find(|(hit, _)| *hit) {
            Some((_, mark)) => serializer.serialize_str(mark),
            None => serializer.serialize_f64(value),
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
    let text = text.ok_or_else(|| Error::library("native call returned NULL"))?;
    let envelope: Json = serde_json::from_str(&text).map_err(|e| Error::library(e.to_string()))?;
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
    tokio::task::spawn_blocking(work).await.map_err(|e| Error::library(e.to_string())).and_then(|result| result)
}

/// The Rust core's own error for a state the host found (client closed, handler not registered, ...).
pub(crate) fn require(subject: &str, state: &str, name: Option<&str>) -> Error {
    let mut payload = serde_json::json!({"subject": subject, "state": state});
    if let Some(name) = name {
        payload["name"] = Json::String(name.to_string());
    }
    match native_call("host.state.require", &payload.to_string()) {
        Err(error) => error,
        Ok(_) => Error::library(format!("{subject} is {state}")),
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
    } else {
        control(&session, &name, args, user_data);
    }
}

/// A notice of the session itself (id 0): a cancellation request, the end of the call, or a closed notice.
unsafe fn control(session: &Session, name: &str, args: String, user_data: *mut c_void) {
    match name {
        "__ish_cancel" => cancel_request(session, &args),
        "__ish_done" => finish_call(session, args, user_data),
        other => closed_notice(session, other, user_data),
    }
}

fn cancel_request(session: &Session, args: &str) {
    let id = serde_json::from_str::<Json>(args).ok().and_then(|v| v["id"].as_u64());
    let token = id.and_then(|id| session.pending.lock().ok().and_then(|p| p.get(&id).cloned()));
    token.iter().for_each(|token| token.cancel());
}

unsafe fn finish_call(session: &Session, args: String, user_data: *mut c_void) {
    let sender = session.done.lock().ok().and_then(|mut d| d.take());
    sender.iter().for_each(|tx| drop(tx.send(args.clone())));
    Arc::decrement_strong_count(user_data as *const Session);
}

unsafe fn closed_notice(session: &Session, name: &str, user_data: *mut c_void) {
    if session.closed.iter().any(|n| n == name) {
        let action = session.on_closed.lock().ok().and_then(|mut a| a.take());
        action.into_iter().for_each(|action| action());
        Arc::decrement_strong_count(user_data as *const Session)
    }
}

fn report(error: &Error) -> String {
    let mut report = serde_json::json!({"type": error.r#type(), "message": error.message()});
    if !error.code().is_empty() {
        report["code"] = Json::String(error.code().to_string());
        report["details"] = Json::Object(error.details().clone());
    }
    report.to_string()
}

/// What the route of `name` does with the request `args`: a malformed request or an unregistered name is Rust's error.
fn route_work(session: &Session, id: u64, name: &str, args: &str, cancel: CancellationToken) -> Work {
    let parsed = serde_json::from_str::<Json>(args).map_err(|e| Error::invalid_argument(e.to_string()));
    let route = session.routes.get(name).or(session.fallback.as_ref()).ok_or_else(|| require("handler", "not_registered", Some(name)));
    match (parsed, route) {
        (Ok(value), Ok(route)) => route(name, value, cancel, id),
        (Err(e), _) | (_, Err(e)) => Work::Ready(Err(e)),
    }
}

/// The result of a request's work; None when an asynchronous handler was refused (the call is answered by Rust).
fn settle(session: &Session, id: u64, work: Work) -> Option<Result<Json, Error>> {
    match work {
        Work::Ready(result) => Some(result),
        Work::Pending(future) if session.allow_async => Some(runtime().block_on(future)),
        Work::Pending(_) => {
            ish_core::ffi::ish_ffi_callback_reject_async(id);
            None
        }
    }
}

fn answer(session: &Session, id: u64, result: Result<Json, Error>) {
    let sent = result.and_then(|value| encode(&value)).map(|text| {
        let text = cstring(&text).unwrap_or_default();
        unsafe { ish_core::ffi::ish_ffi_callback_complete(id, text.as_ptr()) }
    });
    sent.err().into_iter().for_each(|error| refuse(session, id, error));
}

fn refuse(session: &Session, id: u64, error: Error) {
    let text = cstring(&report(&error)).unwrap_or_default();
    let _ = session.last_failure.lock().map(|mut failures| failures.insert(id, error));
    unsafe { ish_core::ffi::ish_ffi_callback_fail(id, text.as_ptr()) };
}

fn serve(session: Arc<Session>, id: u64, name: String, args: String) {
    let cancel = CancellationToken::new();
    let _ = session.pending.lock().map(|mut pending| pending.insert(id, cancel.clone()));
    let work = route_work(&session, id, &name, &args, cancel);
    settle(&session, id, work).into_iter().for_each(|result| answer(&session, id, result));
    let _ = session.pending.lock().map(|mut pending| pending.remove(&id));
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
    (status == 0).then_some(rx).ok_or_else(|| {
        unsafe { Arc::decrement_strong_count(user_data as *const Session) };
        Error::library(format!("ish_ffi_spawn_completion failed with status {status}"))
    })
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
    let envelope = rx.recv().map_err(|_| Error::library("the call ended without an answer"))?;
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

/// A member of any JSON value: an explicit null is a value of the member, not its absence.
pub(crate) fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Json>, D::Error> {
    Json::deserialize(deserializer).map(Some)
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
    subject: &'static str,
}

impl HandleCell {
    pub(crate) fn new(id: String, owned: bool, label: &'static str) -> HandleCell {
        HandleCell { id, owned, closed: AtomicBool::new(false), label, subject: "handle" }
    }

    /// A handle whose closed state Rust words by its own subject (a stream is `stream_closed`, not `handle_closed`).
    pub(crate) fn of_subject(id: String, subject: &'static str) -> HandleCell {
        HandleCell { id, owned: true, closed: AtomicBool::new(false), label: "", subject }
    }

    pub(crate) fn id(&self) -> Result<&str, Error> {
        let closed = self.closed.load(Ordering::SeqCst).then(|| require(self.subject, "closed", Some(self.label).filter(|label| !label.is_empty())));
        closed.map_or(Ok(&self.id[..]), Err)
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
