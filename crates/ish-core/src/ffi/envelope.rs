//! The shape of a failure envelope, and the two operations hosts use instead of deciding it themselves:
//! `ish_ffi_envelope_normalize` (a native answer that crossed the boundary) and `ish_ffi_error_details`
//! (the typed details of an error code).
//!
//! Every failure envelope Rust produces is `{"ok": false, "error": <non-empty string>, "code": <non-empty
//! string>, "details": <JSON object>}`: a failure Rust has no more specific code for carries
//! [`UNCLASSIFIED`], so no host defaults `code` or type-checks `details`.

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// The code of a failure Rust has no more specific code for (`codes` in `schemas/error-codes.json`).
pub(crate) const UNCLASSIFIED: &str = "unclassified_error";

/// The answer when a response cannot be turned into a C string (it holds a NUL byte).
pub(crate) const NUL_BYTE_ENVELOPE: &str =
    r#"{"ok":false,"error":"CString null byte","code":"unclassified_error","details":{}}"#;

const CATALOGUE: &str = include_str!("../../schemas/error-codes.json");

fn catalogue() -> &'static Value {
    static PARSED: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    PARSED.get_or_init(|| serde_json::from_str(CATALOGUE).expect("error-codes.json is JSON"))
}

/// The catalogue type of a code, or the base error for an unknown code.
pub(super) fn error_type(code: &Value) -> Value {
    let entry = code.as_str().and_then(|code| {
        catalogue()["codes"]
            .get(code)
            .or_else(|| catalogue()["host_codes"].get(code))
    });
    json!({"type": entry.and_then(|entry| entry["type"].as_str()).unwrap_or("Ish")})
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

/// The normalised form of native answer text `raw`: a success envelope as it is; a failure envelope with a
/// non-empty `code` ([`UNCLASSIFIED`] when it has none) and object `details` (`{}` when absent or null); and the
/// catalogue's `envelope_malformed` for anything that is not an envelope (not JSON, not an object, an `ok` that
/// is not a boolean, a failure whose `error` is not a string or whose `code` is neither absent, null nor a string,
/// or whose `details` are neither absent, null nor an object).
pub(crate) fn normalize(raw: &str) -> Value {
    let Ok(Value::Object(envelope)) = serde_json::from_str::<Value>(raw) else {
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
    if !envelope.get("error").is_some_and(Value::is_string) || !code_ok || !details_ok {
        return malformed();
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

/// Whether `raw` is a success envelope, which [`normalize`] answers as it is. The whole text is read and nothing of it is kept: text that
/// is not JSON is no envelope.
pub(crate) fn is_success(raw: &str) -> bool {
    serde_json::from_str::<SuccessEnvelope>(raw).is_ok_and(|envelope| envelope.0)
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

/// The typed details of error `code` with `details`, or `None` (absent): the members the code's error class
/// documents (every code of one type contributes; a member two codes describe differently takes any value), each
/// kept only when present with its kind, and answered only when every member the class requires (the ones every
/// one of its codes requires) is present. An unknown code, or details that are not an object, answer `None`.
pub(crate) fn typed_details(code: &str, details: &Value) -> Option<Value> {
    typed_members(code, details).and_then(|(members, complete)| complete.then_some(members))
}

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
            let names: Vec<&str> = sibling["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            required = Some(match required {
                None => names,
                Some(kept) => kept
                    .into_iter()
                    .filter(|name| names.contains(name))
                    .collect(),
            });
        }
    }
    let mut typed = Map::new();
    for (name, schema) in &members {
        if let Some(value) = given
            .get(*name)
            .filter(|value| !value.is_null() && matches_schema(value, schema))
        {
            typed.insert((*name).to_owned(), value.clone());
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
        ];
        for text in texts {
            let read = serde_json::from_str::<Value>(text).ok();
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
        for bad in [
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

    #[test]
    fn typed_details_follow_the_catalogue() {
        let full = json!({"reason": "r", "total_tokens": 7, "total_cost_usd": 0.5, "extra": 1});
        assert_eq!(
            typed_details("budget_exceeded", &full),
            Some(json!({"reason": "r", "total_tokens": 7, "total_cost_usd": 0.5}))
        );
        // A whole-valued float is an integer; a fractional one and a boolean are not; a missing required member is absent.
        assert!(typed_details(
            "budget_exceeded",
            &json!({"reason": "r", "total_tokens": 7.0, "total_cost_usd": 1})
        )
        .is_some());
        assert!(typed_details(
            "budget_exceeded",
            &json!({"reason": "r", "total_tokens": 7.5, "total_cost_usd": 1})
        )
        .is_none());
        assert!(typed_details(
            "budget_exceeded",
            &json!({"reason": "r", "total_tokens": true, "total_cost_usd": 1})
        )
        .is_none());
        assert!(typed_details(
            "budget_exceeded",
            &json!({"reason": "r", "total_tokens": 7})
        )
        .is_none());
        // A mistyped optional member is dropped; the rest stay.
        assert_eq!(
            typed_details("approval_required", &json!({"reason": "r", "kind": 4})),
            Some(json!({"reason": "r"}))
        );
        // A class with no members answers an empty object; a class's requirement is what all its codes require.
        assert_eq!(
            typed_details("runner_closed", &json!({"x": 1})),
            Some(json!({}))
        );
        assert_eq!(
            typed_details(
                "source_register_missing",
                &json!({"reference": "a", "target_tool": "t"})
            ),
            Some(json!({"reference": "a", "target_tool": "t"}))
        );
        // Unknown codes and non-object details are absent, never an error.
        assert_eq!(typed_details("no_such_code", &json!({})), None);
        assert_eq!(typed_details("runner_closed", &json!([1])), None);
        assert_eq!(typed_details("runner_closed", &Value::Null), None);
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
            // Every documented member present with its kind: the class's answer is present and complete.
            let answer = typed_details(code, &Value::Object(sample.clone()));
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
        for (code, details) in [
            (code.as_ptr(), bad.as_ptr()),
            (std::ptr::null(), details.as_ptr()),
            (code.as_ptr(), std::ptr::null()),
        ] {
            let answer =
                call(|| unsafe { super::super::c_api::ish_ffi_error_details(code, details) });
            assert_eq!(answer["ok"], true);
            assert_eq!(answer["data"]["details"], Value::Null);
            assert_eq!(answer["data"]["members"], json!({}));
            assert_eq!(answer["data"]["required"]["code"], "envelope_malformed");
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
    fn rust_restores_nulls_and_partitions_extra_members() {
        assert_eq!(
            answer("WireMissingNulls", r#"{"keys":["a"],"nulls":["a","b"]}"#)["data"],
            json!(["b"])
        );
        assert_eq!(
            answer(
                "WireExtra",
                r#"{"object":{"a":1,"b":2,"extra":{"c":3}},"known":["a"]}"#
            )["data"],
            json!({"b":2,"c":3})
        );
        assert_eq!(
            answer("WireExtra", r#"{"object":{"extra":1},"known":[]}"#)["code"],
            "decode_failed"
        );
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
        for value in ["null", "[]", "42", r#""text""#] {
            assert_eq!(answer("ToolArguments", value)["data"], json!({}));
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
    fn an_opened_handle_is_a_text_that_is_not_empty() {
        assert_eq!(
            answer("OpenedHandle", "{\"handle\":\"h1\"}"),
            json!({"ok": true, "data": {"variant": "OpenedHandle"}})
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

#[cfg(test)]
mod cancellable_tests {
    use serde_json::Value;

    /// The operations whose Rust handler honours the call's cancellation token (`call_cancellation()`) are exactly
    /// those `operation-schemas.json` marks `"cancellable": true`; the descriptor and every SDK follow that flag.
    #[test]
    fn the_declared_cancellable_operations_are_the_ones_that_honour_the_call_token() {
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
