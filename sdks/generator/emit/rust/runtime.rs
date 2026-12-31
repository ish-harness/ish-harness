//! The SDK runtime: the JSON codec, the native call, the completion session and the cancellation bridge.
//! Rust links the core in-process, so there is no library to load; everything else follows the runtime
//! description (sdks/generator/describe/runtime.json) exactly as the other five SDKs do.

use crate::errors::{decode_failed, encode_failed, host_error, Error};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) type Json = serde_json::Value;

/// A boxed future, the result of an asynchronous handler.
pub(crate) type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// A thread-safe cancellation token that can be cancelled from any thread and awaited or observed via callback. Its state is
/// the state of a Rust token it owns (`ish_ffi_cancellation_token_create`): `cancel` cancels that token and `is_cancelled` reads it.
#[derive(Clone, Default)]
pub struct Cancellation {
    inner: Arc<CancellationInner>,
}

impl From<&Cancellation> for Cancellation {
    fn from(value: &Cancellation) -> Self {
        value.clone()
    }
}

impl std::fmt::Debug for Cancellation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cancellation")
    }
}

struct CancellationInner {
    token: u64,
    listeners: ish_core::ffi::HostListeners<Box<dyn FnOnce() + Send>>,
}

/// The lock of a mutex; a panic elsewhere never poisons it for the cancellation.
pub(crate) fn held<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match lock.lock() {
        Ok(state) => state,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl CancellationInner {
    fn new(token: u64) -> Self {
        Self { token, listeners: ish_core::ffi::HostListeners::new(token) }
    }
}

impl Default for CancellationInner {
    fn default() -> Self {
        Self::new(ish_core::ffi::ish_ffi_cancellation_token_create())
    }
}

impl Drop for CancellationInner {
    fn drop(&mut self) {
        ish_core::ffi::ish_ffi_cancellation_token_release(self.token);
    }
}

impl Cancellation {
    /// Creates a new, uncancelled `Cancellation`.
    pub fn new() -> Self {
        Self::default()
    }

    /// The cancellation a handler of a call under the token `call` receives: its own token (cancelled by the notice of its
    /// request) and the call's, both read from Rust.
    pub(crate) fn of_request(call: u64) -> Result<Self, Error> {
        #[derive(Deserialize)]
        struct Child { id: u64 }
        let child: Child = decode(union_answer("ChildToken", &call.to_string())?)?;
        Ok(Self {
            inner: Arc::new(CancellationInner::new(child.id)),
        })
    }

    /// The id of the Rust token this cancellation owns: a call given the cancellation runs under it.
    pub(crate) fn token_id(&self) -> u64 {
        self.inner.token
    }

    /// Cancels this token, waking any waiters and invoking registered `on_cancel` callbacks once.
    pub fn cancel(&self) {
        for callback in self.inner.listeners.cancel() { callback(); }
    }

    /// Whether the Rust token of this cancellation (or, for a handler's, of its call) is cancelled: the state is read from Rust.
    pub fn is_cancelled(&self) -> bool {
        ish_core::ffi::ish_ffi_cancellation_token_is_cancelled_id(self.inner.token) != 0
    }

    /// Blocks until cancelled or `timeout` seconds elapse (no timeout: the longest wait); returns whether it was cancelled. Rust decides how long
    /// the wait lasts (`ish_ffi_union_variant("WaitTimeout", ..)`): a negative or non-finite timeout is its invalid_argument error and a timeout
    /// beyond the longest delay a host timer accepts waits that long.
    pub fn wait(&self, timeout: Option<f64>) -> Result<bool, Error> {
        let limit = std::time::Duration::from_millis(wait_milliseconds(timeout)?);
        Ok(self.inner.listeners.wait(limit))
    }

    /// Registers a callback to run when cancelled (or immediately if already cancelled) and returns an unsubscribe handle.
    pub fn on_cancel(&self, cb: impl FnOnce() + Send + 'static) -> Box<dyn FnOnce() + Send> {
        let id = match self.inner.listeners.subscribe(Box::new(cb)) {
            Ok(id) => Some(id),
            Err(callback) => { callback(); None }
        };
        let inner = Arc::clone(&self.inner);
        Box::new(move || { if let Some(id) = id { inner.listeners.remove(id); } })
    }
}

/// A non-finite number is sent as the bare token JSON cannot hold (NaN, Infinity): Rust decides it is not a number. Until the text
/// is written it is a number literal no float is written as (beyond every float), which Rust writes as the token (`encode`).
fn marked<S: serde::Serializer>(value: f64, serializer: S) -> Result<S::Ok, S::Error> {
    match ish_core::ffi::c_api::float_marker(value).and_then(|literal| literal.parse::<serde_json::Number>().ok()) {
        Some(number) => serde::Serialize::serialize(&number, serializer),
        None => serializer.serialize_f64(value),
    }
}

pub(crate) mod serde_f64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        super::marked(*value, serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        f64::deserialize(deserializer)
    }
}

pub(crate) mod serde_opt_f64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(v) => super::serde_f64::serialize(v, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
        Option::<f64>::deserialize(deserializer)
    }
}

pub(crate) mod serde_vec_f64 {
    use serde::{ser::SerializeSeq, Serializer};

    pub(crate) fn serialize<S: Serializer>(value: &Vec<f64>, serializer: S) -> Result<S::Ok, S::Error> {
        struct Item(f64);
        impl serde::Serialize for Item {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                super::marked(self.0, s)
            }
        }
        let mut seq = serializer.serialize_seq(Some(value.len()))?;
        for v in value {
            seq.serialize_element(&Item(*v))?;
        }
        seq.end()
    }

    pub(crate) fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<f64>, D::Error> {
        use serde::Deserialize;
        Vec::<f64>::deserialize(deserializer)
    }
}

/// A secret member as debug text shows it (api.json `secret`, runtime.json debug_text): its names, never a value.
pub(crate) struct Redacted<'a, T>(pub &'a T);

impl<T: Serialize> std::fmt::Debug for Redacted<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        show(f, "DebugValues", self.0)
    }
}

/// A secret member that is a list of name-value pairs (api.json `pairs`): each shows its name.
pub(crate) struct RedactedPairs<'a, T>(pub &'a T);

impl<T: Serialize> std::fmt::Debug for RedactedPairs<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        show(f, "DebugText", self.0)
    }
}

fn show<T: Serialize>(f: &mut std::fmt::Formatter<'_>, union: &str, value: &T) -> std::fmt::Result {
    match redacted(union, value) {
        Ok(shown) => std::fmt::Debug::fmt(&shown, f),
        Err(error) => { tell(&error); f.write_str(ish_core::ffi::debug_placeholder()) }
    }
}

/// Rust's answer for the JSON `text` under `union` (`ish_ffi_union_variant`): the data of its envelope, or Rust's own error.
pub(crate) fn union_answer(union: &str, text: &str) -> Result<Json, Error> {
    let (union, text) = (cstring(union)?, cstring(text)?);
    decode_envelope(unsafe { take(ish_core::ffi::c_api::ish_ffi_union_variant(union.as_ptr(), text.as_ptr())) })
}

/// What debug text shows of a secret member: Rust's answer (`ish_ffi_union_variant(union, ..)`).
fn redacted<T: Serialize>(union: &str, value: &T) -> Result<Json, Error> {
    let data = union_answer(union, &encode(value)?)?;
    Ok(data.get("shown").cloned().unwrap_or(Json::Null))
}

/// Binary members: base64 (standard alphabet, padded) on the wire, bytes in the SDK (rule 27).
#[allow(dead_code)]
pub(crate) mod serde_bytes {
    use serde::{Deserialize, Deserializer, Serializer};


    pub(crate) fn encode(data: &[u8]) -> String {
        ish_core::ffi::c_api::encode_base64(data)
    }

    pub(crate) fn parse(text: &str) -> Result<Vec<u8>, base64::DecodeError> {
        ish_core::ffi::c_api::decode_base64(text)
    }

    pub(crate) fn serialize<S: Serializer>(value: &Vec<u8>, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&encode(value))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse(&text).map_err(serde::de::Error::custom)
    }
}

#[allow(dead_code)]
pub(crate) mod serde_opt_vec_f64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(value: &Option<Vec<f64>>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(v) => super::serde_vec_f64::serialize(v, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<f64>>, D::Error> {
        Option::<Vec<f64>>::deserialize(deserializer)
    }
}

pub(crate) fn encode<T: Serialize + ?Sized>(value: &T) -> Result<String, Error> {
    let mut written = Vec::new();
    ish_core::ffi::c_api::write_wire(value, &mut written).map_err(encode_failed)?;
    let text = String::from_utf8(written).map_err(encode_failed)?;
    Ok(ish_core::ffi::c_api::finish_wire_text(&text))
}

/// Puts an option value the host holds into a request layer when it holds one.
pub(crate) fn offer<T: Serialize>(layer: &mut serde_json::Map<String, Json>, key: &str, value: &Option<T>) -> Result<(), Error> {
    if let Some(value) = value {
        layer.insert(key.to_string(), encode_value(value)?);
    }
    Ok(())
}

/// Place a request group under its wire parent as Rust decides.
pub(crate) fn nest_group(body: &mut serde_json::Map<String, Json>, parent: &str, group: serde_json::Map<String, Json>) -> Result<(), Error> {
    let mut answer = union_answer("HostNestedGroup", &encode(&serde_json::json!([body, parent, group]))?)?;
    *body = decode(answer["request"].take())?;
    Ok(())
}

/// Puts a plain value the host holds into a request layer unless it is its type's default ("not set").
pub(crate) fn offer_plain<T: Serialize + Default>(layer: &mut serde_json::Map<String, Json>, key: &str, value: &T) -> Result<(), Error> {
    if !ish_core::ffi::c_api::wire_is_default(value) {
        layer.insert(key.to_string(), encode_value(value)?);
    }
    Ok(())
}

/// The functions stored on an object: a lock another thread poisoned still holds them.
pub(crate) fn stored(nodes: &std::sync::Mutex<std::collections::BTreeMap<String, crate::handlers::ToolHandler>>) -> std::collections::BTreeMap<String, crate::handlers::ToolHandler> {
    match nodes.lock() {
        Ok(held) => held.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// One member of a request layer: its key and JSON when the member is given, nothing when it is not.
pub(crate) type Row = Result<Option<(&'static str, Json)>, Error>;

/// The given members of `rows` put into `layer`.
pub(crate) fn fill(
    layer: &mut serde_json::Map<String, Json>,
    rows: impl IntoIterator<Item = Row>,
) -> Result<(), Error> {
    for row in rows {
        // disjoint: request-keys
        layer.extend(row?.map(|(key, value)| (key.to_string(), value)));
    }
    Ok(())
}

/// The row of an option member.
pub(crate) fn row<T: Serialize>(key: &'static str, value: &Option<T>) -> Row {
    value
        .as_ref()
        .map(|value| encode_value(value).map(|json| (key, json)))
        .transpose()
}

/// The row of a plain member: given unless it is its type's default.
pub(crate) fn row_plain<T: Serialize + Default>(key: &'static str, value: &T) -> Row {
    (!ish_core::ffi::c_api::wire_is_default(value))
        .then(|| encode_value(value).map(|json| (key, json)))
        .transpose()
}

/// The row of an optional object member: its handle id.
pub(crate) fn row_handle<T: HandleLike>(key: &'static str, value: &Option<T>) -> Row {
    value
        .as_ref()
        .map(|object| object.handle_id().map(|id| (key, Json::from(id))))
        .transpose()
}

/// The row of a plain object member: its handle id once it has one.
pub(crate) fn row_handle_set<T: HandleLike>(key: &'static str, value: &T) -> Row {
    value
        .is_set()
        .then(|| value.handle_id().map(|id| (key, Json::from(id))))
        .transpose()
}

fn handle_ids<T: HandleLike>(objects: &[T]) -> Result<Json, Error> {
    objects
        .iter()
        .map(|object| object.handle_id().map(Json::from))
        .collect::<Result<Vec<Json>, Error>>()
        .map(Json::Array)
}

/// The row of a plain list of objects: their handle ids, unless that is the list's default ("not set").
pub(crate) fn row_handles<T: HandleLike>(key: &'static str, values: &[T]) -> Row {
    let ids = values.iter().map(|object| object.handle_id().map(Json::from)).collect::<Result<Vec<Json>, Error>>()?;
    row_plain(key, &ids)
}

/// The row of an optional list of objects: their handle ids when it is given.
pub(crate) fn row_handles_opt<T: HandleLike>(key: &'static str, values: &Option<Vec<T>>) -> Row {
    values
        .as_ref()
        .map(|values| handle_ids(values).map(|ids| (key, ids)))
        .transpose()
}

/// Sets the required member `key` of the request `payload` to `value`, even when it is empty or zero: a call's own arguments are always sent.
pub(crate) fn put<T: Serialize + ?Sized>(payload: &mut Json, key: &str, value: &T) -> Result<(), Error> {
    put_json(payload, key, encode_value(value)?);
    Ok(())
}

pub(crate) fn put_json(payload: &mut Json, key: &str, value: Json) {
    if let Json::Object(members) = payload {
        members.insert(key.to_string(), value);
    }
}

/// Keeps a graph node's function under the handler name Rust answered with.
pub(crate) fn keep_node(
    nodes: &std::sync::Mutex<std::collections::BTreeMap<String, crate::handlers::ToolHandler>>,
    handler: String,
    function: crate::handlers::ToolHandler,
) {
    if let Ok(mut nodes) = nodes.lock() {
        nodes.insert(handler, function);
    }
}

/// Install the host functions selected by the server's registration plan.
pub(crate) fn register_tools(
    nodes: &std::sync::Mutex<std::collections::BTreeMap<String, crate::handlers::ToolHandler>>,
    handle: &str,
    kind: &str,
    tools: Vec<(Json, Option<crate::handlers::ToolHandler>)>,
    served: (&mut Vec<String>, &mut std::collections::HashMap<String, Route>),
) -> Result<(), Error> {
    let entries: Vec<_> = tools.iter().map(|(descriptor, handler)| serde_json::json!({"descriptor": descriptor, "has_handler": handler.is_some()})).collect();
    let answer = union_answer("HostMcpRegister", &encode(&serde_json::json!({"handle":handle,"kind":kind,"entries":entries}))?)?;
    #[derive(serde::Deserialize)]
    struct Binding { handler: String, index: usize }
    #[derive(serde::Deserialize)]
    struct Plan { handlers: Vec<String>, installations: Vec<Binding> }
    let plan: Plan = decode(answer)?;
    for binding in plan.installations {
        tools[binding.index].1.clone().into_iter()
            .for_each(|handler| keep_node(nodes, binding.handler.clone(), handler));
    }
    let kept = stored(nodes);
    for name in plan.handlers {
        if let Some(handler) = kept.get(&name) {
            served.1.insert(name.clone(), handler.clone().route());
        }
        served.0.push(name);
    }
    Ok(())
}

/// The fixed layer with the members the class carries (the fixed layer wins over the request).
pub(crate) fn fixed_with(mut fixed: Json, rows: impl IntoIterator<Item = Row>) -> Result<Json, Error> {
    if let Json::Object(members) = &mut fixed {
        fill(members, rows)?;
    }
    Ok(fixed)
}

/// The request Rust makes of a request, the members the class carries and the members the call fixes
/// (`agent.request.layer`: later layers win, an absent member leaves the lower layer's).
pub(crate) fn layered(request: Json, base: Json, fixed: Json) -> Result<Json, Error> {
    let layers = serde_json::json!({"layers": [base, request, fixed]});
    let mut answer = native_call(crate::ops::AGENT_REQUEST_LAYER, &encode(&layers)?)?;
    Ok(answer["request"].take())
}

/// Runs a cancellable operation: the call is a completion entry point under the caller's Cancellation.
pub(crate) fn call_cancellable(operation: &str, payload: Json, cancel: Option<&Cancellation>, allow_async: bool) -> Result<Json, Error> {
    run_entry_call("ish_ffi_call", serde_json::json!({"operation": operation, "payload": payload}), None, HashMap::new(), cancel, allow_async, 0)
}

/// Runs an operation through `ish_ffi_call_with_completion_handlers` with the named handlers.
pub(crate) fn run_handlers(operation: &str, payload: Json, register: &str, names: Vec<String>, routes: HashMap<String, Route>, cancel: Option<&Cancellation>, allow_async: bool) -> Result<Json, Error> {
    let payload = ish_core::ffi::registered_request(payload, serde_json::json!({"field": register, "names": names})).map_err(decode_failed)?;
    run_entry_call("ish_ffi_call_with_completion_handlers", serde_json::json!({"operation": operation, "payload": payload}), None, routes, cancel, allow_async, 0)
}

/// Runs one completion entry point with the handlers given (a route per callback name, an optional fallback).
pub(crate) fn run_entry_call(entry: &str, payload: Json, fallback: Option<Route>, routes: HashMap<String, Route>, cancel: Option<&Cancellation>, allow_async: bool, mask: u32) -> Result<Json, Error> {
    run_entry(entry, &encode(&payload)?, Session::new(routes, fallback, Vec::new()), cancel, 0, call_mask(mask, allow_async))
}

/// The handle a creating call answered.
pub(crate) fn handle_in(response: &Json) -> Result<String, Error> {
    handle_of(response.get("handle").and_then(Json::as_str).map(str::to_string))
}

pub(crate) fn encode_value<T: Serialize + ?Sized>(value: &T) -> Result<Json, Error> {
    ish_core::ffi::c_api::wire_value(value).map_err(encode_failed)
}

pub(crate) fn decode<T: DeserializeOwned>(value: Json) -> Result<T, Error> {
    serde_json::from_value(value).map_err(decode_failed)
}

/// The serde error of a union whose variant Rust named but this SDK has no type for: the catalogue's `decode_failed`.
pub(crate) fn variant_refused<E: serde::de::Error>(name: &str) -> E {
    E::custom(decode_failed(name.to_string()))
}

/// A union written as its active variant: the table of the union holds one reader per variant, exactly one answers.
pub(crate) fn serialize_union<S: serde::Serializer, U>(
    serializer: S,
    union: &U,
    table: &[fn(&U) -> Option<Result<Json, serde_json::Error>>],
) -> Result<S::Ok, S::Error> {
    let written = table.iter().find_map(|pick| pick(union)).ok_or_else(|| encode_failed(std::fmt::Error));
    written.map_err(serde::ser::Error::custom)?.map_err(serde::ser::Error::custom)?.serialize(serializer)
}

/// A union read from `json`: Rust names the variant (`ish_ffi_union_variant`), the table of the union gives its decoder.
pub(crate) fn decode_union<T, E: serde::de::Error>(
    union: &str,
    json: Json,
    table: &[(&str, fn(Json) -> Result<T, serde_json::Error>)],
) -> Result<T, E> {
    let variant = ish_core::ffi::c_api::union_variant(union, &json).map_err(E::custom)?;
    table
        .iter()
        .find(|(name, _)| *name == variant)
        .map_or_else(|| Err(variant_refused(variant)), |(_, decode)| decode(json).map_err(E::custom))
}

/// The function Rust picks from a host's table for a reserved callback's request, or its not-registered error.
pub(crate) fn selected<'a, T>(table: impl IntoIterator<Item = &'a T>, asked: &Json) -> Result<(String, &'a T), Error> {
    let mut answer = union_answer("HostSelected", &asked.to_string())?;
    let name: String = decode(answer["name"].take())?;
    let index: usize = decode(answer["index"].take())?;
    let handler = table.into_iter().nth(index).expect("Rust picks one of the names it was given");
    Ok((name, handler))
}

/// The error an answer of Rust carries (`failure`), if it refuses what was asked.
fn refused(answer: &Json) -> Result<(), Error> {
    match answer.get("failure") {
        Some(failure) => Err(from_envelope(decode(failure.clone())?)),
        None => Ok(()),
    }
}


fn cstring(text: &str) -> Result<CString, Error> {
    CString::new(text).map_err(|_| host_error("nul_byte", None, None))
}

pub(crate) unsafe fn take(text: *mut c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    let owned = CStr::from_ptr(text).to_string_lossy().into_owned();
    ish_core::ffi::ish_ffi_free(text);
    Some(owned)
}

#[derive(Deserialize)]
struct Failure {
    error: String,
    code: String,
    details: serde_json::Map<String, Json>,
    cause: Option<String>,
}

/// The answer of a native call: Rust normalises it (`ish_ffi_envelope_normalize`), so `{"ok": true, "data"}` is the data and
/// anything else the typed error of its code and details.
pub(crate) fn decode_envelope(text: Option<String>) -> Result<Json, Error> {
    let mut answer = ish_core::ffi::normalize_envelope(text.as_deref());
    if answer["ok"] == true {
        return Ok(answer["data"].take());
    }
    let failure = serde_json::from_value(answer).map_err(|error| host_error("envelope_malformed", None, Some(error.into())))?;
    Err(from_envelope(failure))
}

/// The handle a creating call answered: Rust's answer carries it; an answer without one is the catalogue's `no_handle`.
pub(crate) fn handle_of(handle: Option<String>) -> Result<String, Error> {
    decode(union_answer("OpenedHandle", &encode(&serde_json::json!({ "handle": handle }))?)?["handle"].take())
}

/// The typed error of a failure envelope.
fn from_envelope(failure: Failure) -> Error {
    Error::new(failure.error, Some(&failure.code), failure.details, failure.cause.map(Into::into))
}

/// The milliseconds a wait for `timeout` seconds lasts: Rust's answer (`ish_ffi_union_variant("WaitTimeout", ..)`), or its invalid_argument error.
pub(crate) fn wait_milliseconds(timeout: Option<f64>) -> Result<u64, Error> {
    #[derive(Serialize)]
    struct Seconds(#[serde(with = "serde_opt_f64")] Option<f64>);
    #[derive(Deserialize)]
    struct Limit {
        milliseconds: u64,
    }
    decode::<Limit>(union_answer("WaitTimeout", &encode(&Seconds(timeout))?)?).map(|limit| limit.milliseconds)
}

/// Hands an error nobody waits for (a release from `drop`) to Rust.
pub(crate) fn report<T>(answer: Result<T, Error>) { if let Err(error) = answer { tell(&error); } }
fn tell(error: &Error) { ish_core::ffi::c_api::unheard(&encode_report(error)); }

pub(crate) fn native_call(operation: &str, payload: &str) -> Result<Json, Error> {
    decode_envelope(raw_call(operation, payload)?)
}

fn raw_call(operation: &str, payload: &str) -> Result<Option<String>, Error> {
    let (op, body) = (cstring(operation)?, cstring(payload)?);
    Ok(unsafe { take(ish_core::ffi::ish_ffi_call(op.as_ptr(), body.as_ptr())) })
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime"))
}

/// The completion mask selected by Rust.
pub(crate) fn call_mask(mask: u32, allow_async: bool) -> u32 {
    ish_core::ffi::host_call_mask(mask, allow_async)
}

/// Cancels its Cancellation when dropped before `disarm`.
struct CancelOnDrop(Option<Cancellation>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            cancel.cancel();
        }
    }
}

/// An asynchronous call of a cancellable operation: `work` runs on a blocking thread under a Cancellation of its own that
/// `cancel` (when given) cancels, and that is cancelled when this future is dropped before it finished, so dropping the
/// future cancels the Rust operation exactly as `Cancellation::cancel` does.
pub(crate) async fn cancellable<T: Send + 'static>(cancel: Option<&Cancellation>, work: impl FnOnce(Option<&Cancellation>) -> Result<T, Error> + Send + 'static) -> Result<T, Error> {
    let stop = Cancellation::new();
    let unsubscribe = cancel.map(|cancel| {
        let linked = stop.clone();
        cancel.on_cancel(move || linked.cancel())
    });
    let mut on_drop = CancelOnDrop(Some(stop.clone()));
    let result = blocking(move || work(Some(&stop))).await;
    on_drop.0 = None;
    unsubscribe.into_iter().for_each(|unsubscribe| unsubscribe());
    result
}

fn unfinished(cause: crate::errors::Cause) -> Error {
    let failure = require("blocking task", "failed", None);
    Error::new(failure.message(), failure.code(), failure.failure().details.clone(), Some(cause))
}

pub(crate) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Result<T, Error> {
    tokio::task::spawn_blocking(work).await.map_err(|e| unfinished(Box::new(e))).and_then(|result| result)
}

/// The members of an object that are given: an unset member is absent on the wire, never null.
pub(crate) fn present(value: Json) -> Json {
    ish_core::ffi::wire_present(value)
}

/// A host binding for a core-owned stream cursor.
pub(crate) struct Pulls {
    operation: &'static str,
    cursor: ish_core::ffi::stream_cursor::StreamCursor,
}

impl Pulls {
    pub(crate) fn new(operation: &'static str) -> Arc<Pulls> {
        Arc::new(Pulls { operation, cursor: ish_core::ffi::stream_cursor::StreamCursor::new() })
    }

    pub(crate) fn iteration_done(&self) -> bool { self.cursor.iteration_done() }
    pub(crate) fn delivered<T>(&self, event: Option<Result<T, Error>>, open: bool) -> Option<Result<T, Error>> {
        self.cursor.delivered(event, open)
    }
    pub(crate) fn observed<T>(&self, result: &Result<Option<T>, Error>) { self.cursor.observed(result) }

    fn event<T: DeserializeOwned>(turn: Option<ish_core::ffi::stream_cursor::StreamTurn<'_>>, answer: Json) -> Result<Option<T>, Error> {
        ish_core::ffi::stream_cursor::StreamCursor::received(turn, answer)
            .map_err(decode_failed)?.map(decode).transpose()
    }

    pub(crate) fn next<T: DeserializeOwned>(&self, id: &str, cancel: Option<&Cancellation>) -> Result<Option<T>, Error> {
        let turn = settled(self.cursor.blocking_turn(cancel.map(Cancellation::token_id))).map_err(|envelope| decode_envelope(Some(envelope)).unwrap_err())?;
        let request = ish_core::ffi::stream_cursor::StreamCursor::request(id, &turn);
        let answer = match cancel {
            None => native_call(self.operation, &encode(&request)?),
            cancel => call_cancellable(self.operation, request, cancel, false),
        };
        Self::event(turn, answer?)
    }

    /// A loop's pull: the core closes the stream of a failed one (`close`) and says what the failure carries.
    pub(crate) fn loop_next<T: DeserializeOwned>(&self, id: &str, close: impl Fn() -> Result<(), Error>) -> Result<Option<T>, Error> {
        open_stream(id)?;
        let (turn, envelope) = match settled(self.cursor.blocking_turn(None)) {
            Ok(turn) => { let request = encode(&ish_core::ffi::stream_cursor::StreamCursor::request(id, &turn)); (turn, request.and_then(|request| raw_call(self.operation, &request))) }
            Err(refused) => (None, Ok(Some(refused))),
        };
        Self::event(turn, loop_answer(envelope, &close)?).inspect_err(|_| undecoded(&close))
    }

    /// The asynchronous variant of `loop_next`. A dropped future cancels the pull and closes nothing.
    pub(crate) async fn loop_next_async<T: DeserializeOwned>(&self, id: Result<String, Error>, close: impl Fn() -> Result<(), Error> + Send + 'static) -> Result<Option<T>, Error> {
        let id = id?; open_stream(&id)?;
        let turn = self.cursor.turn(None).await; let (request, operation) = (ish_core::ffi::stream_cursor::StreamCursor::request(&id, &turn), self.operation);
        let envelope = cancellable(None, move |cancel| {
            let session = Session::new(HashMap::new(), None, Vec::new());
            let payload = encode(&serde_json::json!({"operation": operation, "payload": request}))?;
            run_entry_envelope("ish_ffi_call", &payload, &session, cancel, 0, call_mask(0, true))
        })
        .await.map(Some); // a call that failed closes the stream too
        let (answer, close) = blocking(move || loop_answer(envelope, &close).map(|answer| (answer, close))).await?;
        let event = Self::event(turn, answer); if event.is_err() { blocking(move || Ok(undecoded(&close))).await?; } event
    }

    pub(crate) async fn next_async<T: DeserializeOwned>(&self, id: String, cancel: Option<Cancellation>) -> Result<Option<T>, Error> {
        let turn = self.cursor.turn(cancel.as_ref().map(Cancellation::token_id)).await;
        let (request, operation) = (ish_core::ffi::stream_cursor::StreamCursor::request(&id, &turn), self.operation);
        let answer = cancellable(cancel.as_ref(), move |cancel| call_cancellable(operation, request, cancel, true)).await?;
        Self::event(turn, answer)
    }
}

/// A loop's pull of a closed stream is refused as the core refuses every host's turn, and closes nothing.
fn open_stream(id: &str) -> Result<(), Error> { union_answer("HostStream", &serde_json::json!({"action": "live", "stream": id}).to_string()).map(drop) }

/// A loop's event that cannot be decoded: the core closes the stream, and a close that failed goes to the warnings.
fn undecoded(close: &impl Fn() -> Result<(), Error>) {
    ish_core::ffi::undecoded_event(|| close().map_err(|error| encode_report(&error)));
}

/// The data of a loop's pull, its failure as the core answers it once it closed the stream.
fn loop_answer(pulled: Result<Option<String>, Error>, close: impl FnOnce() -> Result<(), Error>) -> Result<Json, Error> {
    let envelope = match pulled { Ok(envelope) => envelope, Err(e) => Some(ish_core::ffi::failed_call(e.message(), e.code(), &e.failure().details)) };
    decode_envelope(Some(ish_core::ffi::loop_envelope(envelope.as_deref(), || close().map_err(|error| error.message().to_string()))))
}

/// Waits for a future on this thread, inside a runtime or outside one.
fn settled<F: Future>(future: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut future = std::pin::pin!(future);
    loop {
        if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut std::task::Context::from_waker(&waker)) {
            return output;
        }
        std::thread::park();
    }
}

/// The Rust core's own error for a state the host found (client closed, handler not registered, ...).
pub(crate) fn require(subject: &str, state: &str, name: Option<&str>) -> Error {
    let answer = union_answer("HostRequire", &serde_json::json!({"subject": subject, "state": state, "name": name}).to_string())
        .and_then(|answer| decode::<Failure>(answer["failure"].clone()))
        .map(from_envelope);
    match answer { Ok(error) | Err(error) => error }
}

// ---- the completion session -------------------------------------------------------------------------------

/// What a route does with one request.
pub(crate) enum Work {
    Ready(Result<Json, Error>),
    /// An asynchronous handler: the future is made only when the work is awaited, so a blocking call refuses it before invoking it.
    Pending(Box<dyn FnOnce() -> BoxFuture<Result<Json, Error>> + Send>),
}

pub(crate) type Route = Arc<dyn Fn(&str, Json, &Cancellation, u64) -> Work + Send + Sync>;

/// The handlers of one call (or of a retained session) by callback name, and what ends it.
pub(crate) struct Session {
    routes: HashMap<String, Route>,
    fallback: Option<Route>,
    pending: Mutex<HashMap<u64, Cancellation>>,
    /// The cancellation the call runs under (its token is the parent of every handler's cancellation), held until the call ends.
    call: Mutex<Option<Cancellation>>,
    done: Mutex<Option<std::sync::mpsc::Sender<String>>>,
    closed: Vec<String>,
    last_failure: Mutex<HashMap<u64, Error>>,
    cause_id: u64,
}

impl Drop for Session {
    fn drop(&mut self) {
        ish_core::ffi::c_api::host_cause_forget(self.cause_id);
    }
}

impl Session {
    pub(crate) fn new(routes: HashMap<String, Route>, fallback: Option<Route>, closed: Vec<String>) -> Arc<Session> {
        Arc::new(Session { routes, fallback, pending: Mutex::new(HashMap::new()), call: Mutex::new(None), done: Mutex::new(None), closed, last_failure: Mutex::new(HashMap::new()), cause_id: ish_core::ffi::c_api::host_cause_session_id() })
    }

    /// The pointer Rust keeps as `user_data`: one strong count, released by the terminal notice.
    pub(crate) fn user_data(self: &Arc<Self>) -> *mut c_void {
        Arc::into_raw(Arc::clone(self)) as *mut c_void
    }

    /// The call runs under `cancel`'s token (a call without one runs under none).
    pub(crate) fn run_under(&self, cancel: Option<&Cancellation>) -> u64 {
        *held(&self.call) = cancel.cloned();
        cancel.map_or(0, Cancellation::token_id)
    }

    /// The call ended: its token is no longer held here (the caller's Cancellation frees it when the caller drops it).
    pub(crate) fn end(&self) { drop(held(&self.call).take()); }

    /// Does what Rust says follows an outcome of the session's stream. Where an error is already on its way the caller `report`s this one.
    pub(crate) fn settle(&self, outcome: &str) -> Result<(), Error> {
        union_answer("StreamDisposition", &format!("\"{outcome}\"")).map(|cleanup| {
            if cleanup["end_session"] == true { self.end() }
            if cleanup["drop_causes"] == true { ish_core::ffi::c_api::host_cause_forget(self.cause_id); held(&self.last_failure).clear() }
        })
    }

    /// The error object of a failed request, for the cause of the call's error.
    pub(crate) fn failure(&self, id: u64) -> Option<Error> {
        let (found, remove) = ish_core::ffi::c_api::host_cause_take_local(self.cause_id, id);
        if !found { return None; }
        let mut failures = self.last_failure.lock().ok()?;
        if remove { failures.remove(&id) } else { failures.get(&id).cloned() }
    }
}


fn request_cancellation(session: &Session, id: u64) -> Option<Cancellation> {
    Cancellation::of_request(held(&session.call).as_ref().map_or(0, Cancellation::token_id)).map_err(|error| refuse(session, id, error)).ok()
}

#[derive(Deserialize)]
struct Notice { kind: String }

/// Rust's plan for a notice; None for one that cannot be read: the core failed its request, and nobody waits for the error.
fn notice_plan(session: &Session, id: u64, name: &str) -> Option<Notice> {
    let plan = union_answer("HostNotify", &serde_json::json!({"id": id, "name": name, "closed": session.closed}).to_string()).and_then(decode::<Notice>);
    plan.inspect_err(tell).ok()
}

pub(crate) unsafe extern "C" fn notify(id: u64, name: *const c_char, args: *const c_char, user_data: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (name, args) = (CStr::from_ptr(name).to_string_lossy().into_owned(), CStr::from_ptr(args).to_string_lossy().into_owned());
        Arc::increment_strong_count(user_data as *const Session);
        let session = Arc::from_raw(user_data as *const Session);
        let Some(plan) = notice_plan(&session, id, &name) else { return };
        if plan.kind == "request" {
            // Registered here, on Rust's thread, so a __ish_cancel notice that follows always finds the request.
            let Some(cancel) = request_cancellation(&session, id) else { return };
            let _ = session.pending.lock().map(|mut pending| pending.insert(id, cancel.clone()));
            let worker = Arc::clone(&session);
            let spawned = std::thread::Builder::new().spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve(Arc::clone(&worker), id, name, args, cancel);
                }));
                if let Err(payload) = outcome {
                    // A panicking handler failed its request, as a handler that returned an error does (Rust names the failure).
                    refuse(&worker, id, Error::new(ish_core::ffi::c_api::panic_message(&*payload), None, serde_json::Map::new(), None));
                    let _ = worker.pending.lock().map(|mut pending| pending.remove(&id));
                }
            });
            if let Err(error) = spawned {
                // No thread to serve the request: it fails now instead of never being answered.
                refuse(&session, id, Error::new(error.to_string(), None, serde_json::Map::new(), None));
                let _ = session.pending.lock().map(|mut pending| pending.remove(&id));
            }
        } else {
            control(&session, &plan.kind, args, user_data);
        }
    }));
}

/// A notice of the session itself (id 0): a cancellation request, the end of the call, or a closed notice.
unsafe fn control(session: &Session, name: &str, args: String, user_data: *mut c_void) {
    match name {
        "cancel" => read_cancel_request(session, &args),
        "done" => finish_call(session, args, user_data),
        other => control_closed(session, other, user_data),
    }
}

unsafe fn control_closed(session: &Session, kind: &str, user_data: *mut c_void) {
    if kind == "closed" { closed_notice(session, user_data); }
}

pub(crate) fn read_cancel_request(session: &Session, args: &str) {
    let id = union_answer("WireSelectedId:id", args).and_then(|value| decode::<Option<u64>>(value["key"].clone()));
    let id = id.inspect_err(tell).ok().flatten(); // a notice has no caller
    let token = id.and_then(|id| session.pending.lock().ok().and_then(|p| p.get(&id).cloned()));
    token.into_iter().for_each(|token| off_notify(Box::new(move || token.inner.listeners.cancel().into_iter().for_each(ish_core::ffi::c_api::unheard_panic))));
}

/// Runs user code a notice triggers (on-cancel callbacks, a closed hook) on a thread of its own, so Rust's notify returns at once;
/// with no thread to be had it runs here rather than not at all.
fn off_notify(action: Box<dyn FnOnce() + Send>) {
    let slot = Arc::new(Mutex::new(Some(action)));
    let worker = Arc::clone(&slot);
    let spawned = std::thread::Builder::new().spawn(move || held(&worker).take().into_iter().for_each(|action| action()));
    if spawned.is_err() {
        held(&slot).take().into_iter().for_each(|action| action());
    }
}

unsafe fn finish_call(session: &Session, args: String, user_data: *mut c_void) {
    ish_core::ffi::c_api::host_cause_retire(session.cause_id);
    session.done.lock().ok().and_then(|mut d| d.take()).iter().for_each(|tx| drop(tx.send(args.clone())));
    Arc::decrement_strong_count(user_data as *const Session);
}

unsafe fn closed_notice(session: &Session, user_data: *mut c_void) {
    ish_core::ffi::c_api::host_cause_retire(session.cause_id);
    Arc::decrement_strong_count(user_data as *const Session);
}

/// The failure report Rust parses: {"type", "message"} plus "code" and "details" for an error that has a code. Rust names an error
/// without a message by its class.
fn encode_report(error: &Error) -> String {
    let details = error.raw_details();
    ish_core::ffi::c_api::host_failure_report(&serde_json::json!({
        "message": error.message(), "fallback": format!("{}Error", error.class_name()), "code": error.code(), "details": details.as_ref().ok(), "details_unwritable": details.is_err()
    })).to_string()
}

/// What the route of `name` does with the request `args`: a malformed request or an unregistered name is Rust's error.
fn route_work(session: &Session, id: u64, name: &str, args: &str, cancel: &Cancellation) -> Work {
    let parsed = serde_json::from_str::<Json>(args).map_err(decode_failed);
    let entries: Vec<_> = session.routes.iter().collect();
    let bindings: Vec<_> = entries.iter().map(|(_, route)| *route).chain(session.fallback.iter()).collect();
    let route = union_answer("HostDispatch", &serde_json::json!({"name": name, "names": entries.iter().map(|(name, _)| name).collect::<Vec<_>>(), "fallback": session.fallback.is_some()}).to_string())
        .and_then(|choice| refused(&choice).and_then(|()| decode::<usize>(choice["index"].clone())))
        .map(|index| bindings[index]);
    match (parsed, route) {
        (Ok(value), Ok(route)) => route(name, value, cancel, id),
        (Err(e), _) | (_, Err(e)) => Work::Ready(Err(e)),
    }
}

/// The result of a request's work; None when Rust does not wait for an asynchronous handler (it ended the request): the handler is not started.
fn settle(id: u64, work: Work) -> Option<Result<Json, Error>> {
    match work {
        Work::Ready(result) => Some(result),
        Work::Pending(start) => ish_core::ffi::c_api::host_completion_accepted(ish_core::ffi::ish_ffi_callback_answers_later(id)).then(|| runtime().block_on(start())),
    }
}

fn answer(session: &Session, id: u64, result: Result<Json, Error>) {
    let sent = result.and_then(|value| encode(&value)).and_then(|text| cstring(&text)).map(|text| unsafe { ish_core::ffi::ish_ffi_callback_complete(id, text.as_ptr()) });
    sent.err().into_iter().for_each(|error| refuse(session, id, error));
}

/// Fails the request with the error's report. The error object is kept (the cause of the call's error that names the request) only while Rust
/// may name it: Rust's answer says so (0), and any other answer (a failure its requester answers itself, a request that already ended) drops it.
fn refuse(session: &Session, id: u64, error: Error) {
    let text = cstring(&encode_report(&error));
    let _ = session.last_failure.lock().map(|mut failures| failures.insert(id, error));
    ish_core::ffi::c_api::host_cause_keep(session.cause_id, id);
    let kept = text.is_ok_and(|text| ish_core::ffi::c_api::host_completion_accepted(unsafe { ish_core::ffi::ish_ffi_callback_fail(id, text.as_ptr()) }));
    if !kept && ish_core::ffi::c_api::host_cause_drop(session.cause_id, id) {
        let _ = session.last_failure.lock().map(|mut failures| failures.remove(&id));
    }
}

fn serve(session: Arc<Session>, id: u64, name: String, args: String, cancel: Cancellation) {
    if ish_core::ffi::c_api::host_completion_start(ish_core::ffi::ish_ffi_callback_on_loop(id, 0)) {
        let work = route_work(&session, id, &name, &args, &cancel);
        settle(id, work).into_iter().for_each(|result| answer(&session, id, result));
    }
    let _ = session.pending.lock().map(|mut pending| pending.remove(&id));
}

/// Start a completion entry point on a Rust thread and return the receiver of its response envelope.
pub(crate) fn spawn_entry(
    entry: &str,
    payload: &str,
    session: &Arc<Session>,
    cancel: Option<&Cancellation>,
    timeout_ms: u32,
    mask: u32,
) -> Result<std::sync::mpsc::Receiver<String>, Error> {
    let token = session.run_under(cancel);
    let (tx, rx) = std::sync::mpsc::channel();
    if let Ok(mut done) = session.done.lock() {
        *done = Some(tx);
    }
    let (entry, payload) = (cstring(entry)?, cstring(payload)?);
    let user_data = session.user_data();
    let status = unsafe {
        ish_core::ffi::ish_ffi_spawn_completion(entry.as_ptr(), payload.as_ptr(), None, Some(notify), user_data, token, timeout_ms, mask)
    };
    union_answer("HostStatus:spawn", &status.to_string()).and_then(|answer| refused(&answer)).map_err(|error| {
        unsafe { Arc::decrement_strong_count(user_data as *const Session) };
        session.end();
        error
    })?;
    Ok(rx)
}

/// Run a completion entry point to its end.
pub(crate) fn run_entry(
    entry: &str,
    payload: &str,
    session: Arc<Session>,
    cancel: Option<&Cancellation>,
    timeout_ms: u32,
    mask: u32,
) -> Result<Json, Error> {
    let envelope = run_entry_envelope(entry, payload, &session, cancel, timeout_ms, mask)?;
    decode_envelope(Some(envelope)).map_err(|error| error.with_cause(&session))
}

fn run_entry_envelope(entry: &str, payload: &str, session: &Arc<Session>, cancel: Option<&Cancellation>, timeout_ms: u32, mask: u32) -> Result<String, Error> {
    let rx = spawn_entry(entry, payload, session, cancel, timeout_ms, mask)?;
    let envelope = rx.recv().map_err(|_| host_error("native_null", None, None));
    session.end();
    envelope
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
    let result = decode_envelope(answer).and_then(|data| union_answer("OpenedHandle", &encode(&data)?).map(|_| data)); // no handle: nothing is retained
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
    /// Sends one partial text of the answer; the completion's result is the final value. A chunk Rust refuses raises `chunk_refused`.
    pub fn send(&self, text: &str) -> Result<(), Error> {
        let text = cstring(text)?;
        let status = unsafe { ish_core::ffi::ish_ffi_callback_chunk(self.id, text.as_ptr()) };
        refused(&union_answer("HostStatus:chunk", &status.to_string())?)
    }
}

pub(crate) fn json_args<T: DeserializeOwned>(value: Json) -> Result<T, Error> {
    decode(value)
}

/// A host binding to the core's handle state.
pub(crate) struct Held(ish_core::ffi::HostHandle);

/// The error of a use of a closed handle: the failure the core answers, as it is.
fn closed_handle(envelope: String) -> Error {
    match decode_envelope(Some(envelope)) {
        Ok(_) => decode_failed("a closed handle has no failure"),
        Err(refused) => refused,
    }
}

impl Held {
    pub(crate) fn unset() -> Self { Self(ish_core::ffi::HostHandle::unset()) }

    pub(crate) fn is_unset(&self) -> bool { self.0.is_unset() }

    pub(crate) fn open(id: String, response: Json, label: &'static str) -> Self {
        Self(ish_core::ffi::HostHandle::open(id, response, label))
    }

    pub(crate) fn of_subject(id: String, subject: &'static str) -> Self {
        Self(ish_core::ffi::HostHandle::of_subject(id, subject))
    }

    pub(crate) fn id(&self) -> Result<String, Error> {
        self.0.read().map(|(id, _)| id).map_err(closed_handle)
    }

    pub(crate) fn member<T: DeserializeOwned>(&self, key: &str) -> Result<T, Error> {
        self.0.read().map_err(closed_handle).and_then(|(_, response)| decode(response[key].clone()))
    }

    pub(crate) fn open_id(&self) -> Option<String> { self.0.open_id() }

    #[cfg(test)]
    pub(crate) fn answered(&self, answer: Json) { self.0.answered(answer); }

    #[allow(dead_code)]
    pub(crate) fn close_answer(&self) -> Json { self.0.close_answer() }

    pub(crate) fn close(&self) -> Result<(), Error> {
        self.0.close(|id| decode_envelope(Some(ish_core::ffi::close_held(id))))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.release(|id| {
            report(native_call(crate::ops::HANDLE_RELEASE, &serde_json::json!({"handle": id}).to_string()));
        });
    }
}


pub use ish_core::ffi::host_wire::Nulls;


/// The name of a name member whether the schema makes it required (`String`) or optional (`Option<String>`): None when it has none.
pub(crate) trait Text {
    fn name_of(&self) -> Option<String>;
}

impl Text for String {
    fn name_of(&self) -> Option<String> {
        Some(self.clone())
    }
}

impl Text for Option<String> {
    fn name_of(&self) -> Option<String> {
        self.clone()
    }
}

/// An optional binary member: base64 on the wire, `Option<Vec<u8>>` in the SDK.
#[allow(dead_code)]
pub(crate) mod serde_opt_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(value: &Option<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => serializer.serialize_str(&super::serde_bytes::encode(bytes)),
            None => serializer.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<u8>>, D::Error> {
        match Option::<String>::deserialize(deserializer)? {
            None => Ok(None),
            Some(text) => super::serde_bytes::parse(&text).map(Some).map_err(serde::de::Error::custom),
        }
    }
}


/// A class that holds a Rust handle: what a plain handle member needs to be skipped when unset and written as its handle id.
pub(crate) trait HandleLike {
    fn is_set(&self) -> bool;
    fn handle_id(&self) -> Result<String, Error>;
}

pub(crate) fn handle_unset<T: HandleLike>(value: &T) -> bool {
    !value.is_set()
}

pub(crate) fn handle_id_ser<T: HandleLike, S: serde::Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&value.handle_id().map_err(serde::ser::Error::custom)?)
}
