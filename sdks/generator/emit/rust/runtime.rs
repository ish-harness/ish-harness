//! The SDK runtime: the JSON codec, the native call, the completion session and the cancellation bridge.
//! Rust links the core in-process, so there is no library to load; everything else follows the runtime
//! description (sdks/generator/describe/runtime.json) exactly as the other five SDKs do.

use crate::errors::{decode_failed, encode_failed, host_error, Error};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_void, CStr, CString};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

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
    /// The id of the Rust token this cancellation owns, released when the last clone is dropped.
    token: u64,
    /// The tokens a handler's cancellation also reads: the token of the call it serves.
    parents: Vec<u64>,
    state: Mutex<CancellationState>,
    cv: Condvar,
}

struct CancellationState {
    cancelled: bool,
    next_id: u64,
    callbacks: BTreeMap<u64, Box<dyn FnOnce() + Send>>,
}

/// The lock of a mutex; a panic elsewhere never poisons it for the cancellation.
pub(crate) fn held<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    relocked(lock.lock())
}

fn relocked<G>(result: Result<G, std::sync::PoisonError<G>>) -> G {
    match result {
        Ok(state) => state,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl Default for CancellationInner {
    fn default() -> Self {
        Self {
            token: ish_core::ffi::ish_ffi_cancellation_token_create(),
            parents: Vec::new(),
            state: Mutex::new(CancellationState {
                cancelled: false,
                next_id: 0,
                callbacks: BTreeMap::new(),
            }),
            cv: Condvar::new(),
        }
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
    pub(crate) fn of_request(call: u64) -> Self {
        Self {
            inner: Arc::new(CancellationInner {
                token: ish_core::ffi::ish_ffi_cancellation_token_create(),
                parents: vec![call],
                state: Mutex::new(CancellationState { cancelled: false, next_id: 0, callbacks: BTreeMap::new() }),
                cv: Condvar::new(),
            }),
        }
    }

    /// The id of the Rust token this cancellation owns: a call given the cancellation runs under it.
    pub(crate) fn token_id(&self) -> u64 {
        self.inner.token
    }

    /// Cancels this token, waking any waiters and invoking registered `on_cancel` callbacks once.
    pub fn cancel(&self) {
        // The Rust token is cancelled first: a waiter the notification wakes reads its state from Rust and must find it cancelled.
        ish_core::ffi::ish_ffi_cancellation_token_cancel_id(self.inner.token);
        let callbacks = {
            let mut state = held(&self.inner.state);
            if state.cancelled {
                return;
            }
            state.cancelled = true;
            self.inner.cv.notify_all();
            std::mem::take(&mut state.callbacks)
        };
        for (_, cb) in callbacks {
            cb();
        }
    }

    /// Whether the Rust token of this cancellation (or, for a handler's, of its call) is cancelled: the state is read from Rust.
    pub fn is_cancelled(&self) -> bool {
        let cancelled = |id: u64| ish_core::ffi::ish_ffi_cancellation_token_is_cancelled_id(id) != 0;
        cancelled(self.inner.token) || self.inner.parents.iter().any(|id| cancelled(*id))
    }

    /// Blocks until cancelled or `timeout` seconds elapse (no timeout: the longest wait); returns whether it was cancelled. Rust decides how long
    /// the wait lasts (`ish_ffi_union_variant("WaitTimeout", ..)`): a negative or non-finite timeout is its invalid_argument error and a timeout
    /// beyond the longest delay a host timer accepts waits that long.
    pub fn wait(&self, timeout: Option<f64>) -> Result<bool, Error> {
        let limit = std::time::Duration::from_millis(wait_milliseconds(timeout)?);
        if self.is_cancelled() {
            return Ok(true); // read once: the call may end meanwhile
        }
        let state = held(&self.inner.state);
        drop(relocked(self.inner.cv.wait_timeout_while(state, limit, |state| !state.cancelled)));
        Ok(self.is_cancelled())
    }

    /// Registers a callback to run when cancelled (or immediately if already cancelled) and returns an unsubscribe handle.
    pub fn on_cancel(&self, cb: impl FnOnce() + Send + 'static) -> Box<dyn FnOnce() + Send> {
        let id = {
            let mut state = held(&self.inner.state);
            if state.cancelled || self.is_cancelled() {
                drop(state);
                cb();
                None
            } else {
                let id = state.next_id;
                state.next_id += 1;
                state.callbacks.insert(id, Box::new(cb));
                Some(id)
            }
        };
        let inner = Arc::clone(&self.inner);
        Box::new(move || {
            if let Some(id) = id {
                let mut state = held(&inner.state);
                state.callbacks.remove(&id);
            }
        })
    }
}

const NON_FINITE: [(&str, &str); 3] = [
    ("\"\\u0000ish:NaN\\u0000\"", "NaN"),
    ("\"\\u0000ish:+Inf\\u0000\"", "Infinity"),
    ("\"\\u0000ish:-Inf\\u0000\"", "-Infinity"),
];

/// A non-finite number is sent as the bare token JSON cannot hold (NaN, Infinity): Rust decides it is not a number.
fn marked<S: serde::Serializer>(value: f64, serializer: S) -> Result<S::Ok, S::Error> {
    let marks = [
        (value.is_nan(), "\u{0}ish:NaN\u{0}"),
        (value == f64::INFINITY, "\u{0}ish:+Inf\u{0}"),
        (value == f64::NEG_INFINITY, "\u{0}ish:-Inf\u{0}"),
    ];
    match marks.iter().find(|(hit, _)| *hit) {
        Some((_, mark)) => serializer.serialize_str(mark),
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
        std::fmt::Debug::fmt(&redacted(&serde_json::to_value(self.0).unwrap_or(Json::Null)), f)
    }
}

fn redacted(value: &Json) -> Json {
    match value {
        Json::Object(members) => members.keys().map(|key| (key.clone(), Json::from("%%REDACTED%%"))).collect::<serde_json::Map<_, _>>().into(),
        Json::Array(items) => items.iter().map(redacted_item).collect::<Vec<_>>().into(),
        _ => redacted_scalar(value),
    }
}

fn redacted_scalar(value: &Json) -> Json {
    match value {
        Json::Null => Json::Null,
        Json::String(text) if text.is_empty() => value.clone(),
        _ => Json::from("%%REDACTED%%"),
    }
}

fn redacted_item(item: &Json) -> Json {
    // a name-value pair shows its name; any other object (a provider entry) shows its keys
    match item {
        Json::Object(pair) if pair.contains_key("value") => serde_json::json!({"name": pair.get("name"), "value": "%%REDACTED%%"}),
        _ => redacted(item),
    }
}

/// A plain member left out of the JSON when it is empty or zero: the checks `skip_serializing_if` names.
pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

pub(crate) fn is_zero(value: &i64) -> bool {
    *value == 0
}

pub(crate) fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

/// Binary members: base64 (standard alphabet, padded) on the wire, bytes in the SDK (rule 27).
#[allow(dead_code)]
pub(crate) mod serde_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    use base64::{engine::general_purpose::STANDARD, Engine};

    pub(crate) fn encode(data: &[u8]) -> String {
        STANDARD.encode(data)
    }

    pub(crate) fn parse(text: &str) -> Result<Vec<u8>, base64::DecodeError> {
        STANDARD.decode(text)
    }

    pub(crate) fn serialize<S: Serializer>(value: &Vec<u8>, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&encode(value))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        match Option::<String>::deserialize(deserializer)? {
            None => Ok(Vec::new()),
            Some(text) => parse(&text).map_err(serde::de::Error::custom),
        }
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
    write_bounded(value, &mut written)?;
    let mut text = String::from_utf8(written).map_err(encode_failed)?;
    for (mark, token) in NON_FINITE {
        if text.contains(mark) {
            text = text.replace(mark, token);
        }
    }
    Ok(text)
}

/// Puts an option value the host holds into a request layer when it holds one.
pub(crate) fn offer<T: Serialize>(layer: &mut serde_json::Map<String, Json>, key: &str, value: &Option<T>) -> Result<(), Error> {
    if let Some(value) = value {
        layer.insert(key.to_string(), encode_value(value)?);
    }
    Ok(())
}

/// Puts a plain value the host holds into a request layer unless it is its type's default ("not set").
pub(crate) fn offer_plain<T: Serialize + Default>(layer: &mut serde_json::Map<String, Json>, key: &str, value: &T) -> Result<(), Error> {
    if !is_default(value) {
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
    (!is_default(value))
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

/// Registers one tool on a server (`op`; Rust keeps the catalog) and serves it under the handler name Rust answers: the object keeps the handler of
/// the registration Rust says was added, and a later call serves that kept handler.
pub(crate) fn register_tool(
    nodes: &std::sync::Mutex<std::collections::BTreeMap<String, crate::handlers::ToolHandler>>,
    registration: &Json,
    op: &str,
    handler: crate::handlers::ToolHandler,
    served: (&mut Vec<String>, &mut std::collections::HashMap<String, Route>),
) -> Result<(), Error> {
    let answer = native_call(op, &encode(registration)?)?;
    let malformed = || host_error("envelope_malformed", None, None);
    let name = answer.get("handler").and_then(Json::as_str).ok_or_else(malformed)?.to_string();
    let added = answer.get("added").and_then(Json::as_bool).ok_or_else(malformed)?;
    served.0.push(name.clone());
    if added {
        keep_node(nodes, name.clone(), handler);
    }
    if let Some(kept) = stored(nodes).remove(&name) {
        served.1.insert(name, kept.route());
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
pub(crate) fn run_handlers(operation: &str, mut payload: Json, register: &str, names: Vec<String>, routes: HashMap<String, Route>, cancel: Option<&Cancellation>, allow_async: bool) -> Result<Json, Error> {
    payload[register] = serde_json::json!(names);
    run_entry_call("ish_ffi_call_with_completion_handlers", serde_json::json!({"operation": operation, "payload": payload}), None, routes, cancel, allow_async, 0)
}

/// Runs one completion entry point with the handlers given (a route per callback name, an optional fallback).
pub(crate) fn run_entry_call(entry: &str, payload: Json, fallback: Option<Route>, routes: HashMap<String, Route>, cancel: Option<&Cancellation>, allow_async: bool, mask: u32) -> Result<Json, Error> {
    let session = Session::new(routes, fallback, allow_async, Vec::new());
    run_entry(entry, &encode(&payload)?, session, cancel, 0, call_mask(mask, allow_async))
}

/// The handle a creating call answered.
pub(crate) fn handle_in(response: &Json) -> Result<String, Error> {
    handle_of(response.get("handle").and_then(Json::as_str).map(str::to_string))
}

pub(crate) fn encode_value<T: Serialize + ?Sized>(value: &T) -> Result<Json, Error> {
    write_bounded(value, std::io::sink())?; // to_value itself follows a value as deep as it goes
    serde_json::to_value(value).map_err(encode_failed)
}

fn write_bounded<T: Serialize + ?Sized>(value: &T, writer: impl std::io::Write) -> Result<(), Error> {
    serde::Serializer::serialize_some(&mut serde_json::Serializer::with_formatter(writer, BoundedText::default()), value).map_err(encode_failed)
}

/// The containers a value may nest (runtime.json json_codec.max_depth).
const MAX_DEPTH: usize = %%MAX_DEPTH%%;

/// Writes compact JSON and stops at the first container past `MAX_DEPTH` (`encode_failed`), so no value is followed deeper than that.
#[derive(Default)]
struct BoundedText(usize);

impl BoundedText {
    fn open<W: ?Sized + std::io::Write>(&mut self, writer: &mut W, bracket: &[u8]) -> std::io::Result<()> {
        self.0 += 1;
        (self.0 <= MAX_DEPTH).then_some(()).ok_or(std::io::ErrorKind::InvalidData)?;
        writer.write_all(bracket)
    }

    fn close<W: ?Sized + std::io::Write>(&mut self, writer: &mut W, bracket: &[u8]) -> std::io::Result<()> {
        self.0 -= 1;
        writer.write_all(bracket)
    }
}

impl serde_json::ser::Formatter for BoundedText {
    fn begin_array<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.open(writer, b"[")
    }

    fn end_array<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.close(writer, b"]")
    }

    fn begin_object<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.open(writer, b"{")
    }

    fn end_object<W: ?Sized + std::io::Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.close(writer, b"}")
    }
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

/// The `subagent_name` of a subagent request Rust sent, when it is a string.
pub(crate) fn subagent_name(args: &Json) -> Option<String> {
    // proven: callback-args
    args["subagent_name"].as_str().map(str::to_string)
}

/// The `hook` of a persistence request Rust sent, when it is a string.
pub(crate) fn persistence_hook(args: &Json) -> Option<String> {
    // proven: callback-args
    args["hook"].as_str().map(str::to_string)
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
struct Head {
    ok: bool,
}

#[derive(Deserialize)]
struct Success {
    data: Option<Json>,
}

#[derive(Deserialize)]
struct Failure {
    error: String,
    code: String,
    details: serde_json::Map<String, Json>,
}

/// The answer of a native call: Rust normalises it (`ish_ffi_envelope_normalize`), so `{"ok": true, "data"}` is the data and
/// anything else the typed error of its code and details.
pub(crate) fn decode_envelope(text: Option<String>) -> Result<Json, Error> {
    let raw = text.and_then(|text| CString::new(text).ok());
    let answer = unsafe { take(ish_core::ffi::c_api::ish_ffi_envelope_normalize(raw.as_ref().map_or(std::ptr::null(), |raw| raw.as_ptr()))) };
    let text = answer.ok_or_else(|| host_error("native_null", None, None))?;
    let malformed = |cause: serde_json::Error| host_error("envelope_malformed", None, Some(Box::new(cause)));
    if serde_json::from_str::<Head>(&text).map_err(malformed)?.ok {
        let success: Success = serde_json::from_str(&text).map_err(malformed)?;
        return Ok(success.data.unwrap_or(Json::Null));
    }
    let failure: Failure = serde_json::from_str(&text).map_err(malformed)?;
    Err(from_envelope(failure))
}

/// The handle a creating call answered: Rust's answer carries it; an answer without one is the catalogue's `no_handle`.
pub(crate) fn handle_of(handle: Option<String>) -> Result<String, Error> {
    handle.ok_or_else(|| host_error("no_handle", None, None))
}

/// The typed error of a failure envelope.
fn from_envelope(failure: Failure) -> Error {
    Error::new(failure.error, Some(&failure.code), failure.details, None)
}

/// The milliseconds a wait for `timeout` seconds lasts: Rust's answer (`ish_ffi_union_variant("WaitTimeout", ..)`), or its invalid_argument error.
pub(crate) fn wait_milliseconds(timeout: Option<f64>) -> Result<u64, Error> {
    #[derive(Serialize)]
    struct Seconds(#[serde(with = "serde_opt_f64")] Option<f64>);
    #[derive(Deserialize)]
    struct Limit {
        milliseconds: u64,
    }
    let (union, value) = (cstring("WaitTimeout")?, cstring(&encode(&Seconds(timeout))?)?);
    let data = decode_envelope(unsafe { take(ish_core::ffi::c_api::ish_ffi_union_variant(union.as_ptr(), value.as_ptr())) })?;
    decode::<Limit>(data).map(|limit| limit.milliseconds)
}

pub(crate) fn native_call(operation: &str, payload: &str) -> Result<Json, Error> {
    let (op, body) = (cstring(operation)?, cstring(payload)?);
    decode_envelope(unsafe { take(ish_core::ffi::ish_ffi_call(op.as_ptr(), body.as_ptr())) })
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime"))
}

/// The `handlers` bit of a blocking call (the runtime description's blocking call mask): Rust then serves its handlers one at a time.
pub(crate) const BLOCKING_CALL_MASK: u32 = %%BLOCKING_CALL_MASK%%;

/// The mask of a call: `mask`, plus the blocking bit when the call is the blocking form (not `allow_async`).
pub(crate) fn call_mask(mask: u32, allow_async: bool) -> u32 {
    if allow_async {
        mask
    } else {
        mask | BLOCKING_CALL_MASK
    }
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

fn unfinished(cause: Option<crate::errors::Cause>) -> Error {
    let state = serde_json::Map::from_iter([("subject".to_string(), Json::from("blocking task")), ("state".to_string(), Json::from("failed"))]);
    host_error("state_unexpected", Some(state), cause)
}

pub(crate) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Result<T, Error> {
    tokio::task::spawn_blocking(work).await.map_err(|e| unfinished(Some(Box::new(e)))).and_then(|result| result)
}

/// The members of an object that are given: an unset member is absent on the wire, never null.
pub(crate) fn present(value: Json) -> Json {
    match value {
        Json::Object(members) => Json::Object(members.into_iter().filter(|(_, member)| !member.is_null()).collect()),
        other => other,
    }
}

/// The pulls of one stream: one at a time, in the order they were made, each naming in `after` the last event handed out, which is what the
/// core needs to answer the event behind it (and the same event again after a pull whose answer reached nobody).
pub(crate) struct Pulls {
    operation: &'static str,
    after: tokio::sync::Mutex<Option<u64>>,
}

/// The core's answer to a pull, its event not decoded yet.
#[derive(Deserialize)]
struct Pulled {
    event: Option<Json>,
    sequence: Option<u64>,
}

/// The turn of a pull, with the last event handed out.
type Turn<'a> = tokio::sync::MutexGuard<'a, Option<u64>>;

impl Pulls {
    pub(crate) fn new(operation: &'static str) -> Arc<Pulls> {
        Arc::new(Pulls { operation, after: tokio::sync::Mutex::new(None) })
    }

    /// The turn of a pull; none when its cancellation fires first (the core then refuses the pull).
    async fn turn(&self, cancel: Option<&Cancellation>) -> Option<Turn<'_>> {
        let (fire, fired) = tokio::sync::oneshot::channel::<()>();
        let unlink = cancel.map(|cancel| cancel.on_cancel(move || {
            let _ = fire.send(());
        }));
        let fired = async {
            // Without a cancellation nothing fires.
            if fired.await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        // `select` polls the turn first.
        let turn = match futures::future::select(Box::pin(self.after.lock()), Box::pin(fired)).await {
            futures::future::Either::Left((turn, _)) => Some(turn),
            futures::future::Either::Right(_) => None,
        };
        unlink.into_iter().for_each(|unlink| unlink());
        turn
    }

    fn request(id: &str, turn: &Option<Turn<'_>>) -> Json {
        present(serde_json::json!({"stream": id, "after": turn.as_ref().and_then(|after| **after)}))
    }

    /// The event of an answer; none at the end. It is handed out even when it cannot be decoded: its error is raised once, and the next pull
    /// goes on behind it.
    fn event<T: DeserializeOwned>(turn: Option<Turn<'_>>, answer: Json) -> Result<Option<T>, Error> {
        let Pulled { event, sequence } = decode(answer)?;
        turn.into_iter().for_each(|mut after| *after = sequence);
        event.map(decode).transpose()
    }

    pub(crate) fn next<T: DeserializeOwned>(&self, id: &str, cancel: Option<&Cancellation>) -> Result<Option<T>, Error> {
        let turn = settled(self.turn(cancel));
        let request = Pulls::request(id, &turn);
        let answer = match cancel {
            None => native_call(self.operation, &encode(&request)?),
            cancel => call_cancellable(self.operation, request, cancel, false),
        };
        Pulls::event(turn, answer?)
    }

    pub(crate) async fn next_async<T: DeserializeOwned>(&self, id: String, cancel: Option<Cancellation>) -> Result<Option<T>, Error> {
        let turn = self.turn(cancel.as_ref()).await;
        let (operation, request) = (self.operation, Pulls::request(&id, &turn));
        let answer = cancellable(cancel.as_ref(), move |cancel| call_cancellable(operation, request, cancel, true)).await?;
        Pulls::event(turn, answer)
    }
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
    let mut payload = serde_json::json!({"subject": subject, "state": state});
    if let Some(name) = name {
        payload["name"] = Json::String(name.to_string());
    }
    match native_call(crate::ops::HOST_STATE_REQUIRE, &payload.to_string()) {
        Err(error) => error,
        Ok(_) => {
            let mut details = serde_json::Map::new();
            details.insert("subject".to_string(), Json::String(subject.to_string()));
            details.insert("state".to_string(), Json::String(state.to_string()));
            host_error("state_unexpected", Some(details), None)
        }
    }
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
    allow_async: bool,
    done: Mutex<Option<std::sync::mpsc::Sender<String>>>,
    closed: Vec<String>,
    on_closed: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    last_failure: Mutex<HashMap<u64, Error>>,
}

impl Session {
    pub(crate) fn new(routes: HashMap<String, Route>, fallback: Option<Route>, allow_async: bool, closed: Vec<String>) -> Arc<Session> {
        Arc::new(Session { routes, fallback, pending: Mutex::new(HashMap::new()), call: Mutex::new(None), allow_async, done: Mutex::new(None), closed, on_closed: Mutex::new(None), last_failure: Mutex::new(HashMap::new()) })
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

    /// The call runs under `cancel`'s token (a call without one runs under none).
    pub(crate) fn run_under(&self, cancel: Option<&Cancellation>) -> u64 {
        *held(&self.call) = cancel.cloned();
        cancel.map_or(0, Cancellation::token_id)
    }

    /// The call ended: its token is no longer held here (the caller's Cancellation frees it when the caller drops it).
    pub(crate) fn end(&self) {
        drop(held(&self.call).take());
    }

    fn call_token(&self) -> u64 {
        held(&self.call).as_ref().map_or(0, Cancellation::token_id)
    }

    /// The error object of a failed request, for the cause of the call's error.
    pub(crate) fn failure(&self, id: u64) -> Option<Error> {
        self.last_failure.lock().ok()?.remove(&id)
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

pub(crate) unsafe extern "C" fn notify(id: u64, name: *const c_char, args: *const c_char, user_data: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (name, args) = (CStr::from_ptr(name).to_string_lossy().into_owned(), CStr::from_ptr(args).to_string_lossy().into_owned());
        Arc::increment_strong_count(user_data as *const Session);
        let session = Arc::from_raw(user_data as *const Session);
        if id != 0 {
            // Registered here, on Rust's thread, so a __ish_cancel notice that follows always finds the request.
            let cancel = Cancellation::of_request(session.call_token());
            let _ = session.pending.lock().map(|mut pending| pending.insert(id, cancel.clone()));
            let worker = Arc::clone(&session);
            let spawned = std::thread::Builder::new().spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve(Arc::clone(&worker), id, name, args, cancel);
                }));
                if let Err(payload) = outcome {
                    // A panicking handler failed its request, as a handler that returned an error does (Rust names the failure).
                    refuse(&worker, id, Error::new(panic_message(&*payload), None, serde_json::Map::new(), None));
                    let _ = worker.pending.lock().map(|mut pending| pending.remove(&id));
                }
            });
            if let Err(error) = spawned {
                // No thread to serve the request: it fails now instead of never being answered.
                refuse(&session, id, Error::new(error.to_string(), None, serde_json::Map::new(), None));
                let _ = session.pending.lock().map(|mut pending| pending.remove(&id));
            }
        } else {
            control(&session, &name, args, user_data);
        }
    }));
}

/// A notice of the session itself (id 0): a cancellation request, the end of the call, or a closed notice.
unsafe fn control(session: &Session, name: &str, args: String, user_data: *mut c_void) {
    match name {
        "__ish_cancel" => read_cancel_request(session, &args),
        "__ish_done" => finish_call(session, args, user_data),
        other => closed_notice(session, other, user_data),
    }
}

fn read_cancel_request(session: &Session, args: &str) {
    // proven: callback-args
    let id = serde_json::from_str::<Json>(args).ok().and_then(|v| v["id"].as_u64());
    let token = id.and_then(|id| session.pending.lock().ok().and_then(|p| p.get(&id).cloned()));
    token.into_iter().for_each(|token| off_notify(Box::new(move || token.cancel())));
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
    let sender = session.done.lock().ok().and_then(|mut d| d.take());
    sender.iter().for_each(|tx| drop(tx.send(args.clone())));
    Arc::decrement_strong_count(user_data as *const Session);
}

unsafe fn closed_notice(session: &Session, name: &str, user_data: *mut c_void) {
    if session.closed.iter().any(|n| n == name) {
        let action = session.on_closed.lock().ok().and_then(|mut a| a.take());
        action.into_iter().for_each(off_notify);
        Arc::decrement_strong_count(user_data as *const Session)
    }
}

/// The failure report Rust parses: {"type", "message"} plus "code" and "details" for an error that has a code.
fn encode_report(error: &Error) -> String {
    let mut report = serde_json::json!({"type": error.class_name(), "message": error.message()});
    if let Some(code) = error.code() {
        report["code"] = Json::from(code);
        report["details"] = Json::Object(error.raw_details().clone());
    }
    report.to_string()
}

/// What the route of `name` does with the request `args`: a malformed request or an unregistered name is Rust's error.
fn route_work(session: &Session, id: u64, name: &str, args: &str, cancel: &Cancellation) -> Work {
    let parsed = serde_json::from_str::<Json>(args).map_err(decode_failed);
    let route = session.routes.get(name).or(session.fallback.as_ref()).ok_or_else(|| require("handler", "not_registered", Some(name)));
    match (parsed, route) {
        (Ok(value), Ok(route)) => route(name, value, cancel, id),
        (Err(e), _) | (_, Err(e)) => Work::Ready(Err(e)),
    }
}

/// Runs `Work` to completion (awaiting `Work::Pending` on the Tokio runtime).
pub(crate) fn run_work(work: Work) {
    match work {
        Work::Ready(_) => {}
        Work::Pending(start) => {
            let _ = runtime().block_on(start());
        }
    }
}

/// The result of a request's work; None when an asynchronous handler was refused (the call is answered by Rust).
fn settle(session: &Session, id: u64, work: Work) -> Option<Result<Json, Error>> {
    match work {
        Work::Ready(result) => Some(result),
        Work::Pending(start) if session.allow_async => Some(runtime().block_on(start())),
        Work::Pending(_) => {
            ish_core::ffi::ish_ffi_callback_reject_async(id);
            None
        }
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
    let kept = text.is_ok_and(|text| unsafe { ish_core::ffi::ish_ffi_callback_fail(id, text.as_ptr()) } == 0);
    if !kept {
        session.failure(id);
    }
}

fn serve(session: Arc<Session>, id: u64, name: String, args: String, cancel: Cancellation) {
    // 2: Rust gave it up while this thread started, so its function is not started.
    if ish_core::ffi::ish_ffi_callback_on_loop(id, 0) != 2 {
        let work = route_work(&session, id, &name, &args, &cancel);
        settle(&session, id, work).into_iter().for_each(|result| answer(&session, id, result));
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
    (status == 0).then_some(rx).ok_or_else(|| {
        unsafe { Arc::decrement_strong_count(user_data as *const Session) };
        session.end();
        let mut details = serde_json::Map::new();
        details.insert("status".to_string(), Json::from(status));
        host_error("spawn_failed", Some(details), None)
    })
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
    let rx = spawn_entry(entry, payload, &session, cancel, timeout_ms, mask)?;
    let envelope = rx.recv().map_err(|_| host_error("native_null", None, None));
    session.end();
    decode_envelope(Some(envelope?)).map_err(|error| error.with_cause(&session))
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
    let result = decode_envelope(answer);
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
        if status == 0 {
            return Ok(());
        }
        let details = serde_json::Map::from_iter([("status".to_string(), Json::from(status))]);
        Err(host_error("chunk_refused", Some(details), None))
    }
}

pub(crate) fn json_args<T: DeserializeOwned>(value: Json) -> Result<T, Error> {
    decode(value)
}

enum HeldState {
    Open(String, Json),
    Closed,
}

/// The handle of an object: made when the object is constructed (the creator already ran), closed by `close` or, as the finalizer, released to Rust when the last clone is dropped (Rust closes it once nothing in the core uses it).
pub(crate) struct Held {
    label: Option<&'static str>,
    subject: &'static str,
    unset: bool,
    state: Mutex<HeldState>,
    /// What Rust answered to `close`; null before it.
    pub(crate) answer: Mutex<Json>,
}

impl Held {
    /// The placeholder of a handle member nobody set (a class's `Default`): it names no object and is never used.
    pub(crate) fn unset() -> Held {
        Held { label: None, subject: "handle", unset: true, state: Mutex::new(HeldState::Closed), answer: Mutex::new(Json::Null) }
    }

    pub(crate) fn is_unset(&self) -> bool {
        self.unset
    }

    /// A handle that exists: the id the creator answered and its response (`Json::Null` for an object a call returned).
    pub(crate) fn open(id: String, response: Json, label: &'static str) -> Held {
        Held { label: Some(label), subject: "handle", unset: false, state: Mutex::new(HeldState::Open(id, response)), answer: Mutex::new(Json::Null) }
    }

    /// A handle that already exists, worded by its own subject when closed (a stream is `stream_closed`, not `handle_closed`).
    pub(crate) fn of_subject(id: String, subject: &'static str) -> Held {
        Held { label: None, subject, unset: false, state: Mutex::new(HeldState::Open(id, Json::Null)), answer: Mutex::new(Json::Null) }
    }

    fn read(&self) -> Result<(String, Json), Error> {
        match &*held(&self.state) {
            HeldState::Open(id, response) => Ok((id.clone(), response.clone())),
            HeldState::Closed => Err(require(self.subject, "closed", self.label)),
        }
    }

    /// The handle id; a closed object fails with Rust's closed error.
    pub(crate) fn id(&self) -> Result<String, Error> {
        self.read().map(|(id, _)| id)
    }

    /// The creator's response (null for an object a call returned).
    pub(crate) fn response(&self) -> Result<Json, Error> {
        self.read().map(|(_, response)| response)
    }

    /// The handle id when the handle is open (no error is made for a closed one).
    pub(crate) fn open_id(&self) -> Option<String> {
        match &*held(&self.state) {
            HeldState::Open(id, _) => Some(id.clone()),
            HeldState::Closed => None,
        }
    }

    #[allow(dead_code)] // read by the classes whose description names a member of the close answer
    pub(crate) fn close_answer(&self) -> Json {
        held(&self.answer).clone()
    }

    /// Closes the handle at once. Idempotent; later uses fail with Rust's `handle_closed` error.
    pub(crate) fn close(&self) -> Result<(), Error> {
        // The lock is released before the native call: a close may wait for handlers that use this same object (they find it closed).
        let state = std::mem::replace(&mut *held(&self.state), HeldState::Closed);
        match state {
            HeldState::Open(id, _) => {
                let answer = native_call(crate::ops::HANDLE_CLOSE, &serde_json::json!({"handle": id}).to_string())?;
                *held(&self.answer) = answer;
                Ok(())
            }
            HeldState::Closed => Ok(()),
        }
    }
}

/// The result of `work`; the handle is closed once it returned or failed, and its own error wins over an error of the close.
/// When only the close fails, `discard` closes what the work made: nobody gets it.
pub(crate) fn closing<T>(handle: &Held, work: impl FnOnce() -> Result<T, Error>, discard: impl FnOnce(&T)) -> Result<T, Error> {
    let result = work();
    let closed = handle.close();
    let made = result?;
    closed.inspect_err(|_| discard(&made))?;
    Ok(made)
}

impl Drop for Held {
    /// The finalizer: no object of this SDK refers to the handle any more; Rust closes it now, or when the last core user of it ends.
    fn drop(&mut self) {
        let state = std::mem::replace(&mut *held(&self.state), HeldState::Closed);
        if let HeldState::Open(id, _) = state {
            let _ = native_call(crate::ops::HANDLE_RELEASE, &serde_json::json!({"handle": id}).to_string());
        }
    }
}


/// The known members Rust sent as an explicit `null`: a value decoded from Rust writes them back as `null`; a member that was absent stays absent.
#[derive(Clone, Debug, Default)]
pub struct Nulls(Vec<&'static str>);

impl PartialEq for Nulls {
    fn eq(&self, _: &Nulls) -> bool {
        true
    }
}

impl Nulls {
    /// No member was sent as null.
    pub(crate) fn none() -> Nulls {
        Nulls(Vec::new())
    }

    pub(crate) fn of(raw: &Json, known: &[&'static str]) -> Nulls {
        Nulls(known.iter().copied().filter(|key| raw.get(*key).is_some_and(Json::is_null)).collect())
    }

    pub(crate) fn write(&self, value: &mut Json) {
        if let Json::Object(members) = value {
            for key in &self.0 {
                members.entry(*key).or_insert(Json::Null);
            }
        }
    }
}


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

/// Whether a member holds its type's default value, written as nothing: a plain member of a type (a value that is its default is "not set").
pub(crate) fn is_default<T: Serialize + Default>(value: &T) -> bool {
    matches!((serde_json::to_value(value), serde_json::to_value(T::default())), (Ok(a), Ok(b)) if a == b)
}
