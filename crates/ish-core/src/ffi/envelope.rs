//! The shape of a failure envelope, and the two operations hosts use instead of deciding it themselves:
//! `ish_ffi_envelope_normalize` (a native answer that crossed the boundary) and `ish_ffi_error_details`
//! (the typed details of an error code).
//!
//! Every failure envelope Rust produces is `{"ok": false, "error": <non-empty string>, "code": <non-empty
//! string>, "details": <JSON object>}`: a failure Rust has no more specific code for carries
//! [`UNCLASSIFIED`], so no host defaults `code` or type-checks `details`.

use super::host_wire_shape::{walk_ref, without_unknown, Direction};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// The code of a failure Rust has no more specific code for (`codes` in `schemas/error-codes.json`).
pub(crate) const UNCLASSIFIED: &str = "unclassified_error";

/// The answer when a response cannot be turned into a C string (it holds a NUL byte).
pub(crate) const NUL_BYTE_ENVELOPE: &str =
    r#"{"ok":false,"error":"CString null byte","code":"unclassified_error","details":{}}"#;

const CATALOGUE: &str = include_str!("../../schemas/error-codes.json");

pub(super) fn catalogue() -> &'static Value {
    static PARSED: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    PARSED.get_or_init(|| serde_json::from_str(CATALOGUE).expect("error-codes.json is JSON"))
}

/// The catalogue type of a code, or the base error for an unknown code.
pub(super) fn error_type(code: &Value) -> Value {
    json!({"type": error_type_for(code.as_str())})
}

/// The error class for a code, including the base class for an unknown code.
pub fn error_type_for(code: Option<&str>) -> &'static str {
    let entry = code.and_then(|code| {
        catalogue()["codes"]
            .get(code)
            .or_else(|| catalogue()["host_codes"].get(code))
    });
    entry
        .and_then(|entry| entry["type"].as_str())
        .unwrap_or("Ish")
}

/// The catalogue code for a JSON codec failure.
pub fn json_error_code(error: &serde_json::Error) -> &'static str {
    match error.classify() {
        serde_json::error::Category::Io => "encode_failed",
        _ => "decode_failed",
    }
}

/// Make a failure envelope carry a non-empty string `code` (a missing, null, empty or non-string one becomes
/// [`UNCLASSIFIED`]) and an object `details`.
pub(crate) fn finish_failure(envelope: &mut Value) {
    if !envelope["code"]
        .as_str()
        .is_some_and(|code| !code.is_empty())
    {
        envelope["code"] = json!(UNCLASSIFIED);
    }
    if !envelope["details"].is_object() {
        envelope["details"] = json!({});
    }
}

fn malformed() -> Value {
    super::host_failure::host_code_envelope("envelope_malformed", json!({}))
}

/// Read the text of a failure Rust or a host is passing on. It is not refused for [`super::RESERVED_KEY`]: the real
/// failure is kept, the key as written.
pub(super) fn relay(raw: &str) -> serde_json::Result<Value> {
    let keys = super::reserved_keys(raw);
    if keys.is_empty() {
        return super::read_wrapped(raw, super::WRAPPER_DEPTH);
    }
    // The reader is given another key in its place, one the text does not hold.
    let mut stand_in = String::from("ish-reserved-key");
    while raw.contains(&stand_in) {
        stand_in.push('-');
    }
    let mut text = String::with_capacity(raw.len());
    let mut copied = 0;
    for key in keys {
        text.push_str(&raw[copied..key.start]);
        text.push('"');
        text.push_str(&stand_in);
        text.push('"');
        copied = key.end;
    }
    text.push_str(&raw[copied..]);
    let mut value: Value = super::read_wrapped(&text, super::WRAPPER_DEPTH)?;
    put_back(&mut value, &stand_in);
    Ok(value)
}

/// Give every key `stand_in` its own name again, in its place.
fn put_back(value: &mut Value, stand_in: &str) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| put_back(item, stand_in)),
        Value::Object(members) => {
            *members = std::mem::take(members)
                .into_iter()
                .map(|(key, mut member)| {
                    put_back(&mut member, stand_in);
                    let key = if key == stand_in {
                        super::RESERVED_KEY.to_owned()
                    } else {
                        key
                    };
                    (key, member)
                })
                .collect();
        }
        _ => {}
    }
}

/// The normalised form of native answer text `raw`: a success envelope as it is; a failure envelope with a
/// non-empty `code` ([`UNCLASSIFIED`] when it has none) and object `details` (`{}` when absent or null); and the
/// catalogue's `envelope_malformed` for anything that is not an envelope (not JSON, not an object, an `ok` that
/// is not a boolean, a failure whose `error` is not a string or whose `code` or `cause` is neither absent, null nor a
/// string, or whose `details` are neither absent, null nor an object). A null `cause` is left out: no host reads one.
pub fn normalize(raw: &str) -> Value {
    let Ok(Value::Object(mut envelope)) = relay(raw) else {
        return malformed();
    };
    match envelope.get("ok") {
        Some(Value::Bool(true)) => return Value::Object(envelope),
        Some(Value::Bool(false)) => {}
        _ => return malformed(),
    }
    let code_ok = matches!(
        envelope.get("code"),
        None | Some(Value::Null | Value::String(_))
    );
    let details_ok = matches!(
        envelope.get("details"),
        None | Some(Value::Null | Value::Object(_))
    );
    let cause_ok = matches!(
        envelope.get("cause"),
        None | Some(Value::Null | Value::String(_))
    );
    if !envelope.get("error").is_some_and(Value::is_string) || !code_ok || !details_ok || !cause_ok
    {
        return malformed();
    }
    if envelope.get("cause").is_some_and(Value::is_null) {
        envelope.remove("cause");
    }
    let mut envelope = Value::Object(envelope);
    finish_failure(&mut envelope);
    let code = envelope["code"].as_str().unwrap_or(UNCLASSIFIED);
    let known =
        catalogue()["codes"].get(code).is_some() || catalogue()["host_codes"].get(code).is_some();
    if !known {
        envelope["code"] = json!(UNCLASSIFIED);
    }
    envelope
}

/// [`normalize`] where a failure was promised: a success there is malformed like any other text that is not what was asked for.
pub fn failure(raw: &str) -> Value {
    let answer = normalize(raw);
    if answer["ok"] == true {
        return malformed();
    }
    answer
}

/// Whether `raw` is a success envelope, which [`normalize`] answers as it is. The whole text is read and nothing of it is kept: text that
/// is not JSON is no envelope.
pub(crate) fn is_success(raw: &str) -> bool {
    super::read_wrapped::<SuccessEnvelope>(raw, super::WRAPPER_DEPTH)
        .is_ok_and(|envelope| envelope.0)
}

/// A JSON object read for its `ok` alone: whether that is `true` (the last one when it is written twice).
struct SuccessEnvelope(bool);

impl<'de> Deserialize<'de> for SuccessEnvelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Members;
        impl<'de> Visitor<'de> for Members {
            type Value = SuccessEnvelope;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an envelope")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Self::Value, A::Error> {
                let mut success = false;
                while let Some(name) = members.next_key::<std::borrow::Cow<'de, str>>()? {
                    let value = members.next_value::<Checked>()?;
                    if name == "ok" {
                        success = value.0;
                    }
                }
                Ok(SuccessEnvelope(success))
            }
        }
        deserializer.deserialize_map(Members)
    }
}

/// Any JSON value, read as `Value` reads it (strings are decoded, so a lone surrogate is refused) and dropped; holds whether it is `true`.
struct Checked(bool);

impl<'de> Deserialize<'de> for Checked {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AnyValue;
        impl<'de> Visitor<'de> for AnyValue {
            type Value = Checked;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_bool<E>(self, value: bool) -> Result<Checked, E> {
                Ok(Checked(value))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Checked, E> {
                Ok(Checked(false))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Checked, E> {
                Ok(Checked(false))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Checked, E> {
                Ok(Checked(false))
            }
            fn visit_str<E>(self, _: &str) -> Result<Checked, E> {
                Ok(Checked(false))
            }
            fn visit_unit<E>(self) -> Result<Checked, E> {
                Ok(Checked(false))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Checked, A::Error> {
                while items.next_element::<Checked>()?.is_some() {}
                Ok(Checked(false))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Checked, A::Error> {
                while members.next_entry::<Checked, Checked>()?.is_some() {}
                Ok(Checked(false))
            }
        }
        deserializer.deserialize_any(AnyValue)
    }
}

/// Whether `value` has JSON kind `kind` (a JSON Schema type keyword): an integer is a number without a fraction
/// and a boolean is never a number.
fn has_kind(value: &Value, kind: &str) -> bool {
    match kind {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => value
            .as_f64()
            .is_some_and(|number| number.is_finite() && number.fract() == 0.0),
        _ => true,
    }
}

/// Whether `value` matches a member schema's `type` (one keyword or a list); a member with no `type` takes any value.
fn matches_schema(value: &Value, schema: &Value) -> bool {
    match schema.get("type") {
        None => true,
        Some(Value::String(kind)) => has_kind(value, kind),
        Some(Value::Array(kinds)) => kinds
            .iter()
            .filter_map(Value::as_str)
            .any(|kind| has_kind(value, kind)),
        Some(_) => true,
    }
}

/// `value` as the type its member declares: a whole number given as a float (`7.0`) for an integer member is that integer,
/// so no host has to read it itself. One that no 64-bit integer holds stays as it is.
fn declared(value: &Value, schema: &Value) -> Value {
    let integer = match &schema["type"] {
        Value::String(kind) => kind == "integer",
        Value::Array(kinds) => kinds.iter().any(|kind| kind == "integer"),
        _ => false,
    };
    match value.as_f64() {
        Some(number) if integer && value.is_f64() && number.abs() < i64::MAX as f64 => {
            Value::from(number as i64)
        }
        _ => value.clone(),
    }
}

/// The member `name` as its schema reads it, or why it does not fit. A record (`x-ish-type`) is judged as a
/// request's member is, at any depth: `7.0` comes out as `7`, and an unset member is left out, as is one the type does
/// not have. A value of another type and a record that lacks a required member do not fit.
fn fitted(name: &str, value: &Value, schema: &Value) -> Result<Value, String> {
    let Some(kind) = schema["x-ish-type"].as_str() else {
        return Ok(declared(value, schema));
    };
    let item = kind
        .strip_prefix("list<")
        .and_then(|kind| kind.strip_suffix('>'));
    let record = item.unwrap_or(kind);
    let mut reference = json!({"k": "type", "name": record});
    if item.is_some() {
        reference = json!({"k": "list", "of": reference});
    }
    let known = without_unknown(&reference, with_arguments(record, value));
    let walked = walk_ref(&reference, known, Direction::Encode)
        .map_err(|fault| fault.inside(&format!(".{name}")).message(name))?;
    match walked.as_array() {
        Some(items) => items
            .iter()
            .try_for_each(|item| complete(record, name, item))?,
        None => complete(record, name, &walked)?,
    }
    Ok(walked)
}

/// A paused call with its `arguments` left out or null has none: `{}`. The calls are an `action` and the `action` of
/// each entry of `approvals`; a history's tool calls stay as they are given.
fn with_arguments(record: &str, value: &Value) -> Value {
    let mut value = value.clone();
    let entries = match &mut value {
        Value::Array(items) => items.iter_mut().collect(),
        one => vec![one],
    };
    for entry in entries {
        let call = match record {
            "ToolInvocation" => Some(entry),
            "ApprovalRequest" => entry.get_mut("action"),
            _ => None,
        };
        if let Some(Value::Object(call)) = call {
            let arguments = call.entry("arguments").or_insert(Value::Null);
            if arguments.is_null() {
                *arguments = json!({});
            }
        }
    }
    value
}

/// The record member of an `approval_required` report that is there and cannot be read, and why.
pub(crate) fn unreadable_pause(code: &str, details: &Value) -> Option<(String, String)> {
    let mut read = details.as_object().cloned().unwrap_or_default();
    read_pause(code, &mut read).err()
}

/// Write each record member of an `approval_required` report's `details` as Rust reads it ([`fitted`]), so that
/// what is handed on raw says what the typed record says; or name the first member that cannot be read, and why.
pub(crate) fn read_pause(
    code: &str,
    details: &mut Map<String, Value>,
) -> Result<(), (String, String)> {
    if code != "approval_required" {
        return Ok(());
    }
    let Some(members) = catalogue()["codes"][code]["details"].as_object() else {
        return Ok(());
    };
    for (name, schema) in members {
        if schema.get("x-ish-type").is_none() {
            continue;
        }
        let Some(value) = details.get_mut(name).filter(|value| !value.is_null()) else {
            continue;
        };
        *value = fitted(name, value, schema).map_err(|why| (name.clone(), why))?;
    }
    Ok(())
}

/// A tool call as the record of an approval pause names it.
#[derive(serde::Deserialize)]
struct PausedCall {
    #[serde(rename = "name")]
    _name: String,
    #[serde(rename = "arguments")]
    _arguments: Map<String, Value>,
}

/// One entry of a graph run's `approvals`.
#[derive(serde::Deserialize)]
struct PausedStep {
    #[serde(rename = "reason")]
    _reason: String,
    #[serde(rename = "snapshot_id")]
    _snapshot_id: String,
    #[serde(rename = "action")]
    _action: PausedCall,
}

/// Whether a walked record of the type `kind` has every member that type requires (the walk asks for none).
fn complete(kind: &str, member: &str, record: &Value) -> Result<(), String> {
    let why = |error: serde_json::Error| format!("{member}: {error}");
    match kind {
        // (as a request's `spent` is read: its amounts must be amounts)
        "RunSpent" => ish_data_plane::approvals::RunSpent::parse(record).map(drop),
        "ChatMessage" => ish_data_plane::types::ChatMessage::deserialize(record)
            .map(drop)
            .map_err(why),
        "ToolInvocation" => PausedCall::deserialize(record).map(drop).map_err(why),
        "ApprovalRequest" => PausedStep::deserialize(record).map(drop).map_err(why),
        _ => Err(format!("{member}: unknown record type {kind}")),
    }
}

/// The details a host's failure report carries for `code`: the members the code's class documents,
/// each kept only with its kind, and the members that name a failed host callback (which Rust adds
/// to the error of any code). Details of a code the catalogue does not have, and details that are not
/// an object, are the host's own and stay as they are.
pub(crate) fn reported_details(code: &str, details: &Value) -> Value {
    let Some((mut members, _)) = typed_members(code, details) else {
        return details.clone();
    };
    for (name, schema) in catalogue()["callback_details"]
        .as_object()
        .into_iter()
        .flatten()
    {
        if let Some(value) = details
            .get(name)
            .filter(|value| !value.is_null() && matches_schema(value, schema))
        {
            members[name.as_str()] = declared(value, schema);
        }
    }
    members
}

/// The typed record of error `code` with `details`: the members the code's error class documents (every code of
/// one type contributes; a member two codes describe differently takes any value), each kept only when present with
/// its kind. What the details lack, the record lacks; the flag says whether every member the class requires (the ones
/// every one of its codes requires) is there. An unknown code, or details that are not an object: `None`.
pub(crate) fn typed_members(code: &str, details: &Value) -> Option<(Value, bool)> {
    let catalogue = catalogue();
    let entry = catalogue["codes"]
        .get(code)
        .or_else(|| catalogue["host_codes"].get(code))?;
    let given = details.as_object()?;
    let class = entry["type"].as_str()?;
    let mut members: BTreeMap<&str, Value> = BTreeMap::new();
    let mut required: Option<Vec<&str>> = None;
    for group in ["codes", "host_codes"] {
        for sibling in catalogue[group]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(_, entry)| entry)
        {
            if sibling["type"].as_str() != Some(class) {
                continue;
            }
            for (name, schema) in sibling["details"].as_object().into_iter().flatten() {
                match members.get(name.as_str()) {
                    Some(seen) if seen != schema => {
                        members.insert(name, json!({}));
                    }
                    Some(_) => {}
                    None => {
                        members.insert(name, schema.clone());
                    }
                }
            }
            let names = sibling["required"].as_array().into_iter().flatten();
            let names: Vec<&str> = names.filter_map(Value::as_str).collect();
            required = Some(match required {
                None => names,
                Some(kept) => kept.into_iter().filter(|n| names.contains(n)).collect(),
            });
        }
    }
    let mut typed = Map::new();
    for (name, schema) in &members {
        if let Some(value) = given
            .get(*name)
            .filter(|value| !value.is_null() && matches_schema(value, schema))
        {
            if let Ok(value) = fitted(name, value, schema) {
                typed.insert((*name).to_owned(), value);
            }
        }
    }
    let complete = required
        .unwrap_or_default()
        .iter()
        .all(|name| typed.contains_key(*name));
    Some((Value::Object(typed), complete))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_errors_have_one_catalogue_classification() {
        let decode = serde_json::from_str::<Value>("{").unwrap_err();
        let encode = serde_json::Error::io(std::io::Error::other("write failed"));
        assert_eq!(json_error_code(&decode), "decode_failed");
        assert_eq!(json_error_code(&encode), "encode_failed");
    }

    #[test]
    fn a_code_outside_the_catalogue_is_unclassified_where_rust_reads_it() {
        // Every SDK's constructor keeps the code it is given; no error Rust answers passes one for its own.
        let read = normalize(r#"{"ok":false,"error":"x","code":"not_a_code"}"#);
        assert_eq!(read["code"], UNCLASSIFIED);
        assert_eq!(read["error"], "x");
    }

    #[test]
    fn rust_failures_always_carry_a_code_and_object_details() {
        for error in ["boom", "", "Tool failed: x"] {
            let envelope = super::super::error_envelope(error.to_string());
            assert!(
                envelope["code"].as_str().is_some_and(|c| !c.is_empty()),
                "{envelope}"
            );
            assert!(envelope["details"].is_object(), "{envelope}");
            assert!(envelope["error"].as_str().is_some_and(|e| !e.is_empty()));
        }
        assert_eq!(
            super::super::error_envelope("boom".into())["code"],
            UNCLASSIFIED
        );
        let nul: Value = serde_json::from_str(NUL_BYTE_ENVELOPE).unwrap();
        assert_eq!(nul["code"], UNCLASSIFIED);
        assert!(catalogue()["codes"].get(UNCLASSIFIED).is_some());
    }

    #[test]
    fn a_success_envelope_is_told_as_a_full_read_tells_it() {
        let deep = |depth: usize| {
            format!(
                r#"{{"ok":true,"data":{}{}}}"#,
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        let texts = [
            r#"{"ok":true}"#,
            r#" {"data":{"a":[1,-2,0.5,1e3,12345678901234567890123,1e999,null,"\u00e9\ud83d\ude00"]},"ok":true} "#,
            r#"{"\u006fk":true,"data":1}"#,
            r#"{"ok":false,"ok":true}"#,
            r#"{"ok":true,"ok":false,"error":"x"}"#,
            r#"{"ok":false,"error":"x"}"#,
            r#"{"ok":1}"#,
            r#"{"ok":"true"}"#,
            r#"{"ok":[true]}"#,
            r#"{"data":{"ok":true}}"#,
            r#"[true]"#,
            r#"true"#,
            "",
            r#"{"ok":true,"data":"\ud800"}"#,
            r#"{"ok":true,"data":"\x"}"#,
            r#"{"ok":true,"data":01}"#,
            r#"{"ok":true,"data":NaN}"#,
            r#"{"ok":true,}"#,
            r#"{"ok":true} x"#,
            &deep(100),
            &deep(1000),
            &deep(126),
            &deep(130),
            &deep(131),
        ];
        for text in texts {
            let read = super::super::read_wrapped::<Value>(text, super::super::WRAPPER_DEPTH).ok();
            let expected = read
                .as_ref()
                .is_some_and(|v| v.is_object() && v["ok"] == true);
            assert_eq!(is_success(text), expected, "{text}");
            if expected {
                assert_eq!(normalize(text), read.unwrap(), "{text}");
            }
        }
    }

    #[test]
    fn normalize_fills_code_and_details_and_refuses_what_is_not_an_envelope() {
        let ok = r#"{"ok":true,"data":{"a":1}}"#;
        assert_eq!(normalize(ok), json!({"ok": true, "data": {"a": 1}}));
        assert_eq!(
            normalize(r#"{"ok":false,"error":"x"}"#),
            json!({"ok": false, "error": "x", "code": UNCLASSIFIED, "details": {}})
        );
        assert_eq!(
            normalize(r#"{"ok":false,"error":"x","code":"","details":null}"#),
            json!({"ok": false, "error": "x", "code": UNCLASSIFIED, "details": {}})
        );
        assert_eq!(
            normalize(r#"{"ok":false,"error":"x","code":"budget_exceeded","details":{"k":1}}"#),
            json!({"ok": false, "error": "x", "code": "budget_exceeded", "details": {"k": 1}})
        );
        assert_eq!(
            normalize(
                r#"{"ok":false,"error":"x","code":"not_in_the_catalogue","details":{"k":1}}"#
            ),
            json!({"ok":false,"error":"x","code":UNCLASSIFIED,"details":{"k":1}})
        );
        assert_eq!(
            normalize(r#"{"ok":false,"error":"x","cause":null}"#),
            json!({"ok": false, "error": "x", "code": UNCLASSIFIED, "details": {}})
        );
        assert_eq!(
            normalize(r#"{"ok":false,"error":"x","cause":"c"}"#)["cause"],
            "c"
        );
        for bad in [
            r#"{"ok":false,"error":"x","cause":1}"#,
            "not json",
            "[]",
            "3",
            r#"{"data":1}"#,
            r#"{"ok":"yes"}"#,
            r#"{"ok":false}"#,
            r#"{"ok":false,"error":3}"#,
            r#"{"ok":false,"error":"x","code":3}"#,
            r#"{"ok":false,"error":"x","details":[1]}"#,
            r#"{"ok":false,"error":"x","details":"d"}"#,
        ] {
            let answer = normalize(bad);
            assert_eq!(answer["ok"], false, "{bad}");
            assert_eq!(answer["code"], "envelope_malformed", "{bad}");
            assert_eq!(answer["details"], json!({}), "{bad}");
            assert_eq!(
                answer["error"],
                "the native answer is not a valid ISH envelope"
            );
        }
    }

    /// `depth` lists, one inside the other.
    fn nested(depth: usize) -> String {
        format!("{}{}", "[".repeat(depth), "]".repeat(depth))
    }

    fn union_answer(name: &str, value: &str) -> Value {
        use std::ffi::CString;
        let (name, value) = (CString::new(name).unwrap(), CString::new(value).unwrap());
        let raw =
            unsafe { super::super::c_api::ish_ffi_union_variant(name.as_ptr(), value.as_ptr()) };
        let text = unsafe { std::ffi::CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned();
        unsafe { super::super::c_api::ish_ffi_free(raw) };
        assert!(is_success(&text), "{name:?}: {text:.200}");
        super::super::read_wrapped(&text, super::super::WRAPPER_DEPTH).unwrap()
    }

    #[test]
    fn a_wrapper_takes_none_of_the_callers_read_depth() {
        // An object 127 levels deep, the most Rust reads in a request.
        let request = format!(r#"{{"a":{}}}"#, nested(126));
        assert!(super::super::parse_request_json(&request).is_ok());
        for (name, input) in [
            (
                "HostNestedMembers",
                format!(r#"[{request},[[null,"k",1,false]]]"#),
            ),
            (
                "HostNestedMembers",
                format!(r#"[{request},[[null,"k",1,false]]]"#),
            ),
            ("HostNestedGroup", format!(r#"[{request},"p",{{}}]"#)),
            (
                "WireBeside",
                format!(r#"{{"base":{request},"members":{{}}}}"#),
            ),
            (
                "HostWireShape",
                format!(r#"{{"direction":"decode","type":"TextPart","value":{request}}}"#),
            ),
            (
                "WirePresence",
                format!(r#"[{{"set":true,"null":false,"value":{request}}}]"#),
            ),
        ] {
            assert_eq!(union_answer(name, &input)["ok"], true, "{name}");
        }
        let answer = format!(r#"{{"ok":true,"data":{{"request":{request}}}}}"#);
        assert_eq!(normalize(&answer)["ok"], true);
        assert!(is_success(&answer));
    }

    #[test]
    fn a_call_with_handlers_reads_its_payload_to_the_whole_read_depth() {
        use std::ffi::CString;
        let operation = super::super::host_ops::HOST_OPERATIONS[0];
        let error = |depth: usize| {
            let request = format!(
                r#"{{"operation":"{operation}","payload":{{"a":{}}}}}"#,
                nested(depth - 1)
            );
            let request = CString::new(request).unwrap();
            let answer = call(|| unsafe {
                super::super::c_api::ish_ffi_call_with_handlers(
                    request.as_ptr(),
                    None,
                    None,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            });
            answer["error"].as_str().unwrap().to_owned()
        };
        // read to the end, then refused for the member no operation has
        assert_eq!(error(127), "unknown option 'a'");
        assert!(error(128).contains("recursion limit"), "{}", error(128));
        // Far past any limit: refused without recursing into it.
        assert!(error(1_000_000).contains("recursion limit"));
    }

    #[test]
    fn the_reserved_number_key_is_refused_from_a_caller_and_kept_in_a_failure() {
        const KEY: &str = "$serde_json::private::Number";
        // As written, and with its first letter as an escape; before and after another key; digits or not.
        for key in [KEY, "\\u0024serde_json::private::Number"] {
            for object in [
                format!(r#"{{"{key}":"12"}}"#),
                format!(r#"{{"{key}" : "twelve","b":1}}"#),
                format!(r#"{{"b":1,"{key}":"12"}}"#),
            ] {
                let request = format!(r#"{{"data":[{object}]}}"#);
                let refused = super::super::parse_request_json(&request).unwrap_err();
                assert!(refused.contains("is reserved"), "{refused}");
                assert!(super::super::parse_host_json(&request).is_err());
                assert!(super::super::parse_json_text(&request).is_err());
                let shaped = union_refusal(
                    "HostWireShape",
                    &format!(r#"{{"direction":"decode","type":"TextPart","value":{object}}}"#),
                );
                assert_eq!(shaped["code"], "invalid_argument", "{object}");

                // Both envelopes keep the key as written; neither is turned into a number or called malformed.
                let success = format!(r#"{{"ok":true,"data":{object}}}"#);
                assert!(is_success(&success));
                let answer = normalize(&success);
                assert_eq!(answer["ok"], true, "{success}");
                assert!(answer["data"][KEY].is_string(), "{answer}");
                let failure = format!(
                    r#"{{"ok":false,"error":"boom","code":"budget_exceeded","details":{object}}}"#
                );
                let answer = normalize(&failure);
                assert_eq!(answer["error"], "boom", "{failure}");
                assert_eq!(answer["code"], "budget_exceeded");
                assert!(answer["details"][KEY].is_string(), "{answer}");

                let details = std::ffi::CString::new(object.clone()).unwrap();
                let typed = call(|| unsafe {
                    super::super::c_api::ish_ffi_error_details(
                        c"budget_exceeded".as_ptr(),
                        details.as_ptr(),
                    )
                });
                // an answer, not an error: these details lack required members
                assert_eq!(typed["data"], json!({"details": null}), "{typed}");
            }
        }
        // The same text as a value is carried.
        let value = format!(r#"{{"a":"{KEY}","b":["{KEY}"]}}"#);
        assert_eq!(super::super::parse_request_json(&value).unwrap()["a"], KEY);
    }

    /// The failure `ish_ffi_union_variant` answers.
    fn union_refusal(name: &str, value: &str) -> Value {
        use std::ffi::CString;
        let (name, value) = (CString::new(name).unwrap(), CString::new(value).unwrap());
        let answer = call(|| unsafe {
            super::super::c_api::ish_ffi_union_variant(name.as_ptr(), value.as_ptr())
        });
        assert_eq!(answer["ok"], false, "{answer}");
        answer
    }

    fn members_of(code: &str, details: &Value) -> Option<Value> {
        typed_members(code, details).map(|(members, _)| members)
    }

    #[test]
    fn a_record_without_a_required_member_is_no_record() {
        let answer =
            |code, details: Value| crate::ffi::c_api::typed_error_details(Some(code), &details);
        for details in [
            json!({"kind": "x"}),
            json!({"reason": 4, "total_tokens": 7, "total_cost_usd": 0.5}),
            json!([1]),
        ] {
            assert_eq!(
                answer("budget_exceeded", details.clone()),
                Value::Null,
                "{details}"
            );
        }
        assert_eq!(
            answer("approval_required", json!({"reason": "r"})),
            json!({"reason": "r"})
        );
        assert_eq!(answer("runner_closed", json!([1])), json!({}));
        assert_eq!(answer("no_such_code", json!({"reason": "r"})), json!({}));
    }

    #[test]
    fn a_whole_float_for_an_integer_member_is_that_integer() {
        let sent = serde_json::from_str::<Value>(
            r#"{"reason":"r","total_tokens":7.0,"total_cost_usd":2.0}"#,
        )
        .unwrap();
        let (typed, complete) = typed_members("budget_exceeded", &sent).unwrap();
        assert!(complete);
        // (values, not text: members have no promised order. `7` and `7.0` are different values.)
        assert_eq!(
            typed,
            json!({"reason": "r", "total_cost_usd": 2.0, "total_tokens": 7})
        );
        let sent = json!({"total_tokens": 7.0, "callback_id": 3.0, "callback_kind": "tool"});
        assert_eq!(
            reported_details("budget_exceeded", &sent),
            json!({"callback_id": 3, "callback_kind": "tool", "total_tokens": 7})
        );
    }

    #[test]
    fn a_record_member_is_judged_as_a_requests_member_is() {
        let spent = |turns: Value| {
            json!({"turns": turns, "tool_calls": 1, "prompt_tokens": 2, "completion_tokens": 3,
                "reasoning_tokens": 0, "cost_usd": 0.5, "cost_estimate_complete": true,
                "duration_ms": 1.5, "max_turns": null})
        };
        let report = |member: &str, value: Value| {
            let details = json!({"reason": "r", member: value});
            reported_details("approval_required", &details)
        };
        // a whole float is the integer, and an unset member is left out
        let mut read = spent(json!(7));
        read.as_object_mut().unwrap().remove("max_turns");
        assert_eq!(report("spent", spent(json!(7.0)))["spent"], read);
        let call = json!({"name": "n", "arguments": {"x": 1}, "id": null});
        let read = json!({"name": "n", "arguments": {"x": 1}});
        assert_eq!(report("action", call)["action"], read);
        let history = json!([{"role": "user", "content": [{"type": "text", "text": "hi"}]}]);
        assert_eq!(report("history", history.clone())["history"], history);
        // a member the type does not have is dropped alone, at any depth
        let mut extra = spent(json!(7));
        extra["more"] = json!(1);
        assert_eq!(
            report("spent", extra)["spent"],
            report("spent", spent(json!(7)))["spent"]
        );
        let part = json!({"type": "text", "text": "hi", "data": "d", "more": 1});
        let tool = json!({"id": "c", "name": "n", "arguments": {"more": 1}, "more": 1});
        let sent =
            json!([{"role": "assistant", "more": 1, "content": [part], "tool_calls": [tool]}]);
        let kept = json!([{"role": "assistant", "content": [{"type": "text", "text": "hi"}],
            "tool_calls": [{"id": "c", "name": "n", "arguments": {"more": 1}}]}]);
        assert_eq!(report("history", sent)["history"], kept);
        let call = json!({"name": "n", "arguments": {}, "more": 1});
        let step = json!([{"reason": "r", "snapshot_id": "s", "action": call, "more": 1}]);
        let kept =
            json!([{"reason": "r", "snapshot_id": "s", "action": {"name": "n", "arguments": {}}}]);
        assert_eq!(report("approvals", step)["approvals"], kept);
        // arguments left out or null are none, of an action and of each approval
        let none = json!({"name": "n", "arguments": {}});
        for call in [
            json!({"name": "n"}),
            json!({"name": "n", "arguments": null}),
        ] {
            assert_eq!(report("action", call.clone())["action"], none);
            let step = json!([{"reason": "r", "snapshot_id": "s", "action": call}]);
            assert_eq!(report("approvals", step)["approvals"][0]["action"], none);
        }
        // another type, a required member missing: the record is left out, alone
        let mut short = spent(json!(1));
        short.as_object_mut().unwrap().remove("tool_calls");
        for (member, wrong) in [
            ("spent", spent(json!("7"))),
            ("spent", spent(json!(7.5))),
            ("spent", spent(Value::Null)),
            ("spent", short),
            ("action", json!({})),
            ("action", json!({"name": "n", "arguments": "x"})),
            ("action", json!({"tool": "n", "arguments": {}})),
            ("history", json!([{"content": []}])),
            ("approvals", json!([{"reason": "r", "snapshot_id": "s"}])),
        ] {
            let left = report(member, wrong.clone());
            assert_eq!(left, json!({"reason": "r"}), "{member} {wrong}");
        }
    }

    /// A record type the catalogue names and `complete` does not know would be dropped from every report.
    #[test]
    fn every_record_of_the_catalogue_can_be_complete() {
        let known = [
            "RunSpent",
            "ChatMessage",
            "ToolInvocation",
            "ApprovalRequest",
        ];
        for group in ["codes", "host_codes"] {
            for entry in catalogue()[group].as_object().unwrap().values() {
                for schema in entry["details"].as_object().into_iter().flatten() {
                    let Some(kind) = schema.1["x-ish-type"].as_str() else {
                        continue;
                    };
                    let name = kind.trim_start_matches("list<").trim_end_matches('>');
                    assert!(known.contains(&name), "{kind}");
                }
            }
        }
    }

    #[test]
    fn typed_details_follow_the_catalogue() {
        let full = json!({"reason": "r", "total_tokens": 7, "total_cost_usd": 0.5, "extra": 1});
        assert_eq!(
            members_of("budget_exceeded", &full),
            Some(json!({"reason": "r", "total_tokens": 7, "total_cost_usd": 0.5}))
        );
        // A whole-valued float is an integer; a fractional one and a boolean are not; a missing member is just missing.
        for (tokens, kept) in [
            (json!(7.0), true),
            (json!(7.5), false),
            (json!(true), false),
        ] {
            let answer = members_of(
                "budget_exceeded",
                &json!({"reason": "r", "total_tokens": tokens}),
            );
            assert_eq!(answer.unwrap().get("total_tokens").is_some(), kept);
        }
        // A mistyped optional member is dropped; the rest stay.
        assert_eq!(
            members_of("approval_required", &json!({"reason": "r", "kind": 4})),
            Some(json!({"reason": "r"}))
        );
        // A class with no members answers an empty object.
        assert_eq!(
            members_of("runner_closed", &json!({"x": 1})),
            Some(json!({}))
        );
        assert_eq!(
            members_of(
                "source_register_missing",
                &json!({"reference": "a", "target_tool": "t"})
            ),
            Some(json!({"reference": "a", "target_tool": "t"}))
        );
        // Unknown codes and non-object details have no record.
        assert_eq!(members_of("no_such_code", &json!({})), None);
        assert_eq!(members_of("runner_closed", &json!([1])), None);
        assert_eq!(members_of("runner_closed", &Value::Null), None);
    }

    #[test]
    fn a_code_with_all_its_members_has_typed_details() {
        for (code, entry) in catalogue()["codes"].as_object().unwrap() {
            let mut sample = Map::new();
            for (name, schema) in entry["details"].as_object().unwrap() {
                // A member that may be null lists its types: the first is the one it has with a value.
                let kind = schema["type"]
                    .as_str()
                    .or_else(|| schema["type"][0].as_str())
                    .unwrap_or("string");
                // a member that is a record holds one that fits: one that does not is left out
                if let Some(record) = schema["x-ish-type"].as_str() {
                    let call = json!({"name": "s", "arguments": {}});
                    let fits = match record {
                        "ToolInvocation" => call,
                        "RunSpent" => json!({"turns": 1, "tool_calls": 1, "prompt_tokens": 1,
                            "completion_tokens": 1, "reasoning_tokens": 1, "cost_usd": 1.0,
                            "cost_estimate_complete": true, "duration_ms": 1.0}),
                        "list<ChatMessage>" => {
                            json!([{"role": "user", "content": [{"type": "text", "text": "s"}]}])
                        }
                        "list<ApprovalRequest>" => {
                            json!([{"reason": "s", "snapshot_id": "s", "action": call}])
                        }
                        other => panic!("{code}.{name}: no sample of a record {other}"),
                    };
                    sample.insert(name.clone(), fits);
                    continue;
                }
                sample.insert(
                    name.clone(),
                    match kind {
                        "integer" | "number" => json!(1),
                        "object" => json!({}),
                        "array" => json!([]),
                        "boolean" => json!(true),
                        _ => json!("s"),
                    },
                );
            }
            // Every documented member present with its kind: the record has them all.
            let answer = members_of(code, &Value::Object(sample.clone()));
            assert_eq!(answer, Some(Value::Object(sample)), "{code}");
        }
    }

    fn call(function: impl FnOnce() -> *mut std::os::raw::c_char) -> Value {
        let raw = function();
        let text = unsafe { std::ffi::CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned();
        unsafe { super::super::c_api::ish_ffi_free(raw) };
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn the_c_entry_points_relay_the_rust_answers() {
        use std::ffi::CString;
        let raw = CString::new(r#"{"ok":false,"error":"x"}"#).unwrap();
        let answer =
            call(|| unsafe { super::super::c_api::ish_ffi_envelope_normalize(raw.as_ptr()) });
        assert_eq!(answer["code"], UNCLASSIFIED);
        let answer =
            call(|| unsafe { super::super::c_api::ish_ffi_envelope_normalize(std::ptr::null()) });
        assert_eq!(answer["code"], "envelope_malformed");
        // A success answer comes back byte for byte: its spacing, member order and number spelling are kept.
        let success =
            CString::new(r#"{ "data": {"b": 1.50, "a": "\u00e9"},  "ok": true }"#).unwrap();
        let relayed = unsafe { super::super::c_api::ish_ffi_envelope_normalize(success.as_ptr()) };
        assert_eq!(
            unsafe { std::ffi::CStr::from_ptr(relayed) },
            success.as_c_str()
        );
        unsafe { super::super::c_api::ish_ffi_free(relayed) };
        // Text that is not UTF-8 is not passed through: what comes back is UTF-8, each bad byte replaced.
        let bad_utf8 = CString::new(&b"{\"ok\":true,\"data\":\"\xff\"}"[..]).unwrap();
        let answer =
            call(|| unsafe { super::super::c_api::ish_ffi_envelope_normalize(bad_utf8.as_ptr()) });
        assert_eq!(answer, json!({"ok": true, "data": "\u{fffd}"}));
        let code = CString::new("budget_exceeded").unwrap();
        let details =
            CString::new(r#"{"reason":"r","total_tokens":1,"total_cost_usd":2}"#).unwrap();
        let answer = call(|| unsafe {
            super::super::c_api::ish_ffi_error_details(code.as_ptr(), details.as_ptr())
        });
        assert_eq!(answer["data"]["details"]["total_tokens"], 1);
        let bad = CString::new("{").unwrap();
        // details that are not JSON lack every required member; a failure with no code has no record to be incomplete
        for (code, details, record) in [
            (code.as_ptr(), bad.as_ptr(), Value::Null),
            (std::ptr::null(), details.as_ptr(), json!({})),
            (code.as_ptr(), std::ptr::null(), Value::Null),
        ] {
            let answer =
                call(|| unsafe { super::super::c_api::ish_ffi_error_details(code, details) });
            assert_eq!(answer["ok"], true);
            assert_eq!(answer["data"], json!({"details": record}));
        }
    }
}

#[cfg(test)]
mod host_value_tests {
    use serde_json::{json, Value};
    use std::ffi::CString;

    fn answer(name: &str, value: &str) -> Value {
        let (name, value) = (CString::new(name).unwrap(), CString::new(value).unwrap());
        let raw =
            unsafe { super::super::c_api::ish_ffi_union_variant(name.as_ptr(), value.as_ptr()) };
        let text = unsafe { std::ffi::CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned();
        unsafe { super::super::c_api::ish_ffi_free(raw) };
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn rust_omits_only_empty_plain_text() {
        assert!(answer("WirePlainText", r#""""#)["data"].is_null());
        assert_eq!(answer("WirePlainText", r#""x""#)["data"], "x");
        assert!(super::super::c_api::wire_is_default(&Vec::<u8>::new()));
        assert!(super::super::c_api::wire_is_zero_float(&0.0));
    }

    #[test]
    fn rust_routes_known_and_unknown_members() {
        assert_eq!(
            answer(
                "WireRoutes",
                r#"{"keys":["id","hidden","other"],"routes":{"id":"known","hidden":"hidden"},"open":true}"#
            )["data"],
            json!(["known", "hidden", "extra"])
        );
        assert_eq!(
            answer(
                "WireRoutes",
                r#"{"keys":["other"],"routes":{},"open":false}"#
            )["data"],
            json!(["drop"])
        );
    }

    #[test]
    fn rust_validates_wire_scalar_types() {
        for (kind, value) in [
            ("s", r#""x""#),
            ("e", r#""value""#),
            ("b", "false"),
            ("i", "9223372036854775809"),
            ("n", "1.0"),
        ] {
            assert_eq!(answer(&format!("WireType:{kind}"), value)["ok"], true);
        }
        for (kind, value) in [("i", "1.0"), ("i", "true"), ("s", "null"), ("b", "1")] {
            assert_eq!(
                answer(&format!("WireType:{kind}"), value)["code"],
                "decode_failed"
            );
        }
    }

    #[test]
    fn text_that_is_not_json_is_refused_and_never_read_as_null() {
        for union in [
            "WirePlainText",
            "WireRoutes",
            "HostKind",
            "WireSelected:hook",
            "WireSelectedId:id",
            r#"WireAlternative:["text"]"#,
        ] {
            let refused = answer(union, r#""lone \ud800 surrogate""#);
            assert_eq!(refused["ok"], false, "{union}: {refused}");
        }
    }

    #[test]
    fn a_request_with_records_and_a_lone_surrogate_is_refused_where_it_is_read() {
        let folded = answer("WireRequest", r#"{"n":"\ud800","\u0000ish":[1e+9990]}"#);
        assert_eq!(folded["data"], r#""\ud800""#, "{folded}");
    }

    #[test]
    fn rust_selects_wire_alternatives() {
        let union = r#"WireAlternative:["text","object"]"#;
        assert_eq!(answer(union, r#""name""#)["data"]["index"], 0);
        assert_eq!(answer(union, "{}")["data"]["index"], 1);
        assert!(answer(union, "null")["data"]["index"].is_null());
    }

    #[test]
    fn rust_names_host_value_kinds() {
        for (input, kind) in [
            (r#"{"type":"object","tag":"[object Object]"}"#, "object"),
            (r#"{"type":"object","tag":"[object Array]"}"#, "array"),
            (r#"{"type":"bigint","tag":"[object BigInt]"}"#, "number"),
            (r#"{"type":"symbol","tag":"[object Symbol]"}"#, "other"),
            (r#"{"type":"object","tag":"[object Null]"}"#, "null"),
            (r#"{"type":"NoneType"}"#, "null"),
        ] {
            assert_eq!(answer("HostKind", input)["data"]["kind"], kind);
        }
    }

    #[test]
    fn rust_selects_only_text_callback_names() {
        assert_eq!(
            answer("WireSelected:hook", r#"{"hook":"read"}"#)["data"]["key"],
            "read"
        );
        for value in [r#"{"hook":4}"#, "null", "{}"] {
            assert!(answer("WireSelected:hook", value)["data"]["key"].is_null());
        }
    }

    #[test]
    fn rust_decides_plain_and_required_member_presence() {
        for (facts, expected) in [
            (
                json!({"nullish":true,"empty_text":false,"plain":false,"sent":true}),
                "null",
            ),
            (
                json!({"nullish":true,"empty_text":false,"plain":false,"sent":false}),
                "omit",
            ),
            (
                json!({"nullish":false,"empty_text":true,"plain":true,"sent":false}),
                "omit",
            ),
            (
                json!({"nullish":false,"empty_text":true,"plain":false,"sent":false}),
                "value",
            ),
        ] {
            assert_eq!(answer("WireMember", &facts.to_string())["data"], expected);
        }
    }

    #[test]
    fn rust_validates_host_record_and_signed_integer_types() {
        for (kind, valid, invalid) in [
            ("o", "{}", "[]"),
            ("a", "[]", "{}"),
            ("l", "-1", "18446744073709551615"),
        ] {
            assert_eq!(answer(&format!("WireType:{kind}"), valid)["ok"], true);
            assert_eq!(
                answer(&format!("WireType:{kind}"), invalid)["code"],
                "decode_failed"
            );
        }
    }

    #[test]
    fn rust_resolves_host_field_tags_and_dominance() {
        assert_eq!(
            answer(
                "WireGoField",
                r#"{"options":"omitempty,string","empty":true,"zero":false,"quotable":true}"#
            )["data"],
            json!({"omit":true,"quote":true})
        );
        assert_eq!(
            answer(
                "WireDominant",
                r#"[{"name":"a","depth":1,"tagged":false},{"name":"a","depth":1,"tagged":true},{"name":"b","depth":2,"tagged":false},{"name":"b","depth":2,"tagged":false}]"#
            )["data"],
            json!([1])
        );
    }

    #[test]
    fn rust_restores_nulls() {
        assert_eq!(
            answer("WireMissingNulls", r#"{"keys":["a"],"nulls":["a","b"]}"#)["data"],
            json!(["b"])
        );
    }

    #[test]
    fn a_non_finite_member_leaves_an_objects_debug_text_and_hides_every_secret() {
        let shown = answer(
            "DebugObject",
            r#"{"class":"Config","secret":["token","limits","headers"],"pairs":["headers"],"dropped":[],"members":[
                {"key":"name","repr":"'NaN'"},
                {"key":"token","value":NaN},
                {"key":"limits","value":{"SECRET-key-kept":-Infinity,"b":"SECRET"}},
                {"key":"headers","value":[{"name":"auth","value":"SECRET"},{"name":"x","value":Infinity},"SECRET"]}]}"#,
        );
        assert_eq!(shown["ok"], true, "{shown}");
        assert_eq!(
            shown["data"]["text"],
            "Config(name='NaN', token=None, limits={'SECRET-key-kept': '<redacted>', 'b': '<redacted>'}, \
             headers=[{'name': 'auth', 'value': '<redacted>'}, {'name': 'x', 'value': '<redacted>'}, '<redacted>'])"
        );
        assert!(!shown.to_string().contains(r#""SECRET""#), "{shown}");
    }

    #[test]
    fn the_smallest_128_bit_integer_is_a_wide_integer() {
        let smallest = i128::MIN.to_string();
        assert_eq!(
            answer("JsonNumber", &smallest)["data"]["variant"],
            "WideInteger"
        );
    }

    #[test]
    fn a_panic_in_a_host_question_is_a_failure_envelope() {
        let failure = answer("TestPanic", "null");
        assert_eq!(failure["ok"], false);
        assert_eq!(failure["code"], super::UNCLASSIFIED);
        assert!(failure["error"].as_str().unwrap().contains("panicked"));
    }

    #[test]
    fn rust_decides_wire_presence() {
        assert_eq!(
            answer(
                "WirePresence",
                r#"[{"set":true,"null":true},{"set":false,"null":true},{"set":false,"null":false}]"#
            )["data"],
            json!(["value", "null", "omit"])
        );
        assert_eq!(
            answer("WirePresence", r#"[{"set":true}]"#)["code"],
            "decode_failed"
        );
    }

    #[test]
    fn rust_refuses_null_records() {
        assert_eq!(answer("WireRecord", "null")["code"], "decode_failed");
        assert_eq!(
            answer("WireRecord", r#"{"a":null}"#)["data"],
            json!({"a": null})
        );
    }

    #[test]
    fn rust_selects_only_unsigned_callback_ids() {
        assert_eq!(
            answer("WireSelectedId:id", r#"{"id":42}"#)["data"]["key"],
            42
        );
        for value in [r#"{"id":-1}"#, r#"{"id":"42"}"#, "null", "{}"] {
            assert!(answer("WireSelectedId:id", value)["data"]["key"].is_null());
        }
    }

    #[test]
    fn rust_tracks_explicit_nulls_only() {
        assert_eq!(
            answer(r#"WireNulls:["a","b","c"]"#, r#"{"a":null,"b":0}"#)["data"],
            json!(["a"])
        );
    }

    #[test]
    fn rust_expands_string_shorthand() {
        assert_eq!(
            answer("WireShorthand:name", r#""model""#)["data"],
            json!({"name":"model"})
        );
        assert_eq!(
            answer("WireShorthand:name", r#"{"name":"model","extra":1}"#)["data"],
            json!({"name":"model","extra":1})
        );
    }

    #[test]
    fn rust_supplies_object_arguments_for_tools() {
        assert_eq!(
            answer("ToolArguments", r#"{"x":1}"#)["data"],
            json!({"x":1})
        );
        // no arguments: absent, null, and the empty text a provider sends
        for value in ["", "null", r#""""#] {
            assert_eq!(
                answer("ToolArguments", value)["data"],
                json!({}),
                "{value:?}"
            );
        }
        // anything else is refused, so that no tool runs with arguments the model did not send
        for value in ["[]", "42", "true", r#""text""#, "{oops"] {
            let answered = answer("ToolArguments", value);
            assert_eq!(answered["ok"], false, "{value}: {answered}");
            assert_eq!(answered["code"], "invalid_argument", "{value}: {answered}");
        }
    }

    #[test]
    fn rust_partitions_open_fields_and_rejects_null() {
        assert_eq!(
            answer("WireFields", r#"{"keys":["id","other"],"known":["id"]}"#),
            json!({"ok": true, "data": ["other"]})
        );
        assert_eq!(
            answer("WireFields", r#"{"keys":null,"known":[]}"#)["code"],
            "decode_failed"
        );
    }

    #[test]
    fn rust_classifies_every_json_number_literal() {
        for (literal, kind) in [
            ("150", "Integer53"),
            ("-150", "Integer53"),
            ("9007199254740991", "Integer53"),
            ("-9007199254740991", "Integer53"),
            ("9007199254740992", "Integer64"),
            ("-9007199254740992", "Integer64"),
            ("-9007199254740993", "Integer64"),
            ("9223372036854775807", "Integer64"),
            ("-9223372036854775808", "Integer64"),
            ("9223372036854775808", "WideInteger"),
            ("-9223372036854775809", "WideInteger"),
            ("1180591620717411303424", "WideInteger"),
            ("-1180591620717411303424", "WideInteger"),
            ("150.0", "Float"),
            ("1.5", "Float"),
            ("2.5e-1", "Float"),
            ("1e3", "Float"),
            ("1E3", "Float"),
        ] {
            assert_eq!(
                answer("JsonNumber", literal),
                json!({"ok": true, "data": {"variant": kind}}),
                "{literal}"
            );
        }
        assert_eq!(answer("JsonNumber", "\"1\"")["code"], "invalid_argument");
    }

    #[test]
    fn rust_selects_host_number_actions_and_reports_union_mismatches() {
        assert_eq!(
            answer(
                "JsonNumbers",
                r#"{"host_actions":[1,9007199254740993,1.5,1180591620717411303424]}"#
            ),
            json!({"ok":true,"data":{"variant":"JsonNumbers","actions":[
                {"parse":"number","wire":"number"},{"parse":"bigint","wire":"raw"},
                {"parse":"number","wire":"raw"},{"parse":"bigint","wire":"raw"}
            ]}})
        );
        assert_eq!(
            answer("ContentPart", r#"{"type":"unknown"}"#)["code"],
            "decode_failed"
        );
    }

    #[test]
    fn rust_classifies_the_numbers_of_one_text_in_one_answer() {
        assert_eq!(
            answer(
                "JsonNumbers",
                "[1, 9007199254740993, 1180591620717411303424, 150.0, -1e3]"
            ),
            json!({"ok": true, "data": {"variant": "JsonNumbers",
                   "kinds": ["Integer53", "Integer64", "WideInteger", "Float", "Float"],
                   "floats": ["1.0", "9007199254740993.0", "1180591620717411303424.0", "150.0", "-1e+3"]}})
        );
        assert_eq!(
            answer("JsonNumbers", "[]"),
            json!({"ok": true, "data": {"variant": "JsonNumbers", "kinds": [], "floats": []}})
        );
        for refused in ["1", "[1, \"2\"]", "[null]", "{}"] {
            assert_eq!(
                answer("JsonNumbers", refused)["code"],
                "invalid_argument",
                "{refused}"
            );
        }
    }

    #[test]
    fn rust_decides_how_long_a_cancellation_wait_lasts() {
        for (timeout, variant, milliseconds) in [
            ("null", "Unlimited", 2_147_483_647u64),
            ("0", "Limited", 0),
            ("-0.0", "Limited", 0),
            ("0.05", "Limited", 50),
            ("0.0004", "Limited", 1),
            ("2", "Limited", 2000),
            ("1e300", "Limited", 2_147_483_647),
            ("2147483.647", "Limited", 2_147_483_647),
        ] {
            assert_eq!(
                answer("WaitTimeout", timeout),
                json!({"ok": true, "data": {"variant": variant, "milliseconds": milliseconds}}),
                "{timeout}"
            );
        }
        for refused in [
            "-1",
            "-0.001",
            "\"1\"",
            "true",
            "NaN",
            "Infinity",
            "-Infinity",
        ] {
            let refusal = answer("WaitTimeout", refused);
            assert_eq!(refusal["ok"], false, "{refused}");
            assert_eq!(refusal["code"], "invalid_argument", "{refused}");
        }
        assert_eq!(
            answer("WaitTimeout", "NaN")["error"],
            "payload contains a non-finite number (NaN or Infinity)"
        );
        assert_eq!(
            answer("WaitTimeout", "-1")["error"],
            "the timeout must be a non-negative number of seconds"
        );
    }

    #[test]
    fn a_success_where_a_failure_was_promised_is_malformed() {
        let answered = super::failure(r#"{"ok":true,"data":1}"#);
        assert_eq!(answered["ok"], false);
        assert_eq!(answered["code"], "envelope_malformed");
        let kept = super::failure(r#"{"ok":false,"error":"no","code":"closed"}"#);
        assert_eq!(kept["error"], "no");
    }

    #[test]
    fn an_opened_handle_is_read_from_the_member_asked_for() {
        assert_eq!(
            answer("OpenedHandle:run_handle", r#"{"run_handle":"r1"}"#)["data"]["handle"],
            "r1"
        );
        assert_eq!(
            answer("OpenedHandle:stream", r#"{"handle":"h1"}"#)["code"],
            "no_handle"
        );
    }

    #[test]
    fn an_opened_handle_is_a_text_that_is_not_empty() {
        assert_eq!(
            answer("OpenedHandle", "{\"handle\":\"h1\"}"),
            json!({"ok": true, "data": {"variant": "OpenedHandle", "handle": "h1"}})
        );
        for refused in [
            "{}",
            "{\"handle\":\"\"}",
            "{\"handle\":null}",
            "{\"handle\":1}",
            "null",
            "[]",
        ] {
            assert_eq!(
                answer("OpenedHandle", refused)["code"],
                "no_handle",
                "{refused}"
            );
        }
    }

    #[test]
    fn an_open_handle_answer_names_the_handle_or_fails() {
        assert_eq!(
            answer("OpenedHandle", r#"{"handle":"h1"}"#)["data"],
            json!({"variant":"OpenedHandle", "handle":"h1"})
        );
        for input in [
            "{}",
            r#"{"handle":""}"#,
            r#"{"handle":null}"#,
            r#"{"handle":1}"#,
            "null",
            "[]",
        ] {
            assert_eq!(answer("OpenedHandle", input)["code"], "no_handle");
        }
    }

    #[test]
    fn the_interrupt_check_interval_is_rusts_answer() {
        // How often a host's blocking wait wakes for its runtime's interrupts is decided here, not in an SDK.
        assert_eq!(
            answer("InterruptCheck", "null"),
            json!({"ok": true, "data": {"variant": "Every", "milliseconds": 50}})
        );
    }
}

#[cfg(test)]
mod storage_union_tests {
    use super::super::c_api::union_variant;
    use serde_json::{json, Value};

    /// `ish_ffi_union_variant("StorageRequest", ..)` accepts exactly the members `host-callbacks.json` declares.
    #[test]
    fn storage_request_variants_match_the_host_callbacks_schema() {
        let schema: Value =
            serde_json::from_str(include_str!("../../schemas/host-callbacks.json")).unwrap();
        fn defs(value: &Value) -> Option<&Value> {
            match value {
                Value::Object(map) => {
                    if map.get("StorageQuery").is_some_and(Value::is_object) {
                        return Some(value);
                    }
                    map.values().find_map(defs)
                }
                Value::Array(items) => items.iter().find_map(defs),
                _ => None,
            }
        }
        let defs = defs(&schema)
            .expect("StorageRequest variants")
            .as_object()
            .unwrap();
        let mut checked = 0;
        for (name, variant) in defs.iter().filter(|(name, _)| name.starts_with("Storage")) {
            let Some(properties) = variant["properties"].as_object() else {
                continue;
            };
            let mut request = serde_json::Map::new();
            for member in properties.keys() {
                request.insert(
                    member.clone(),
                    if member == "op" {
                        variant["properties"]["op"]["const"].clone()
                    } else {
                        json!(null)
                    },
                );
            }
            assert_eq!(
                union_variant("StorageRequest", &Value::Object(request.clone())),
                Ok(name.as_str()),
                "{name}"
            );
            for required in variant["required"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .filter(|m| *m != "op")
            {
                let mut missing = request.clone();
                missing.remove(required);
                assert!(
                    union_variant("StorageRequest", &Value::Object(missing)).is_err(),
                    "{name} without {required}"
                );
            }
            request.insert("zz_unknown".into(), json!(1));
            assert!(
                union_variant("StorageRequest", &Value::Object(request)).is_err(),
                "{name}"
            );
            checked += 1;
        }
        assert!(checked >= 7);
    }
}

/// The refusal of a cancellable operation whose call was cancelled before it began: nothing of it is done. A run
/// answers for its own cancellation (it has its records to write), and so does a pull of a run's stream (it starts
/// the attached run and takes nothing).
pub(super) fn cancelled_before_start(op: &str) -> Option<String> {
    if matches!(op, "agent.run" | "agent.stream.advance")
        || !super::call_cancellation().is_some_and(|token| token.is_cancelled())
    {
        return None;
    }
    (super::abi_operation_schemas()["operations"][op]["cancellable"] == true)
        .then(|| super::OPERATION_CANCELLED.to_string())
}

#[cfg(test)]
mod cancellable_tests {
    use serde_json::{json, Value};

    /// Every declared operation, called under a token that has fired: it answers cancelled, and neither connects,
    /// runs a command nor writes. A run answers it in its result, with the stop reason `cancelled`.
    /// (`agent.stream.advance` needs a run's stream: tested beside the streams.)
    #[test]
    fn a_cancellable_operation_under_a_cancelled_token_answers_cancelled_and_does_nothing() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let root = tempfile::tempdir().unwrap();
        let made = |op: &str, payload: Value| -> Value {
            let out = super::super::ish_invoke_json(op, &payload.to_string());
            let out: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(out["ok"], true, "{op}: {out}");
            out["data"]["handle"].clone()
        };
        let sandbox = made("sandbox.create", json!({"root_dir": root.path()}));
        let store = made("persistence.create", json!({"mode": "memory"}));
        let model = json!({"provider": "openai_chat", "name": "fixture", "base_url": url,
                           "api_key": "fixture", "retry_attempts": 0});
        let touch = "touch ran";

        let schemas: Value =
            serde_json::from_str(include_str!("../../schemas/operation-schemas.json")).unwrap();
        let mut called = 0;
        for (op, entry) in schemas["operations"].as_object().unwrap() {
            if entry["cancellable"] != true || op == "agent.stream.advance" {
                continue;
            }
            let payload = match op.as_str() {
                "a2a.message.send" => json!({"handle": "x", "message": {}}),
                "agent.run" => json!({"name": "a", "user_prompt": "hi", "model_config": model}),
                "async_fleet.drain" => json!({"handle": "x"}),
                "data_policy.engine.check" => {
                    json!({"handle": "x", "source_tool": "a", "target_tool": "b"})
                }
                "data_policy.engine.sanitize" => json!({"handle": "x", "payload": "p"}),
                "data_policy.engine.unmask" => json!({"handle": "x", "masker_handle": "y"}),
                "events.poll" => json!({"subscription": "x"}),
                "mcp.server.handle" => json!({"handle": "x", "request": {}}),
                "mcp.server.serve_stdio" | "mcp.transport.agent_tools" => json!({"handle": "x"}),
                "mcp.transport.call" => json!({"handle": "x", "action": "list_tools"}),
                "mcp.transport.notify" => json!({"handle": "x", "method": "ping"}),
                "mcp.transport.start_http" => json!({"url": url}),
                "mcp.transport.start_stdio" => {
                    json!({"command": ["touch", root.path().join("ran")]})
                }
                "model.generate" => json!({"model_config": model, "prompt": "hi"}),
                "remote_agent.run" => json!({"url": url, "prompt": "hi"}),
                "sandbox.execute" => json!({"handle": sandbox, "command": touch}),
                "session.events.advance" => json!({"stream": "x"}),
                "web.fetch_page" => json!({"url": url, "allow_private_hosts": true}),
                "workflow.run_step" => json!({"handle": store, "workflow_id": "w",
                    "operation": "sandbox.execute",
                    "input": {"handle": sandbox, "command": touch}}),
                other => panic!("no request for {other}"),
            };
            let token = tokio_util::sync::CancellationToken::new();
            token.cancel();
            let out = super::super::with_call_cancellation(Some(token), || {
                super::super::ish_invoke_json(op, &payload.to_string())
            });
            let out: Value = serde_json::from_str(&out).unwrap();
            if op == "agent.run" {
                assert_eq!(out["ok"], true, "{op}: {out}");
                assert_eq!(out["data"]["stop_reason"], "cancelled", "{op}: {out}");
            } else {
                assert_eq!(out["ok"], false, "{op}: {out}");
                assert_eq!(out["code"], "stream_cancelled", "{op}: {out}");
            }
            called += 1;
        }
        assert_eq!(called, 20);
        assert!(
            matches!(listener.accept(), Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "a cancelled operation connected"
        );
        assert!(
            !root.path().join("ran").exists(),
            "a cancelled operation ran"
        );
    }

    /// The operations `operation-schemas.json` marks `"cancellable": true`, which the descriptor and every SDK follow,
    /// are the ones listed here: adding or dropping the flag is a change made in both places.
    #[test]
    fn the_declared_cancellable_operations_are_the_listed_ones() {
        let schemas: Value =
            serde_json::from_str(include_str!("../../schemas/operation-schemas.json")).unwrap();
        let mut declared: Vec<&str> = schemas["operations"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, entry)| entry["cancellable"] == true)
            .map(|(name, _)| name.as_str())
            .collect();
        declared.sort_unstable();
        assert_eq!(
            declared,
            [
                "a2a.message.send",
                "agent.run",
                "agent.stream.advance",
                "async_fleet.drain",
                "data_policy.engine.check",
                "data_policy.engine.sanitize",
                "data_policy.engine.unmask",
                "events.poll",
                "mcp.server.handle",
                "mcp.server.serve_stdio",
                "mcp.transport.agent_tools",
                "mcp.transport.call",
                "mcp.transport.notify",
                "mcp.transport.start_http",
                "mcp.transport.start_stdio",
                "model.generate",
                "remote_agent.run",
                "sandbox.execute",
                "session.events.advance",
                "web.fetch_page",
                "workflow.run_step",
            ]
        );
        // The entry points that take the call's token (agent runs, streams and workflow sequences are entry
        // classes declared cancellable by the surface; these are the callback entry points).
        let host: Value =
            serde_json::from_str(include_str!("../../schemas/host-callbacks.json")).unwrap();
        let mut entries: Vec<&str> = host["entry_points"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, entry)| entry["cancellable"] == true)
            .map(|(name, _)| name.as_str())
            .collect();
        entries.sort_unstable();
        assert_eq!(
            entries,
            [
                "ish_ffi_call_with_handlers",
                "ish_ffi_transactional_side_effect_run",
                "ish_ffi_workflow_callback_step_run",
                "ish_ffi_workflow_graph_run",
            ]
        );
        // The request has no native token member: cancellation is the call's, not the payload's.
        for name in declared {
            assert!(
                schemas["operations"][name]["request_schema"]["properties"]
                    .get("cancellation_token")
                    .is_none(),
                "{name}"
            );
        }
    }
}
