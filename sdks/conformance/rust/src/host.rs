//! The Rust runner's glue over the generated `ish-harness` SDK: one shared client, the typed call of an operation from
//! a JSON payload (`dispatch.rs`, generated), the coded error shape every probe reads and the host handlers (tools,
//! host model, lifecycle, policy decision) every agent probe builds from a plain closure.

use ish_harness::errors::Error;
use ish_harness::types::{
    AgentRunRequest, HostModelRequest, LifecycleRequest, ModelResponse, StreamEvent,
};
use ish_harness::Cancellation;
use ish_harness::{Agent, AsyncSubagent, AsyncTool, Subagent, Tool};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// An SDK error as the probes read it: Rust's message, code and details, and the host error that caused it.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct InvokeError {
    pub message: String,
    pub code: Option<String>,
    pub details: Option<Value>,
    pub cause: Option<String>,
}

impl InvokeError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            details: None,
            cause: None,
        }
    }

    pub fn from_error(error: &Error) -> Self {
        Self {
            message: error.message().to_string(),
            code: error.code().map(str::to_string),
            details: Some(Value::Object(raw_details(error)))
                .filter(|details| details.as_object().is_none_or(|o| !o.is_empty())),
            cause: error.cause().map(|cause| cause.to_string()),
        }
    }
}

impl From<Error> for InvokeError {
    fn from(error: Error) -> Self {
        InvokeError::from_error(&error)
    }
}

pub fn typed<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|e| {
        Error::new(
            e.to_string(),
            Some("invalid_argument"),
            serde_json::Map::new(),
            None,
        )
    })
}

pub fn to_json<T: Serialize>(value: T) -> Result<Value, Error> {
    serde_json::to_value(value)
        .map_err(|e| Error::new(e.to_string(), None, serde_json::Map::new(), None))
}

// ---- the native bridge (the runner reaches the core in-process, as the other runners reach it through their loader) ----------

fn decode_envelope(text: Option<String>) -> Result<Value, Error> {
    use std::ffi::{CStr, CString};
    let raw = text.and_then(|text| CString::new(text).ok());
    let answer = unsafe {
        let out = ish_core::ffi::c_api::ish_ffi_envelope_normalize(
            raw.as_ref().map_or(std::ptr::null(), |raw| raw.as_ptr()),
        );
        if out.is_null() {
            None
        } else {
            let owned = CStr::from_ptr(out).to_string_lossy().into_owned();
            ish_core::ffi::ish_ffi_free(out);
            Some(owned)
        }
    };
    let text = answer.ok_or_else(|| {
        Error::new(
            "native answered null",
            Some("native_null"),
            serde_json::Map::new(),
            None,
        )
    })?;
    let answer: Value = serde_json::from_str(&text).map_err(|error| {
        Error::new(
            error.to_string(),
            Some("envelope_malformed"),
            serde_json::Map::new(),
            None,
        )
    })?;
    if answer["ok"].as_bool() == Some(true) {
        return Ok(answer.get("data").cloned().unwrap_or(Value::Null));
    }
    Err(Error::new(
        answer["error"].as_str().unwrap_or_default(),
        answer["code"].as_str(),
        answer["details"].as_object().cloned().unwrap_or_default(),
        None,
    ))
}

/// The payload as the text Rust reads: a non-finite number travels as the bare token JSON cannot hold (a string only this runner writes).
fn encode_text(payload: &Value) -> String {
    let mut text = payload.to_string();
    text = text.replace("\"$runner:NaN\"", "NaN");
    text
}

/// One call of the native bridge with a JSON payload: Rust's answer as JSON, or its typed error.
pub fn native(operation: &str, payload: &Value) -> Result<Value, Error> {
    use std::ffi::CString;
    #[cfg(test)]
    if let Some(answer) = members::ECHO.with(|echo| echo.borrow().clone()) {
        return Ok(answer);
    }
    let nul = |_| {
        Error::new(
            "nul byte in a native argument",
            Some("nul_byte"),
            serde_json::Map::new(),
            None,
        )
    };
    let (op, body) = (
        CString::new(operation).map_err(nul)?,
        CString::new(encode_text(payload)).map_err(nul)?,
    );
    let answer = unsafe {
        let out = ish_core::ffi::ish_ffi_call(op.as_ptr(), body.as_ptr());
        if out.is_null() {
            None
        } else {
            let owned = std::ffi::CStr::from_ptr(out).to_string_lossy().into_owned();
            ish_core::ffi::ish_ffi_free(out);
            Some(owned)
        }
    };
    decode_envelope(answer)
}

/// The refusal of a run's payload that is no object: Rust's reading of it as the request's members, as Python's runner reads it.
pub fn refused_as_request(payload: &Value) -> Result<Value, Error> {
    use std::ffi::CString;
    let input = json!({"type": {"k": "map", "of": {"k": "json"}}, "value": payload});
    let text = CString::new(encode_text(&input)).expect("JSON holds no nul byte");
    let answer = unsafe {
        let out =
            ish_core::ffi::c_api::ish_ffi_union_variant(c"WireDecode".as_ptr(), text.as_ptr());
        (!out.is_null()).then(|| {
            let owned = std::ffi::CStr::from_ptr(out).to_string_lossy().into_owned();
            ish_core::ffi::ish_ffi_free(out);
            owned
        })
    };
    decode_envelope(answer)
}

/// Answers a reserved callback for which the run has no host function: Rust's not-registered failure, as Python's runner gives.
unsafe fn unregistered(id: u64, args: *const std::ffi::c_char, field: &str, subject: &str) {
    use std::ffi::{CStr, CString};
    let arguments: Value =
        serde_json::from_slice(CStr::from_ptr(args).to_bytes()).unwrap_or(Value::Null);
    let asked = json!({"field": field, "subject": subject, "names": [], "arguments": arguments});
    let union = CString::new("HostSelected").expect("name");
    let asked = CString::new(asked.to_string()).expect("value");
    let out = ish_core::ffi::c_api::ish_ffi_union_variant(union.as_ptr(), asked.as_ptr());
    let answer = (!out.is_null()).then(|| {
        let owned = CStr::from_ptr(out).to_string_lossy().into_owned();
        ish_core::ffi::ish_ffi_free(out);
        owned
    });
    let Err(error) = decode_envelope(answer) else {
        return;
    };
    let report = json!({"type": "IshError", "message": error.message(), "code": error.code(), "details": raw_details(&error)});
    let report = CString::new(report.to_string()).expect("JSON holds no nul byte");
    ish_core::ffi::c_api::ish_ffi_callback_fail(id, report.as_ptr());
}

/// One run through the completion entry point of a request Rust composed, with no host function: Rust's response.
pub fn run_composed(request: &Value) -> Result<Value, Error> {
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::sync::mpsc;
    unsafe extern "C" fn notify(
        id: u64,
        name: *const c_char,
        args: *const c_char,
        done: *mut c_void,
    ) {
        match CStr::from_ptr(name).to_bytes() {
            b"__ish_done" => {
                let done = Box::from_raw(done as *mut mpsc::Sender<String>);
                let _ = done.send(CStr::from_ptr(args).to_string_lossy().into_owned());
            }
            b"__ish_host_persistence" => unregistered(id, args, "hook", "host_persistence"),
            b"__ish_host_subagent" => unregistered(id, args, "subagent_name", "subagent"),
            _ => {}
        }
    }
    let payload = CString::new(encode_text(request)).expect("JSON holds no nul byte");
    let (done, answered_) = mpsc::channel::<String>();
    let status = unsafe {
        ish_core::ffi::ish_ffi_spawn_completion(
            c"ish_ffi_agent_run_completion_v2".as_ptr(),
            payload.as_ptr(),
            None,
            Some(notify),
            Box::into_raw(Box::new(done)) as *mut c_void,
            0,
            0,
            1 << 31,
        )
    };
    assert_eq!(status, 0, "the run did not start");
    decode_envelope(Some(answered_.recv().expect("the end of the run")))
}

/// Whether the request may leave `value` out of the member the description calls `field`: JSON null is no value, the SDK fills
/// the member itself (handle ids, registered handler names, objects given as such), or the member is plain (its zero or empty value
/// is not set and reads as none).
fn omitted(field: &Value, value: &Value) -> bool {
    value.is_null()
        || field["render"] == "filled"
        || field["type"]["k"] == "class"
        || field["type"]["of"]["k"] == "class"
        || (field["render"] == "plain"
            && field["empty_is_a_value"] != true
            && (*value == false
                || *value == 0
                || *value == ""
                || *value == json!([])
                || *value == json!({})))
}

/// The SDK fills the member itself (handle ids, registered handler names, objects given as such): the class writes it.
fn filled(field: &Value) -> bool {
    field["render"] == "filled"
        || field["type"]["k"] == "class"
        || field["type"]["of"]["k"] == "class"
}

/// Checks that `sent` has every member of `given`, at any depth, where it was, and adds to it the members the SDK fills itself;
/// `kind` is the description's type of them. A declared member left out that may not be is the error; `as_written` names a member
/// of the payload that the request cannot hold.
fn whole(
    api: &Value,
    kind: &str,
    given: &Value,
    sent: &mut Value,
    at: &str,
    refused: bool,
    as_written: &mut Option<String>,
) -> Result<(), String> {
    if let (Value::Array(given), Value::Array(sent)) = (given, &mut *sent) {
        if given.len() != sent.len() {
            return Err(at.to_string());
        }
        for (index, value) in given.iter().enumerate() {
            let at = format!("{at}[{index}]");
            whole(api, kind, value, &mut sent[index], &at, refused, as_written)?;
        }
    }
    let (Value::Object(given), Value::Object(sent)) = (given, sent) else {
        return Ok(());
    };
    let fields = fields(api, kind);
    // The rule for a required member the payload leaves out: sdks/conformance/README.md, "The typed send".
    for field in &fields {
        let name = field["key"].as_str().unwrap_or_default();
        if refused
            && field["required"] == true
            && field["render"] != "filled"
            && sent.get(name).is_some_and(|held| !held.is_null())
            && given.get(name).is_none_or(Value::is_null)
        {
            *as_written = Some(format!("{at}.{name}"));
        }
    }
    for (key, value) in given {
        let field = fields
            .iter()
            .copied()
            .find(|field| field["key"] == key.as_str())
            .unwrap_or(&Value::Null);
        let of = field["type"]["name"]
            .as_str()
            .or_else(|| field["type"]["of"]["name"].as_str())
            .unwrap_or_default();
        let at = format!("{at}.{key}");
        match sent.get_mut(key) {
            Some(found) => whole(api, of, value, found, &at, refused, as_written)?,
            None if filled(field) => {
                sent.insert(key.clone(), value.clone());
            }
            None if omitted(field, value) => {
                if refused {
                    *as_written = Some(at);
                }
            }
            None if field.is_null() && !api["types"][kind].is_null() => *as_written = Some(at),
            None => return Err(at),
        }
    }
    Ok(())
}

/// The members a type declares; those of a union are its variants'.
fn fields<'a>(api: &'a Value, kind: &str) -> Vec<&'a Value> {
    let kind = &api["types"][kind];
    let mut out: Vec<&Value> = kind["fields"].as_array().into_iter().flatten().collect();
    for variant in kind["variants"].as_array().into_iter().flatten() {
        out.extend(fields(api, variant.as_str().unwrap_or_default()));
    }
    out
}

/// Why a typed call did not answer. Only a request that cannot hold the payload, found before anything is sent, lets a step
/// send the payload as written.
pub enum Failed {
    Unholdable(Error),
    Sent(Error),
}

impl From<Error> for Failed {
    fn from(error: Error) -> Self {
        Failed::Sent(error)
    }
}

impl From<Failed> for Error {
    fn from(failed: Failed) -> Self {
        match failed {
            Failed::Unholdable(error) | Failed::Sent(error) => error,
        }
    }
}

/// The building of a request, everything before the send: only that may find the payload unholdable.
pub fn built<T>(request: Result<T, Error>) -> Result<T, Failed> {
    request.map_err(|error| match error.code() {
        Some("decode_failed") => Failed::Unholdable(error),
        _ => Failed::Sent(error),
    })
}

/// Rust's answer as the SDK's response type reads it. One it cannot read fails the run: no expected error answers for it.
pub fn answered<R: DeserializeOwned + Serialize>(operation: &str, answer: &Value) -> R {
    let typed = from_json(answer.clone()).unwrap_or_else(|error| {
        panic!("the response type of {operation} cannot read the answer: {error}")
    });
    #[cfg(test)]
    members::READ.with(|read| *read.borrow_mut() = to_json(&typed).ok());
    typed
}

/// What goes to Rust for `payload`: `typed`, the typed JSON, with the members the SDK fills itself from the payload, which is
/// what the SDK's class writes. It goes through the same native call the generated method makes, because the request type has no
/// member for those. A payload the request cannot hold (a name its type does not declare, and a value the step wants refused:
/// `refused`) is `decode_failed`; a declared member it loses fails the run.
pub fn sent(
    operation: &str,
    payload: &Value,
    mut typed: Value,
    refused: bool,
) -> Result<Value, Error> {
    let api = api();
    let kind = api["operation_methods"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|method| method["op"] == operation)
        .and_then(|method| method["request"].as_str())
        .unwrap_or_default();
    checked(operation, kind, payload, &mut typed, refused)?;
    Ok(typed)
}

/// Checks `typed`, the typed JSON of a request of `kind`, against its payload.
fn checked(
    operation: &str,
    kind: &str,
    payload: &Value,
    typed: &mut Value,
    refused: bool,
) -> Result<(), Error> {
    let mut as_written = None;
    whole(api(), kind, payload, typed, "", refused, &mut as_written).unwrap_or_else(|member| {
        panic!("the typed request of {operation} loses the declared member `{member}`")
    });
    match as_written {
        None => Ok(()),
        Some(member) => Err(Error::new(
            format!(
                "the typed request of {operation} does not hold `{member}` as the payload has it"
            ),
            Some("decode_failed"),
            serde_json::Map::new(),
            None,
        )),
    }
}

fn api() -> &'static Value {
    static API: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    API.get_or_init(|| {
        serde_json::from_str(include_str!("../../../generator/describe/api.json"))
            .expect("api.json")
    })
}

// An `agent.run` step goes the way Python's runner sends it. Python's Agent takes the options it has, whatever their values, and
// every other payload is written to Rust itself; a typed SDK takes an option only when its value has the member's type. On the
// wire the two are one, so a payload that is not surely held by the typed request is written as it is.

/// The type of the member Python's Agent takes as the run option of this wire key.
fn run_option(key: &str) -> Option<&'static Value> {
    if [
        "tools",
        "workflows",
        "host_subagents",
        "host_persistence",
        "user_prompt",
    ]
    .contains(&key)
    {
        return None;
    }
    let fields = api()["types"]["AgentRunRequest"]["fields"].as_array()?;
    let field = fields.iter().find(|field| field["key"] == key)?;
    Some(&field["type"])
}

/// Python's truth of a JSON value.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(members) => !members.is_empty(),
    }
}

/// Whether Python's Agent takes the run: the prompt is text, every other member is an option, and there is no descriptor.
pub fn expressible(payload: &serde_json::Map<String, Value>) -> bool {
    payload.iter().all(|(key, value)| match key.as_str() {
        "user_prompt" => value.is_string(),
        "tools" | "workflows" => !truthy(value),
        key => run_option(key).is_some(),
    })
}

/// The members of an expressible run that are set: Python's Agent leaves a null option unset.
pub fn run_members(payload: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let mut members = payload.clone();
    members.retain(|key, value| !value.is_null() && key != "tools" && key != "workflows");
    members
}

/// Whether the typed request surely holds the payload.
pub fn held_run(payload: &Value) -> bool {
    payload.as_object().is_some_and(|payload| {
        expressible(payload)
            && run_members(payload).iter().all(|(key, value)| {
                key == "user_prompt" || run_option(key).is_some_and(|kind| fits(kind, value))
            })
    })
}

fn fits(kind: &Value, value: &Value) -> bool {
    // A typed SDK may leave an empty text or list out.
    if value == "" || value.as_array().is_some_and(Vec::is_empty) {
        return false;
    }
    match kind["k"].as_str().unwrap_or_default() {
        "json" => true,
        "string" | "class" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_u64().is_some(),
        "number" => value.is_number(),
        "json_object" => value.is_object(),
        "list" => value
            .as_array()
            .is_some_and(|items| items.iter().all(|item| fits(&kind["of"], item))),
        "map" => value
            .as_object()
            .is_some_and(|members| members.values().all(|member| fits(&kind["of"], member))),
        "type" => fits_type(kind["name"].as_str().unwrap_or_default(), value),
        _ => false,
    }
}

fn fits_type(name: &str, value: &Value) -> bool {
    let described = &api()["types"][name];
    if value.is_string() {
        return !described["string_shorthand"].is_null()
            || described["values"]
                .as_array()
                .is_some_and(|values| values.iter().any(|one| &one["value"] == value));
    }
    let Some(object) = value.as_object() else {
        return false;
    };
    match described["kind"].as_str() {
        Some("union") => described["variants"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|variant| {
                described["guards"][*variant]
                    .as_object()
                    .is_some_and(|guard| {
                        !guard.is_empty()
                            && guard.iter().all(|(tag, wanted)| {
                                wanted.as_array().is_some_and(|wanted| {
                                    object.get(tag).is_some_and(|tag| wanted.contains(tag))
                                })
                            })
                    })
            })
            .is_some_and(|variant| fits_type(variant, value)),
        Some("struct") => {
            let mut known = 0;
            for field in described["fields"].as_array().into_iter().flatten() {
                match object.get(field["key"].as_str().unwrap_or_default()) {
                    Some(member) if !member.is_null() && fits(&field["type"], member) => known += 1,
                    Some(_) => return false,
                    None if field["required"] == true => return false,
                    None => {}
                }
            }
            known == object.len()
        }
        _ => false,
    }
}

/// A value of the SDK's type from JSON Rust sent.
pub fn from_json<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|e| {
        Error::new(
            e.to_string(),
            Some("decode_failed"),
            serde_json::Map::new(),
            None,
        )
    })
}

/// The milliseconds Rust decides a wait of `timeout` seconds lasts (`ish_ffi_union_variant("WaitTimeout", ..)`), or its invalid_argument error.
pub fn wait_milliseconds(timeout: Option<f64>) -> Result<u64, Error> {
    use std::ffi::{CStr, CString};
    let (union, value) = (
        CString::new("WaitTimeout").expect("name"),
        CString::new(json!(timeout).to_string()).expect("value"),
    );
    let answer = unsafe {
        let out = ish_core::ffi::c_api::ish_ffi_union_variant(union.as_ptr(), value.as_ptr());
        if out.is_null() {
            None
        } else {
            let owned = CStr::from_ptr(out).to_string_lossy().into_owned();
            ish_core::ffi::ish_ffi_free(out);
            Some(owned)
        }
    };
    let data = decode_envelope(answer)?;
    Ok(data["milliseconds"].as_u64().unwrap_or(0))
}

/// The typed call of one operation: the payload becomes the SDK's request type, the typed response comes back as JSON.
pub fn call(operation: &str, payload: Value) -> Result<Value, Error> {
    Ok(invoke_step(operation, payload, false)?)
}

/// `call` for an operation step of a case: `refused` says that the step wants an error.
pub fn invoke_step(operation: &str, payload: Value, refused: bool) -> Result<Value, Failed> {
    let operation = if matches!(
        operation,
        "mcp.transport.close" | "events.durable_mailbox.close"
    ) {
        "handle.close"
    } else {
        operation
    };
    match crate::dispatch::call(operation, payload.clone(), refused) {
        Some(answer) => answer,
        None if operation == "agent.run" => {
            built(agent_request(payload.clone()))?;
            Ok(run_agent(payload, AgentHandlers::default(), None)?)
        }
        None => Ok(crate::dispatch::raw(operation, &payload)?),
    }
}

pub fn invoke(operation: &str, payload: Value) -> Result<Value, InvokeError> {
    call(operation, payload).map_err(InvokeError::from)
}

/// The raw details of an error; a reading Rust refuses shows as `{"refused": code}`, never as no details.
pub fn raw_details(error: &Error) -> serde_json::Map<String, Value> {
    error.raw_details().unwrap_or_else(|refused| {
        serde_json::Map::from_iter([("refused".to_string(), json!(refused.code()))])
    })
}

/// `{"ok": true, "data"}` or the error envelope of a call, for the probes that read a whole envelope.
pub fn envelope(result: Result<Value, Error>) -> Value {
    match result {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(error) => {
            let mut out = json!({"ok": false, "error": error.message(), "code": error.code()});
            let details = raw_details(&error);
            if !details.is_empty() {
                out["details"] = Value::Object(details);
            }
            out
        }
    }
}

/// The envelope of one typed operation call.
pub fn call_envelope(operation: &str, payload: Value) -> Value {
    envelope(call(operation, payload))
}

/// The typed agent request of a JSON payload.
///
/// The objects a request holds are not members of its JSON form (Rust fills their handles): the handle members of the payload become the
/// class objects over those handles, set through the request's builder methods and kept alive for the process (the runner owns the handles).
pub fn agent_request(request: Value) -> Result<AgentRunRequest, Error> {
    use ish_harness::conformance as held;
    fn keep<T: Clone>(object: T) -> T {
        std::mem::forget(object.clone());
        object
    }
    let handle = |key: &str| request.get(key).and_then(Value::as_str).map(str::to_string);
    // The members the request holds as values (not as JSON) are set below: left in the JSON they would be taken for extra members.
    let mut plain = request.clone();
    if let Some(members) = plain.as_object_mut() {
        for key in [
            "tools",
            "workflows",
            "subagents",
            "blob_table_handle",
            "object_table_handle",
            "persistence_handle",
            "data_policy_handle",
            "secret_masker_handle",
            "skill_catalog_handle",
            "context_handle",
            "memory_handle",
            "sandbox_handle",
            "plan_handle",
            "event_bus_handle",
            "mcp_client_handles",
        ] {
            members.remove(key);
        }
    }
    // A handle is text: the request cannot hold anything else.
    for (key, value) in request.as_object().into_iter().flatten() {
        if key.ends_with("_handle") && !value.is_null() {
            from_json::<String>(value.clone())?;
        }
    }
    let mut built: AgentRunRequest = from_json(plain.clone())?;
    checked(
        "agent.run",
        "AgentRunRequest",
        &plain,
        &mut to_json(&built)?,
        false,
    )?;
    // The tools, workflows and subagents of a request are values of its own types (their JSON form carries no host function).
    for descriptor in request["tools"].as_array().into_iter().flatten() {
        built
            .tools
            .get_or_insert_with(Vec::new)
            .push(from_json(descriptor.clone())?);
    }
    for descriptor in request["workflows"].as_array().into_iter().flatten() {
        built
            .workflows
            .get_or_insert_with(Vec::new)
            .push(from_json(descriptor.clone())?);
    }
    // The Rust-run children (wire key `subagents`) are `SubagentDefinition` values on `subagent_definitions`; the host-run ones come from the
    // handlers.
    built.subagent_definitions = match request["subagents"].as_array() {
        Some(given) => Some(
            given
                .iter()
                .cloned()
                .map(from_json)
                .collect::<Result<_, _>>()?,
        ),
        None => None,
    };
    if let Some(h) = handle("blob_table_handle") {
        built = built.blob_table(keep(held::attach_blob_table(h)));
    }
    if let Some(h) = handle("object_table_handle") {
        built = built.object_table(keep(held::attach_object_table(h)));
    }
    if let Some(h) = handle("persistence_handle") {
        built = built.persistence(keep(held::attach_persistence(h)));
    }
    if let Some(h) = handle("data_policy_handle") {
        built = built.data_policy(keep(held::attach_data_policy(h)));
    }
    if let Some(h) = handle("secret_masker_handle") {
        built = built.secret_masker(keep(held::attach_secret_masker(h)));
    }
    if let Some(h) = handle("skill_catalog_handle") {
        built = built.skills(keep(held::attach_skills(h)));
    }
    if let Some(h) = handle("context_handle") {
        built = built.context(keep(held::attach_context(h)));
    }
    if let Some(h) = handle("memory_handle") {
        built = built.memory(keep(held::attach_memory(h)));
    }
    if let Some(h) = handle("sandbox_handle") {
        built = built.sandbox(keep(held::attach_sandbox(h)));
    }
    if let Some(h) = handle("plan_handle") {
        built = built.plan(keep(held::attach_plan(h)));
    }
    if let Some(h) = handle("event_bus_handle") {
        built = built.event_bus(keep(held::attach_event_bus(h)));
    }
    if let Some(handles) = request.get("mcp_client_handles").and_then(Value::as_array) {
        built = built.mcp_clients(
            handles
                .iter()
                .filter_map(Value::as_str)
                .map(|h| keep(held::attach_mcp_client(h)))
                .collect::<Vec<_>>(),
        );
    }
    Ok(built)
}

// ---- host handlers of a run (runner-owned; the run is built through the public `Agent` and its builder methods) ------------

type BlockingFn =
    Arc<dyn Fn(String, Value, Option<&Cancellation>) -> Result<Value, Error> + Send + Sync>;
type BoxedFuture = Pin<Box<dyn Future<Output = Result<Value, Error>> + Send>>;
type AsyncFn = Arc<dyn Fn(String, Value, Option<&Cancellation>) -> BoxedFuture + Send + Sync>;

/// A host function of a tool, workflow step, subagent or MCP handler: blocking, or asynchronous (refused by a blocking call).
#[derive(Clone)]
pub enum ToolHandler {
    Blocking(BlockingFn),
    Async(AsyncFn),
}

impl ToolHandler {
    pub fn blocking<F>(run: F) -> Self
    where
        F: Fn(String, Value, Option<&Cancellation>) -> Result<Value, Error> + Send + Sync + 'static,
    {
        ToolHandler::Blocking(Arc::new(run))
    }

    pub fn asynchronous<F, Fut>(run: F) -> Self
    where
        F: Fn(String, Value, Option<&Cancellation>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, Error>> + Send + 'static,
    {
        ToolHandler::Async(Arc::new(move |name, args, cancel| {
            Box::pin(run(name, args, cancel))
        }))
    }
}

/// A host event sink of a stream: the event in, an error ends the run.
#[derive(Clone)]
pub struct StreamHandler(Arc<dyn Fn(StreamEvent) -> Result<(), Error> + Send + Sync>);

impl StreamHandler {
    pub fn blocking<F>(run: F) -> Self
    where
        F: Fn(StreamEvent, Option<&Cancellation>) -> Result<(), Error> + Send + Sync + 'static,
    {
        StreamHandler(Arc::new(move |event| run(event, None)))
    }
}

type JsonFn = Arc<dyn Fn(Value) -> Result<Value, Error> + Send + Sync>;

/// A host model, lifecycle hook or policy decision: the request as JSON in, the answer as JSON out.
#[derive(Clone)]
pub struct ModelHandler(JsonFn);
#[derive(Clone)]
pub struct LifecycleHandler(JsonFn);
#[derive(Clone)]
pub struct PolicyDecisionHandler(JsonFn);

/// A host tool, workflow or subagent of a run: its descriptor as the runner holds it and the function that serves it.
pub struct HostTool {
    pub descriptor: Value,
    pub handler: ToolHandler,
}

/// The host handlers of one run.
#[derive(Default)]
pub struct AgentHandlers {
    pub tools: Vec<HostTool>,
    pub workflows: Vec<HostTool>,
    pub host_subagents: Vec<HostTool>,
    pub stream: Option<StreamHandler>,
    pub lifecycle: Option<LifecycleHandler>,
    pub model: Option<ModelHandler>,
    pub policy_decision: Option<PolicyDecisionHandler>,
}

fn tool_from(name: &str, descriptor: Value, handler: &ToolHandler) -> Result<Tool, Error> {
    let described: Tool = if descriptor.is_null() {
        Tool::default()
    } else {
        typed(descriptor)?
    };
    let mut built = match handler.clone() {
        ToolHandler::Blocking(run) => {
            let key = name.to_string();
            Tool::new(name, "", "", move |args, cancel| {
                run(key.clone(), Value::Object(args), Some(&cancel))
            })
        }
        ToolHandler::Async(run) => {
            let key = name.to_string();
            AsyncTool::new(name, "", "", move |args, cancel| {
                run(key.clone(), Value::Object(args), Some(&cancel))
            })
        }
    };
    built.name = described.name;
    built.description = described.description;
    built.parameters = described.parameters;
    built.operation = described.operation;
    built.schema = described.schema;
    built.base_payload = described.base_payload;
    built.arguments_field = described.arguments_field;
    built.requires_approval = described.requires_approval;
    built.secret_inputs = described.secret_inputs;
    built.raw_handles = described.raw_handles;
    built.exposed_to_model = described.exposed_to_model;
    built.read_only = described.read_only;
    built.return_direct = described.return_direct;
    built.parallel_safe = described.parallel_safe;
    built.mutates = described.mutates;
    built.staged = described.staged;
    built.unfoldable = described.unfoldable;
    built.unfold_strategy = described.unfold_strategy;
    built.requires_skill = described.requires_skill;
    built.skills = described.skills;
    built.result_text_field = described.result_text_field;
    built.entity_type = described.entity_type;
    built.output_schema = described.output_schema;
    built.input_schema = described.input_schema;
    Ok(built)
}

fn subagent_from(name: &str, descriptor: Value, handler: &ToolHandler) -> Result<Subagent, Error> {
    let described: Subagent = if descriptor.is_null() {
        Subagent::default()
    } else {
        typed(descriptor)?
    };
    let mut built = match handler.clone() {
        ToolHandler::Blocking(run) => {
            let key = name.to_string();
            Subagent::new(name, "", move |args, cancel| {
                run(key.clone(), Value::Object(args), Some(&cancel))
            })
        }
        ToolHandler::Async(run) => {
            let key = name.to_string();
            AsyncSubagent::new(name, "", move |args, cancel| {
                run(key.clone(), Value::Object(args), Some(&cancel))
            })
        }
    };
    built.name = described.name;
    built.description = described.description;
    built.return_direct = described.return_direct;
    built.requires_approval = described.requires_approval;
    Ok(built)
}

/// A tool served by `handler`.
pub fn tool(name: &str, handler: ToolHandler) -> Tool {
    tool_from(name, Value::Null, &handler)
        .map(|tool| tool.name(name))
        .expect("tool")
}

/// A subagent served by `handler`.
pub fn subagent(name: &str, handler: ToolHandler) -> Subagent {
    subagent_from(name, Value::Null, &handler)
        .map(|subagent| subagent.name(name))
        .expect("subagent")
}

/// The function a request's handler member takes (`engine`, `status_lookup`, `fallback`): the handler's name is the member's. An
/// asynchronous handler has no such form in the public API (its members take blocking functions).
pub fn function_of(
    handler: &ToolHandler,
    name: &str,
) -> impl Fn(serde_json::Map<String, Value>, Cancellation) -> Result<Value, Error> + Send + Sync + 'static
{
    let (handler, name) = (handler.clone(), name.to_string());
    move |args, cancel| match &handler {
        ToolHandler::Blocking(run) => run(name.clone(), Value::Object(args), Some(&cancel)),
        ToolHandler::Async(_) => Err(Error::new(
            "an asynchronous handler cannot be set through the public request members",
            Some("invalid_argument"),
            serde_json::Map::new(),
            None,
        )),
    }
}

fn descriptor_name(descriptor: &Value) -> String {
    descriptor["name"].as_str().unwrap_or_default().to_string()
}

/// The agent a run goes through: the handlers become the agent's host values and its builder methods; what the JSON request
/// holds (its members and descriptors) stays the per-run request.
fn agent_of(request: &mut AgentRunRequest, handlers: AgentHandlers) -> Result<Agent, Error> {
    let mut agent = Agent::new();
    for host in handlers.tools {
        let name = descriptor_name(&host.descriptor);
        request.tools.get_or_insert_with(Vec::new).push(tool_from(
            &name,
            host.descriptor,
            &host.handler,
        )?);
    }
    for host in handlers.workflows {
        let name = descriptor_name(&host.descriptor);
        request
            .workflows
            .get_or_insert_with(Vec::new)
            .push(tool_from(&name, host.descriptor, &host.handler)?);
    }
    for host in handlers.host_subagents {
        let name = descriptor_name(&host.descriptor);
        request
            .subagents
            .get_or_insert_with(Vec::new)
            .push(subagent_from(&name, host.descriptor, &host.handler)?);
    }
    if let Some(StreamHandler(run)) = handlers.stream {
        agent = agent.on_event(move |event| run(event));
    }
    if let Some(LifecycleHandler(run)) = handlers.lifecycle {
        agent = agent.on_lifecycle(move |request: LifecycleRequest| run(to_json(&request)?));
    }
    if let Some(ModelHandler(run)) = handlers.model {
        agent = agent.model_handler(move |request: HostModelRequest, _chunks| {
            typed::<ModelResponse>(run(to_json(&request)?)?)
        });
    }
    if let Some(PolicyDecisionHandler(run)) = handlers.policy_decision {
        agent = agent.policy_handler(move |request| run(request));
    }
    Ok(agent)
}

/// One agent run with the handlers given; the typed response as JSON.
pub fn run_agent(
    request: Value,
    handlers: AgentHandlers,
    cancel: Option<&Cancellation>,
) -> Result<Value, Error> {
    let mut request = agent_request(request)?;
    let agent = agent_of(&mut request, handlers)?;
    request.cancellation = cancel.cloned();
    let prompt = std::mem::take(&mut request.user_prompt); // the prompt is the run's own argument, never also a per-run option
    to_json(agent.run_with(prompt, request)?)
}

/// One agent run through the asynchronous form of the call (a blocking call serves its handlers one at a time).
pub fn run_agent_async(request: Value, handlers: AgentHandlers) -> Result<Value, Error> {
    let mut request = agent_request(request)?;
    let agent = agent_of(&mut request, handlers)?;
    let prompt = std::mem::take(&mut request.user_prompt); // the prompt is the run's own argument, never also a per-run option
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    to_json(runtime.block_on(agent.run_with_async(prompt, request))?)
}

/// One agent stream with the handlers given.
pub fn open_stream(
    request: Value,
    handlers: AgentHandlers,
    cancel: Option<&Cancellation>,
) -> Result<ish_harness::AgentStream, Error> {
    let mut request = agent_request(request)?;
    let agent = agent_of(&mut request, handlers)?;
    request.cancellation = cancel.cloned();
    let prompt = std::mem::take(&mut request.user_prompt); // the prompt is the run's own argument, never also a per-run option
    agent.stream_with(prompt, request)
}

/// One streamed agent run: `on_event` sees every event as it is pulled; the run's response (null after an early stop).
pub fn stream_agent(
    request: Value,
    handlers: AgentHandlers,
    cancel: Option<&Cancellation>,
    mut on_event: impl FnMut(Value),
) -> Result<Value, Error> {
    let stream = open_stream(request, handlers, cancel)?;
    let mut failure = None;
    loop {
        match stream.next() {
            Ok(Some(event)) => on_event(serde_json::to_value(&event).expect("stream event")),
            Ok(None) => break,
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    let result = stream.result();
    let closed = stream.close();
    if let Some(error) = failure {
        return Err(error);
    }
    closed?;
    match result {
        Ok(response)
            if to_json(&response)? == to_json(ish_harness::types::AgentRunResponse::default())? =>
        {
            Ok(Value::Null)
        }
        Ok(response) => to_json(response),
        Err(error) if error.code() == Some("stream_not_finished") => Ok(Value::Null),
        Err(error) => Err(error),
    }
}

// ---- handlers from plain closures -------------------------------------------------------------------------------

/// A blocking host handler (tool, workflow step, subagent, MCP handler, ...): name and arguments in, a JSON value out.
pub fn tool_handler<F>(handler: F) -> ToolHandler
where
    F: Fn(&str, &Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    ToolHandler::blocking(move |name, args, _cancel| handler(&name, &args))
}

/// A host model: the request as JSON in, the response as JSON out.
pub fn model_handler<F>(handler: F) -> ModelHandler
where
    F: Fn(Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    ModelHandler(Arc::new(handler))
}

/// A host lifecycle hook: the request as JSON in, the replacement context (null: none) out.
pub fn lifecycle_handler<F>(handler: F) -> LifecycleHandler
where
    F: Fn(Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    LifecycleHandler(Arc::new(handler))
}

/// A host policy decision: the request as JSON in, the decision out.
pub fn policy_handler<F>(handler: F) -> PolicyDecisionHandler
where
    F: Fn(Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    PolicyDecisionHandler(Arc::new(handler))
}

/// Moves the host tools (descriptors without an `operation`) and the host subagents out of the request into the
/// handlers; the SDK composes `registered_tools` and the callback order from them.
pub fn host_primitives(
    request: &mut Value,
    handlers: &mut AgentHandlers,
    tool: &ToolHandler,
    subagent: &ToolHandler,
) -> Result<(), Error> {
    let Some(object) = request.as_object_mut() else {
        return Ok(());
    };
    if let Some(Value::Array(tools)) = object.get_mut("tools") {
        let mut kept = Vec::new();
        for descriptor in std::mem::take(tools) {
            if descriptor.get("operation").is_some_and(|op| !op.is_null()) {
                kept.push(descriptor);
            } else {
                handlers.tools.push(HostTool {
                    descriptor,
                    handler: tool.clone(),
                });
            }
        }
        *tools = kept;
    }
    // The request's `workflows` descriptors become host workflows, each served by the same handler.
    if let Some(Value::Array(workflows)) = object.remove("workflows") {
        for descriptor in workflows {
            handlers.workflows.push(HostTool {
                descriptor,
                handler: tool.clone(),
            });
        }
    }
    if let Some(Value::Array(subagents)) = object.remove("host_subagents") {
        for descriptor in subagents {
            handlers.host_subagents.push(HostTool {
                descriptor,
                handler: subagent.clone(),
            });
        }
    }
    object.remove("registered_tools");
    Ok(())
}

/// A persistence store whose records the host stores: `options` are the connector's request members.
pub fn connect_store<F>(options: Value, function: F) -> Result<ish_harness::Persistence, Error>
where
    F: Fn(Value) -> Result<Value, Error> + Send + Sync + 'static,
{
    let mut store = ish_harness::PersistenceOptions::new();
    if !options["mode"].is_null() {
        store = store.mode(typed::<ish_harness::types::WalMode>(
            options["mode"].clone(),
        )?);
    }
    if let Some(capacity) = options["capacity"].as_i64() {
        store = store.capacity(capacity);
    }
    if !options["overflow_policy"].is_null() {
        store = store.overflow_policy(typed::<ish_harness::types::WalOverflowPolicy>(
            options["overflow_policy"].clone(),
        )?);
    }
    if let Some(flag) = options["workflow_adapter"].as_bool() {
        store = store.workflow_adapter(flag);
    }
    if let Some(flag) = options["scan_mode"].as_bool() {
        store = store.scan_mode(flag);
    }
    if !options["connector_methods"].is_null() {
        store = store.connector_methods(typed::<Vec<ish_harness::types::StorageMethod>>(
            options["connector_methods"].clone(),
        )?);
    }
    let store =
        ish_harness::Persistence::new(store.storage(
            move |request: ish_harness::types::StorageRequest| function(to_json(&request)?),
        ))?;
    ish_harness::conformance::handle_of_persistence(&store)?;
    Ok(store)
}

// ---- an in-memory host storage connector ------------------------------------------------------------------------

/// A host-owned record map served as a persistence storage connector (the connector bridge of every SDK).
#[derive(Clone, Default)]
pub struct MemoryConnector {
    rows: std::sync::Arc<parking_lot::Mutex<std::collections::HashMap<(String, String), Value>>>,
}

fn compare_values(left: Option<&Value>, right: Option<&Value>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(Value::Number(a)), Some(Value::Number(b))) => a
            .as_f64()
            .partial_cmp(&b.as_f64())
            .unwrap_or(Ordering::Equal),
        (Some(Value::String(a)), Some(Value::String(b))) => a.cmp(b),
        (Some(a), Some(b)) => a.to_string().cmp(&b.to_string()),
    }
}

impl MemoryConnector {
    pub fn get(&self, collection: &str, key: &str) -> Option<Value> {
        self.rows
            .lock()
            .get(&(collection.to_string(), key.to_string()))
            .cloned()
    }

    pub fn put(&self, collection: &str, key: &str, record: Value) {
        self.rows
            .lock()
            .insert((collection.to_string(), key.to_string()), record);
    }

    fn all(&self, collection: &str) -> Vec<Value> {
        self.rows
            .lock()
            .iter()
            .filter(|((name, _), _)| name == collection)
            .map(|(_, value)| value.clone())
            .collect()
    }

    /// The storage function of this connector, as `connect_store` takes it.
    pub fn function(&self) -> impl Fn(Value) -> Result<Value, Error> + Send + Sync + 'static {
        let this = self.clone();
        move |request| this.serve(&request)
    }

    fn serve(&self, request: &Value) -> Result<Value, Error> {
        let collection = request["collection"].as_str().unwrap_or_default();
        let key = request["key"].as_str().unwrap_or_default();
        match request["op"].as_str().unwrap_or_default() {
            "get" => Ok(self.get(collection, key).unwrap_or(Value::Null)),
            "put" => {
                self.put(collection, key, request["record"].clone());
                Ok(Value::Null)
            }
            "put_if" => {
                let mut rows = self.rows.lock();
                let slot = (collection.to_string(), key.to_string());
                let expected = request["expected_revision"].as_u64();
                let allowed = match (rows.get(&slot), expected) {
                    (Some(_), None) | (None, Some(_)) => false,
                    (None, None) => true,
                    (Some(existing), Some(expected)) => {
                        existing.get("revision").and_then(Value::as_u64) == Some(expected)
                    }
                };
                if allowed {
                    rows.insert(slot, request["record"].clone());
                }
                Ok(Value::Bool(allowed))
            }
            "query" | "scan" => {
                let mut rows: Vec<Value> = self
                    .all(collection)
                    .into_iter()
                    .filter(|row| {
                        request["filters"].as_object().is_none_or(|filters| {
                            filters.iter().all(|(k, v)| row.get(k) == Some(v))
                        })
                    })
                    .collect();
                if let Some(order_by) = request["order_by"].as_str() {
                    rows.sort_by(|a, b| {
                        compare_values(a.get(order_by), b.get(order_by))
                            .then_with(|| compare_values(a.get("key"), b.get("key")))
                    });
                    if request["descending"].as_bool() == Some(true) {
                        rows.reverse();
                    }
                }
                if let Some(limit) = request["limit"].as_u64() {
                    rows.truncate(limit as usize);
                }
                Ok(Value::Array(rows))
            }
            "delete" => Ok(Value::Bool(
                self.rows
                    .lock()
                    .remove(&(collection.to_string(), key.to_string()))
                    .is_some(),
            )),
            other => Err(Error::new(
                format!("unsupported storage operation {other}"),
                None,
                serde_json::Map::new(),
                None,
            )),
        }
    }
}

/// A graph spec (entry, nodes, edges, conditional and parallel edges, reducers) built in Rust through the graph operations; the handle of the
/// built graph.
pub fn build_graph(spec: &Value) -> Result<String, Error> {
    let mut created = serde_json::Map::new();
    for key in ["entry", "max_steps", "compensate_on_failure"] {
        if let Some(value) = spec.get(key).filter(|value| !value.is_null()) {
            created.insert(key.to_string(), value.clone());
        }
    }
    let handle = call("workflow.graph.create", Value::Object(created))?["handle"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    for node in spec["nodes"].as_array().cloned().unwrap_or_default() {
        let mut flat = node.as_object().cloned().unwrap_or_default();
        let name = flat
            .remove("id")
            .or_else(|| flat.get("name").cloned())
            .unwrap_or(Value::Null);
        flat.insert("name".to_string(), name);
        flat.insert("handle".to_string(), json!(handle));
        call("workflow.graph.add_node", Value::Object(flat))?;
    }
    for (source, targets) in spec["edges"].as_object().cloned().unwrap_or_default() {
        for target in targets.as_array().cloned().unwrap_or_default() {
            call(
                "workflow.graph.add_edge",
                json!({"handle": handle, "source": source, "target": target}),
            )?;
        }
    }
    for (source, edge) in spec["conditional_edges"]
        .as_object()
        .cloned()
        .unwrap_or_default()
    {
        call(
            "workflow.graph.add_conditional",
            json!({"handle": handle, "source": source, "branches": edge["branches"], "default": edge["default"]}),
        )?;
    }
    for (source, targets) in spec["parallel_edges"]
        .as_object()
        .cloned()
        .unwrap_or_default()
    {
        call(
            "workflow.graph.add_parallel",
            json!({"handle": handle, "source": source, "targets": targets}),
        )?;
    }
    for (name, reducer) in spec["reducers"].as_object().cloned().unwrap_or_default() {
        call(
            "workflow.graph.set_reducer",
            json!({"handle": handle, "field": name, "reducer": reducer}),
        )?;
    }
    Ok(handle)
}

/// The SecretMasker object of a handle the runner holds: the same object for every call (the last holder of an object closes its handle).
pub fn kept_masker(handle: &str) -> ish_harness::SecretMasker {
    static KEPT: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<String, ish_harness::SecretMasker>>,
    > = std::sync::OnceLock::new();
    KEPT.get_or_init(Default::default)
        .lock()
        .entry(handle.to_string())
        .or_insert_with(|| ish_harness::conformance::attach_secret_masker(handle))
        .clone()
}

/// Every declared member of every operation's request and response type, filled: the request keeps it on the wire (`sent` fails the
/// run for a lost one), and the response type reads it. The values are written by sdks/generator/targets/member_samples.py.
#[cfg(test)]
mod members {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    thread_local! {
        /// What `native` answers in place of Rust, and the typed response read from it, written again.
        pub static ECHO: RefCell<Option<Value>> = const { RefCell::new(None) };
        pub static READ: RefCell<Option<Value>> = const { RefCell::new(None) };
    }

    fn samples(text: &str) -> Vec<Value> {
        serde_json::from_str(text).expect("member samples")
    }

    /// The members of `want` that `got` does not hold, and the plain values it changed; those the SDK's class holds are not read.
    fn lost(kind: &str, want: &Value, got: &Value, at: &str, out: &mut Vec<String>) {
        match (want, got) {
            (Value::Object(want), Value::Object(got)) => {
                let fields = fields(api(), kind);
                for (key, value) in want {
                    let field = fields.iter().find(|field| field["key"] == key.as_str());
                    let of = field.map_or(kind, |field| {
                        field["type"]["name"]
                            .as_str()
                            .or_else(|| field["type"]["of"]["name"].as_str())
                            .unwrap_or_default()
                    });
                    match got.get(key) {
                        Some(held) => lost(of, value, held, &format!("{at}.{key}"), out),
                        None if field.is_some_and(|field| field["shown"] == false) => {}
                        None => out.push(format!("{at}.{key} is lost")),
                    }
                }
            }
            (Value::Array(want), Value::Array(got)) if want.len() == got.len() => {
                for (want, got) in want.iter().zip(got) {
                    lost(kind, want, got, at, out);
                }
            }
            _ if want != got => out.push(format!("{at} = {got}")),
            _ => {}
        }
    }

    // The release runner aborts on a panic, so what fails a run is tested here.
    #[test]
    fn only_an_unholdable_request_goes_as_written() {
        let unheld = invoke_step(
            "abi.validate",
            json!({"operation": "x", "no_such_member": 1}),
            false,
        );
        assert!(matches!(unheld, Err(Failed::Unholdable(_))));
        let lost = std::panic::catch_unwind(|| {
            sent("abi.validate", &json!({"operation": "x"}), json!({}), true)
        });
        assert!(lost.is_err(), "a lost member did not fail the run");
        let unread = std::panic::catch_unwind(|| answered::<u32>("abi.schema", &json!({})));
        assert!(unread.is_err(), "an unreadable answer did not fail the run");
    }

    #[test]
    fn every_request_and_response_type_keeps_every_member() {
        let requests: HashMap<String, Value> =
            samples(include_str!("../../member_samples/requests.json"))
                .into_iter()
                .map(|sample| (sample["op"].to_string(), sample["value"].clone()))
                .collect();
        let mut problems = Vec::new();
        let mut typed = 0;
        for sample in samples(include_str!("../../member_samples/responses.json")) {
            let operation = sample["op"].as_str().expect("op");
            ECHO.with(|echo| *echo.borrow_mut() = Some(sample["value"].clone()));
            READ.with(|read| *read.borrow_mut() = None);
            let request = requests.get(&sample["op"].to_string()).cloned();
            // no typed call: a type the SDK keeps internal, or an operation served by a class or an entry point of its own
            let Some(called) = crate::dispatch::call(operation, request.unwrap_or_default(), false)
            else {
                continue;
            };
            typed += 1;
            if let Err(failed) = called {
                problems.push(format!("{operation}: {}", Error::from(failed)));
            }
            if let Some(read) = READ.with(|read| read.borrow_mut().take()) {
                let kind = sample["type"].as_str().expect("type");
                lost(kind, &sample["value"], &read, kind, &mut problems);
            }
        }
        ECHO.with(|echo| *echo.borrow_mut() = None);
        assert!(typed > 300, "only {typed} operations have a typed call");
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }
}
