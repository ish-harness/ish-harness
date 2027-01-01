use super::*;
use async_trait::async_trait;

/// Deepest JSON nesting a host parser must accept in a value Rust returns. Hosts whose JSON library
/// takes a depth limit use this value (the generator reads it into `sdks/c/abi/operations.json` as
/// `json_max_depth`); hosts without one use their library default. Rust's own request parser refuses
/// requests nested deeper than serde_json's limit (128), so this bound covers every Rust reply.
pub const HOST_JSON_MAX_DEPTH: usize = 512;

/// The raw details of a typed error, as an envelope: what Rust sent; for one a caller made, which was sent none, the
/// members of its record as written now ([`record_members`]).
pub fn record_details<T: serde::Serialize>(
    sent: &serde_json::Map<String, Value>,
    record: Option<&T>,
) -> String {
    let written = record
        .filter(|_| sent.is_empty())
        .map(serde_json::to_string);
    let members = match written {
        Some(text) => text
            .map_err(|error| error.to_string())
            .and_then(|text| record_members(&text)),
        None => Ok(Value::Object(sent.clone())),
    };
    match members {
        Ok(data) => json!({"ok": true, "data": data}).to_string(),
        Err(error) => error_envelope(error).to_string(),
    }
}

/// The members of a record of details a caller made, from the text a host writes for it: judged as a request is, so a
/// number that is not finite or a lone surrogate is refused with the same words in every SDK.
fn record_members(text: &str) -> Result<Value, String> {
    use super::non_finite::{bare_tokens, floats};
    let mut members = super::parse_request_json(&bare_tokens(&floats(text)))?;
    if let Some(members) = members.as_object_mut() {
        members.retain(|_, value| !value.is_null()); // an unset member of a record
    }
    Ok(members)
}

/// The typed record of an error's details (`ish_ffi_error_details` answers the same): the documented members present
/// with their kind; `null` when a member the code's class requires is missing or of another kind (a record that read
/// zero for it would pass for what was sent); an empty record when the catalogue has none for the code.
pub fn typed_error_details(code: Option<&str>, details: &Value) -> Value {
    let none = json!({}); // details that are no object lack every member
    let given = if details.is_object() { details } else { &none };
    match code.and_then(|code| super::envelope::typed_members(code, given)) {
        Some((members, true)) => members,
        Some((_, false)) => Value::Null,
        None => json!({}),
    }
}

/// The wire marker of a non-finite floating-point value.
pub fn float_marker(value: f64) -> Option<&'static str> {
    super::non_finite::marker(value)
}

/// The message of a Rust host callback panic, including non-string payloads.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

/// The wire report of a host callback failure. The host sends what it holds: the message it could
/// read (`message`), the name of the error's class (`fallback`), and for a typed ISH error its
/// `code` and `details`. An absent or empty message is named by the class, else by Rust's own text;
/// it says nothing about the details, which are left out only when the host could not write them
/// (`details_unwritable`). Only a coded error carries details: the members its class documents
/// ([`super::envelope::reported_details`]).
pub fn host_failure_report(input: &Value) -> Value {
    let text = |name| {
        input
            .get(name)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let message = text("message")
        .or_else(|| text("fallback"))
        .unwrap_or("host callback failed");
    let mut report = json!({"type": "HostError", "message": message});
    if let Some(code) = text("code") {
        // A pause whose record cannot be read is no pause: the call ends instead.
        let unwritable = input["details_unwritable"] == true;
        if let Some(why) =
            super::host_failure::no_pause(code, &input["details"], unwritable, message)
        {
            report["code"] = json!(ish_data_plane::host_error::HOST_CALLBACK_FAILED);
            report["details"] = json!({"message": why});
            report["message"] = json!(why);
            report["ends_call"] = json!(ish_data_plane::host_error::ends_call_mark());
            return report;
        }
        report["code"] = json!(code);
        // details the host could not encode are not sent: the code and message are
        report["details"] = input
            .get("details")
            .filter(|_| !unwritable)
            .map_or(Value::Null, |details| {
                super::envelope::reported_details(code, details)
            });
    }
    report
}

/// Encode bytes as the canonical standard, padded wire representation.
pub fn encode_base64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Replace the internal floating-point markers in serialized wire text.
pub fn finish_wire_text(text: &str) -> String {
    super::non_finite::bare_tokens(text)
}

/// Decode standard, padded base64 using the wire codec.
pub fn decode_base64(text: &str) -> Result<Vec<u8>, base64::DecodeError> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(text)
}

/// Serialize a host value with the wire codec's nesting limit.
pub fn write_wire<T: serde::Serialize + ?Sized>(
    value: &T,
    writer: impl std::io::Write,
) -> Result<(), serde_json::Error> {
    serde::Serializer::serialize_some(
        &mut serde_json::Serializer::with_formatter(writer, BoundedText::default()),
        value,
    )
}

/// Predicates for omitting plain values on the wire.
pub fn wire_is_false(value: &bool) -> bool {
    !*value
}
pub fn wire_is_zero(value: &i64) -> bool {
    *value == 0
}
pub fn wire_is_zero_float(value: &f64) -> bool {
    *value == 0.0
}
pub fn wire_is_default<T: serde::Serialize + Default>(value: &T) -> bool {
    matches!((serde_json::to_value(value), serde_json::to_value(T::default())), (Ok(a), Ok(b)) if a == b)
}

/// Convert a serialized value only after checking its depth, before serde's value tree recurses.
pub fn wire_value<T: serde::Serialize + ?Sized>(value: &T) -> Result<Value, serde_json::Error> {
    write_wire(value, std::io::sink())?;
    serde_json::to_value(value)
}

/// The containers a value may nest (runtime.json json_codec.max_depth).
static MAX_DEPTH: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
    super::abi_operation_schemas()["json_depth"]["written"]
        .as_u64()
        .expect("the wire schema declares its depth") as usize
});

/// Writes compact JSON and stops at the first container past `MAX_DEPTH` (`encode_failed`), so no value is followed deeper than that.
#[derive(Default)]
struct BoundedText(usize);

impl BoundedText {
    fn open<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        bracket: &[u8],
    ) -> std::io::Result<()> {
        self.0 += 1;
        (self.0 <= *MAX_DEPTH)
            .then_some(())
            .ok_or(std::io::ErrorKind::InvalidData)?;
        writer.write_all(bracket)
    }

    fn close<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        bracket: &[u8],
    ) -> std::io::Result<()> {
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
fn wire_walk_depth(input: &Value) -> bool {
    input["containers"]
        .as_u64()
        .is_some_and(|depth| depth <= *MAX_DEPTH as u64)
        && input["cycle"] == false
}

/// Check the nesting of encoded text without interpreting string contents.
fn wire_depth(text: &str) -> bool {
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else {
            match byte {
                b'"' => quoted = true,
                b'[' | b'{' => {
                    depth += 1;
                    if depth > *MAX_DEPTH {
                        return false;
                    }
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    true
}

/// Standard C-ABI entry point for P/Invoke (C#), JNA/JNI/Panama (Java), Koffi/FFI (TypeScript/Node), cgo (Go).
#[no_mangle]
pub extern "C" fn ish_ffi_abi_version() -> u32 {
    // Every host calls this first. From here on Rust threads may run at any time, so the library
    // stays mapped even if the host unloads it (see `pin`).
    super::pin::pin_library();
    0x0007_0000
}

/// Decides whether this library can serve a host built for ABI `major`.`minor`: the major must be equal and the
/// library's minor at least `minor`. Answers an envelope: `{"ok":true,"data":{"major","minor"}}` (the library's own
/// version), or the failure `library_abi_mismatch` (see `host_codes` in `schemas/error-codes.json`) with the
/// library's version as `details.found`. Hosts call this once after loading the library and before they bind
/// anything else; release the answer with ish_ffi_free.
#[no_mangle]
pub extern "C" fn ish_ffi_abi_check(major: u32, minor: u32) -> *mut c_char {
    super::extracted_leftovers::remove();
    let found = super::abi_hooks::abi_version(ish_ffi_abi_version());
    let (have_major, have_minor) = (found >> 16, found & 0xFFFF);
    let answer = if have_major == major && have_minor >= minor {
        json!({"ok": true, "data": {"major": have_major, "minor": have_minor}})
    } else {
        super::host_failure::host_code_envelope(
            "library_abi_mismatch",
            json!({"found": format!("0x{found:08X}"), "major": major, "minor": minor}),
        )
    };
    CString::new(answer.to_string())
        .expect("an envelope has no NUL")
        .into_raw()
}

/// Allocate a process-unique ID for a host's callback failure lifetime.
pub fn host_cause_session_id() -> u64 {
    super::pump::ish_ffi_session_id()
}

/// Retain the callback's host exception for this session.
pub fn host_cause_keep(session: u64, id: u64) {
    super::host_causes::keep(session, id);
}

/// Take a cause belonging to this session.
pub fn host_cause_take_local(session: u64, id: u64) -> (bool, bool) {
    super::host_causes::take_local(session, id)
}

/// Drop an active cause belonging to this session.
pub fn host_cause_drop(session: u64, id: u64) -> bool {
    super::host_causes::drop_id(session, id)
}

/// Retain the session's causes after its stream has finished.
pub fn host_cause_retire(session: u64) {
    super::host_causes::retire(session);
}

/// Release the session's causes, returning the host IDs to discard.
pub fn host_cause_forget(session: u64) -> Vec<u64> {
    super::host_causes::forget(session)
}

/// Rust-side union variant selection for `Condition`, `ContentPart` and `StorageRequest`: returns the variant
/// struct name or `invalid_argument` if the JSON value does not match any variant.
pub fn union_variant(union_name: &str, value: &Value) -> Result<&'static str, String> {
    let Some(object) = value.as_object() else {
        return Err(invalid_argument(format!(
            "data did not match any variant of {union_name}"
        )));
    };
    match union_name {
        "Condition" => {
            super::workflow_graph::check_condition("abi.union.variant", value)?;
            if object.contains_key("all") {
                Ok("ConditionAll")
            } else if object.contains_key("any") {
                Ok("ConditionAny")
            } else if object.contains_key("not") {
                Ok("ConditionNot")
            } else if matches!(
                object.get("op").and_then(Value::as_str),
                Some("exists" | "is_empty")
            ) {
                Ok("ConditionUnary")
            } else {
                Ok("ConditionCompare")
            }
        }
        "ContentPart" => match object.get("type").and_then(Value::as_str) {
            Some("text") => Ok("TextPart"),
            Some("image") => Ok("ImagePart"),
            Some("reasoning") => Ok("ReasoningPart"),
            _ => Err(invalid_argument(format!(
                "data did not match any variant of {union_name}: `type` must be text, image or reasoning"
            ))),
        },
        "StorageRequest" => {
            let op = object.get("op").and_then(Value::as_str).unwrap_or("");
            let (variant, required, known): (&'static str, &[&str], &[&str]) = match op {
                "get" => (
                    "StorageGet",
                    &["op", "collection", "key"],
                    &["op", "collection", "key"],
                ),
                "put" => (
                    "StoragePut",
                    &["op", "collection", "key", "record"],
                    &["op", "collection", "key", "record"],
                ),
                "put_if" => (
                    "StoragePutIf",
                    &["op", "collection", "key", "record", "expected_revision"],
                    &["op", "collection", "key", "record", "expected_revision"],
                ),
                "query" => (
                    "StorageQuery",
                    &[
                        "op",
                        "collection",
                        "filters",
                        "order_by",
                        "descending",
                        "limit",
                    ],
                    &[
                        "op",
                        "collection",
                        "filters",
                        "order_by",
                        "descending",
                        "limit",
                    ],
                ),
                "scan" => ("StorageScan", &["op", "collection"], &["op", "collection"]),
                "delete" => (
                    "StorageDelete",
                    &["op", "collection", "key"],
                    &["op", "collection", "key"],
                ),
                "workflow_adapter" => (
                    "StorageWorkflowAdapter",
                    &["op", "method", "arguments"],
                    &["op", "method", "arguments"],
                ),
                _ => {
                    return Err(invalid_argument(
                        "data did not match any variant of StorageRequest",
                    ))
                }
            };
            if let Some(missing) = required.iter().find(|k| !object.contains_key(**k)) {
                return Err(invalid_argument(format!(
                    "StorageRequest missing required member '{missing}'"
                )));
            }
            if let Some(unknown) = object.keys().find(|k| !known.contains(&k.as_str())) {
                return Err(invalid_argument(format!(
                    "StorageRequest has unexpected member '{unknown}'"
                )));
            }
            Ok(variant)
        }
        _ => Err(invalid_argument(format!("unknown union '{union_name}'"))),
    }
}

/// The longest delay, in milliseconds, every host timer accepts (the largest signed 32-bit integer, about 24.8 days):
/// the longest a caller's `Cancellation.wait` timeout is honoured and the delay an unlimited wait arms.
pub const WAIT_TIMER_LIMIT_MS: u64 = 2_147_483_647;

/// The magnitude up to which an integer is exact in an IEEE double (2^53 - 1).
const EXACT_DOUBLE_INTEGER: i128 = 9_007_199_254_740_991;

/// `JsonNumber`: which kind of number the JSON literal `value` is:
/// - `Integer53`: an integer (no fraction or exponent) within 2^53 - 1 (exact in IEEE-754 double and i64)
/// - `Integer64`: an integer beyond 2^53 - 1 that fits in signed 64-bit (`i64`)
/// - `WideInteger`: an integer beyond signed 64-bit (exact digits only)
/// - `Float`: a fraction or an exponent
///
/// Every host that cannot keep every integer exact in its native number asks Rust instead of reading the literal itself.
pub(super) fn json_number_kind(value: &Value) -> Result<&'static str, String> {
    let Value::Number(number) = value else {
        return Err(invalid_argument("a JSON number is required"));
    };
    let literal = number.to_string();
    if literal.contains(['.', 'e', 'E']) {
        Ok("Float")
    } else if literal
        .parse::<i128>()
        .is_ok_and(|whole| whole.unsigned_abs() <= EXACT_DOUBLE_INTEGER.unsigned_abs())
    {
        Ok("Integer53")
    } else if literal.parse::<i64>().is_ok() {
        Ok("Integer64")
    } else {
        Ok("WideInteger")
    }
}

/// `JsonNumbers`: the kind of each JSON number literal of the array `value`, in its order (see [`json_number_kind`]). A host that
/// decodes one JSON text asks once for all the numbers of the text.
fn json_number_kinds(value: &Value) -> Result<Vec<&'static str>, String> {
    let Value::Array(numbers) = value else {
        return Err(invalid_argument("a JSON array of numbers is required"));
    };
    numbers.iter().map(json_number_kind).collect()
}

fn json_float_literals(value: &Value, kinds: &[&str]) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .zip(kinds)
        .map(|(number, kind)| {
            let literal = number.to_string();
            if *kind == "Float" {
                literal
            } else {
                format!("{literal}.0")
            }
        })
        .collect()
}

/// `WaitTimeout`: how long `Cancellation.wait(timeout)` waits, as `milliseconds` in every answer: a non-negative number of
/// seconds is `Limited`, rounded up to the millisecond and no more than [`WAIT_TIMER_LIMIT_MS`] (a longer timeout waits that
/// long); `null` is `Unlimited`, the longest wait; a negative, non-finite or non-number timeout is invalid_argument. Every
/// SDK waits exactly these milliseconds (or until cancelled) with its language's own timer.
fn wait_timeout(value: &Value) -> Result<(&'static str, u64), String> {
    match value {
        Value::Null => Ok(("Unlimited", WAIT_TIMER_LIMIT_MS)),
        Value::Number(number) => match number.as_f64() {
            Some(seconds) if seconds >= 0.0 => {
                let milliseconds = (seconds * 1000.0).ceil();
                Ok((
                    "Limited",
                    if milliseconds >= WAIT_TIMER_LIMIT_MS as f64 {
                        WAIT_TIMER_LIMIT_MS
                    } else {
                        milliseconds as u64
                    },
                ))
            }
            _ => Err(invalid_argument(
                "the timeout must be a non-negative number of seconds",
            )),
        },
        _ => Err(invalid_argument(
            "the timeout must be a non-negative number of seconds",
        )),
    }
}

/// `InterruptCheck`: how often, in `milliseconds`, a host's blocking wait for a call wakes so that its runtime can deliver an
/// interrupt (Python raises Ctrl-C's KeyboardInterrupt only between waits, and on Windows a lock wait does not end for one). It
/// is not a timeout: the host waits again until the call ends.
pub(super) const INTERRUPT_CHECK_MS: u64 = 50;

/// The unsigned id in a named wire member, when supplied as an integer.
pub fn wire_selected_id(value: &Value, field: &str) -> Option<u64> {
    value.get(field).and_then(Value::as_u64)
}

/// Whether a completion bridge accepted the host's action.
pub fn host_completion_accepted(status: i32) -> bool {
    status == super::completion::COMPLETION_OK
}

/// Whether a worker may serve a callback after placing it on no loop.
pub fn host_completion_start(status: i32) -> bool {
    status != super::completion::COMPLETION_ALREADY_COMPLETED
}

/// The completion mask for a call, including Rust's blocking-call bit when needed.
pub fn host_call_mask(mask: u32, allow_async: bool) -> u32 {
    mask | if allow_async {
        0
    } else {
        super::completion::SPAWN_BLOCKING_CALL
    }
}

/// The answer data of a host value Rust classifies (`JsonNumber`, `JsonNumbers`, `WaitTimeout`), shows (`DebugText`) or
/// writes (`BareTokens`), or of a host question Rust answers (`InterruptCheck`, whatever the value), or None for another union name.
fn host_value_answer(name: &str, raw: &str) -> Option<Result<Value, String>> {
    let decode = || super::parse_wrapped_request(raw, super::WRAPPER_DEPTH);
    if let Some(kind) = name.strip_prefix("HostStatus:") {
        return Some(decode().and_then(|value| super::completion::host_status(kind, value)));
    }
    match name {
        "HostMcpRegister" => Some(
            decode()
                .and_then(|value| super::mcp_bindings::register(&value, super::global_registry())),
        ),
        "CreatorChoice" => Some(decode().and_then(super::creator_plan::choice)),
        "CreatorProject" => Some(decode().and_then(super::creator_plan::project)),
        "HostPreflight" => Some(decode().and_then(super::host_open::preflight)),
        "HostNotify" => Some(decode().and_then(super::host_notify::command)),
        "HostRequire" => {
            Some(decode().and_then(|value| super::host_argument_checks::require_answer(&value)))
        }
        "HostHandle" => Some(decode().and_then(super::host_handle::host_handle_command)),
        "RecordDetails" => Some(record_members(raw).map(|members| json!({"members": members}))),
        "HostBindings" => Some(decode().and_then(super::host_dispatch::bindings)),
        "HostRegistration" => Some(decode().and_then(super::host_dispatch::registration)),
        "HostDispatch" => Some(decode().and_then(super::host_dispatch::select)),
        "HostSelected" => Some(decode().and_then(super::host_dispatch::selected)),
        "HostCauses" => Some(decode().and_then(super::host_causes::command)),
        "HostAwait" => Some(decode().and_then(super::host_await::host_await)),
        "HostListeners" => Some(decode().and_then(super::host_listeners::listener_command)),
        "HostRouting" => Some(decode().and_then(super::host_routing::command)),
        "HostStorage" => Some(decode().and_then(super::host_storage::command)),
        "StreamDisposition" => Some(
            decode()
                .and_then(|outcome: Value| super::stream_cursor::requested_disposition(&outcome)),
        ),
        "HostStream" => Some(decode().and_then(super::foreign_stream::command)),
        "ChildToken" => Some(decode().and_then(|value| {
            // no parent: the token stands alone
            let parent = if value.is_null() {
                Some(0)
            } else {
                value.as_u64()
            };
            let parent = parent.ok_or("invalid parent token")?;
            cancellation_child(parent).map(|id| json!({"id": id}))
        })),
        // the typed members may hold floats a host wrote as their bits (`WireFloats`)
        "WireBeside" => Some(
            super::parse_wrapped_request(&super::non_finite::floats(raw), super::WRAPPER_DEPTH)
                .and_then(super::host_wire::wire_beside),
        ),
        "CallMask" => Some(decode().and_then(|value| {
            let mask = value[0]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or("invalid mask")?;
            let allow_async = value[1].as_bool().ok_or("invalid async flag")?;
            Ok(json!({"mask": host_call_mask(mask, allow_async)}))
        })),
        "CallEnvelope" => Some(decode().and_then(super::host_envelope::call_envelope)),
        "HostRegisteredBody" => Some(decode().and_then(super::host_envelope::registered_body)),
        "HostNestedGroup" => Some(decode().and_then(super::host_envelope::nested_group)),
        "HostPumpSpawn" => Some(decode().and_then(super::pump::host_pump_spawn)),
        "HostPump" => Some(decode().and_then(super::pump::host_pump)),
        "HostNestedMembers" => Some(decode().and_then(super::host_envelope::nested_members)),
        "JsonNumber" => Some(
            decode()
                .and_then(|value| json_number_kind(&value))
                .map(|variant| json!({"variant": variant})),
        ),
        "JsonNumbers" => Some(decode().and_then(|value| {
            if let Some(numbers) = value.get("host_actions") {
                let kinds = json_number_kinds(numbers)?;
                let actions: Vec<_> = kinds
                    .iter()
                    .map(|kind| match *kind {
                        "Integer64" | "WideInteger" => json!({"parse": "bigint", "wire": "raw"}),
                        "Float" => json!({"parse": "number", "wire": "raw"}),
                        _ => json!({"parse": "number", "wire": "number"}),
                    })
                    .collect();
                return Ok(json!({"variant": "JsonNumbers", "actions": actions}));
            }
            let kinds = json_number_kinds(&value)?;
            let floats = json_float_literals(&value, &kinds);
            Ok(json!({"variant": "JsonNumbers", "kinds": kinds, "floats": floats}))
        })),
        "WaitTimeout" => Some(decode().and_then(|value| wait_timeout(&value)).map(
            |(variant, milliseconds)| json!({"variant": variant, "milliseconds": milliseconds}),
        )),
        // The text is read as a host's answer is (a non-finite number is allowed): debug text shows its names all the same.
        // `DebugValues` is for a host that knows the value is not a list of its name-value pairs: no name of a pair is shown.
        "ErrorType" => Some(decode().map(|code| super::envelope::error_type(&code))),
        // Read as `DebugText` reads, so a NaN among the members does not hide them all.
        "DebugObject" => Some(
            super::parse_host_json(raw)
                .map_err(|error| error.to_string())
                .and_then(super::debug_text::object),
        ),
        "DebugText" | "DebugValues" => Some(Ok(super::debug_text::answer(name, raw))),
        "BareTokens" => Some(Ok(
            json!({"variant": "BareTokens", "text": super::non_finite::bare_tokens(&super::non_finite::floats(raw))}),
        )),
        "InterruptCheck" => Some(Ok(
            json!({"variant": "Every", "milliseconds": INTERRUPT_CHECK_MS}),
        )),
        _ => None,
    }
}

/// What `WirePresence` does with one member: `value`, `null` or `omit`.
pub(super) fn presence_action(v: &Value) -> &'static str {
    // `value` is the wire value itself, where the host holds it undecoded.
    let unset = v["unset"] == true
        || v.get("value").is_some_and(Value::is_null)
        || (v["generated"] == true && v["typed_nil"] == true)
        || (v["plain"] == true && v["empty_text"] == true);
    if v["set"] == true && !unset {
        "value"
    } else if v["null"] == true {
        "null"
    } else {
        "omit"
    }
}

/// `OpenedHandle`: the data an open call answered. It names what was opened by a `handle` (`OpenedHandle:<member>`: by that
/// member), a text that is not empty: the success envelope repeats it as `handle`, and anything else is the host failure `no_handle`.
fn opened_handle(raw: &str, member: &str) -> Result<Value, String> {
    let data = super::parse_host_json(raw).map_err(|error| error.to_string())?;
    match data.get(member).and_then(Value::as_str) {
        Some(handle) if !handle.is_empty() => {
            Ok(json!({"ok": true, "data": {"variant": "OpenedHandle", "handle": handle}}))
        }
        _ => super::host_failure::checked_host_code_envelope("no_handle", json!({})),
    }
}

/// Decides which variant of a Rust union (`Condition` or `StorageRequest`) `value_json` belongs to, or classifies a host
/// value: `JsonNumber` (Integer53, Integer64, WideInteger or Float), `JsonNumbers` (an array of number literals, with the kind of
/// each as `kinds`) and `WaitTimeout` (Unlimited or Limited, with `milliseconds`). `InterruptCheck` answers how often a host's
/// blocking wait wakes for its runtime's interrupts (`Every`, with `milliseconds`). `DebugText` answers what debug text shows
/// of a secret member, as `shown`. `BareTokens` answers, as
/// `text`, the JSON text given with the literals that stand for non-finite numbers written as `NaN`, `Infinity` and `-Infinity`.
/// A question that names, under the member `\u0000undeclared`, what a call was given that its surface does not declare
/// is refused (`invalid_argument`); `Declared` asks only that.
/// `OpenedHandle` answers the host failure `no_handle` for the data of an open call that names no handle.
///
/// Answers `{"ok":true,"data":{"variant":"<VariantName>"}}` or an `invalid_argument` error envelope.
///
/// # Safety
/// `union_name` and `value_json` must each be null or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_union_variant(
    union_name: *const c_char,
    value_json: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        union_variant_answer(union_name, value_json)
    }))
    .unwrap_or_else(|_| {
        answer_text(error_envelope(
            "Rust core panicked while answering a host question".to_string(),
        ))
    })
}

/// [`ish_ffi_union_variant`], whose panic that export turns into a failure envelope.
///
/// # Safety
/// As the export.
unsafe fn union_variant_answer(
    union_name: *const c_char,
    value_json: *const c_char,
) -> *mut c_char {
    let answer = if union_name.is_null() || value_json.is_null() {
        error_envelope(invalid_argument("union_name and value_json are required"))
    } else {
        let name = CStr::from_ptr(union_name).to_string_lossy();
        let raw = CStr::from_ptr(value_json).to_string_lossy();
        crate::ffi::trace_union_call(&name);
        if let Some(fault) = super::abi_hooks::union_fault(&name) {
            return answer_text(error_envelope(fault));
        }
        #[cfg(test)]
        assert!(name != "TestPanic", "a test asked this export to panic");
        // text that is not JSON (a lone surrogate included) is refused, never read as null
        let refused = |error: serde_json::Error| {
            answer_text(error_envelope(invalid_argument(super::invalid_json(
                &error,
            ))))
        };
        if name == "WirePlainText" {
            return match serde_json::from_str::<Option<String>>(&raw) {
                Ok(value) => {
                    answer_text(json!({"ok": true, "data": value.filter(|s| !s.is_empty())}))
                }
                Err(error) => refused(error),
            };
        }
        if name == "WireRoutes" {
            let input = match serde_json::from_str::<Value>(&raw) {
                Ok(input) => input,
                Err(error) => return refused(error),
            };
            let routes = input.get("routes");
            let fallback = if input["open"].as_bool().unwrap_or(false) {
                "extra"
            } else {
                "drop"
            };
            let selected = input["keys"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|key| {
                    // `filled` names the members the host fills: they are kept hidden.
                    if input["filled"]
                        .as_array()
                        .is_some_and(|all| all.contains(key))
                    {
                        return "hidden";
                    }
                    key.as_str()
                        .and_then(|key| routes.and_then(|routes| routes.get(key)))
                        .and_then(Value::as_str)
                        .unwrap_or(fallback)
                })
                .collect::<Vec<_>>();
            // `grouped` asks for the keys of each route instead of the route of each key.
            if input["grouped"] == true {
                let mut groups = json!({"known": [], "hidden": [], "extra": [], "drop": []});
                for (key, route) in input["keys"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .zip(&selected)
                {
                    if let Some(group) = groups[*route].as_array_mut() {
                        group.push(key.clone());
                    }
                }
                return answer_text(json!({"ok": true, "data": groups}));
            }
            if input["placement"] == true {
                let placement = if !selected.contains(&"extra") {
                    "drop"
                } else if input["keep"] == true {
                    "hidden"
                } else {
                    "member"
                };
                return answer_text(
                    json!({"ok": true, "data": {"routes": selected, "placement": placement}}),
                );
            }
            return answer_text(json!({"ok": true, "data": selected}));
        }
        if let Some(kind) = name.strip_prefix("WireType:") {
            let value = serde_json::from_str::<Value>(&raw).ok();
            let valid = value.as_ref().is_some_and(|value| match kind {
                "s" | "e" | "y" => value.is_string(),
                "b" => value.is_boolean(),
                "l" => value.as_i64().is_some(),
                "o" => value.is_object(),
                "a" => value.is_array(),
                "i" => value
                    .as_number()
                    .is_some_and(|number| !number.to_string().contains(['.', 'e', 'E'])),
                "n" => value.is_number(),
                _ => false,
            });
            return answer_text(if valid {
                json!({"ok": true, "data": null})
            } else {
                super::host_failure::host_code_envelope("decode_failed", json!({}))
            });
        }
        if let Some(shapes) = name.strip_prefix("WireAlternative:") {
            if let Err(error) = serde_json::from_str::<Value>(&raw) {
                return refused(error);
            }
            let shapes = serde_json::from_str::<Vec<String>>(shapes).ok();
            let value = serde_json::from_str::<Value>(&raw).ok();
            let index = shapes
                .as_ref()
                .zip(value.as_ref())
                .and_then(|(shapes, value)| {
                    if value.is_null() {
                        return None;
                    }
                    let shape = if value.is_object() {
                        Some("object")
                    } else if value.is_string() {
                        Some("text")
                    } else {
                        None
                    };
                    match shape {
                        Some(shape) => shapes.iter().position(|candidate| candidate == shape),
                        None => (!shapes.is_empty()).then_some(0),
                    }
                });
            return answer_text(json!({"ok": true, "data": {"index": index}}));
        }
        if name == "HostKind" {
            if let Err(error) = serde_json::from_str::<Value>(&raw) {
                return refused(error);
            }
            let input = serde_json::from_str::<Value>(&raw).ok();
            // A value of the constructed class itself is an object of its members.
            let own = input
                .as_ref()
                .is_some_and(|v| v["class"].is_string() && v["class"] == v["type"]);
            let kind = match input
                .as_ref()
                .and_then(|v| v.get("tag"))
                .and_then(Value::as_str)
            {
                Some("[object Object]") => "object",
                Some("[object Array]") => "array",
                Some("[object Null]" | "[object Undefined]") => "null",
                _ => match input
                    .as_ref()
                    .and_then(|v| v.get("type"))
                    .and_then(Value::as_str)
                {
                    // JavaScript's `typeof` and Python's type names
                    Some("undefined" | "NoneType") => "null",
                    Some("string" | "str") => "string",
                    Some("number" | "bigint" | "int" | "float") => "number",
                    Some("boolean" | "bool") => "bool",
                    Some("function" | "method" | "builtin_function_or_method") => "callable",
                    Some("dict") => "object",
                    _ if own => "object",
                    Some("list" | "tuple") => "array",
                    _ => "other",
                },
            };
            // A constructor of members takes them once: one object, or by name. A null argument stands for none.
            let count = |field: &str| input.as_ref().and_then(|v| v[field].as_u64()).unwrap_or(0);
            let positional = count("positional");
            if positional > 1 || (positional == 1 && count("named") > 0 && kind != "null") {
                return ffi_error(invalid_argument(
                    "the members are given once: as one object, or by name",
                ));
            }
            return answer_text(json!({"ok": true, "data": {"kind": kind}}));
        }
        if let Some(field) = name.strip_prefix("WireSelectedId:") {
            if let Err(error) = serde_json::from_str::<Value>(&raw) {
                return refused(error);
            }
            let value = serde_json::from_str::<Value>(&raw).ok();
            let key = value
                .as_ref()
                .and_then(|value| wire_selected_id(value, field));
            return answer_text(json!({"ok": true, "data": {"key": key}}));
        }
        if let Some(field) = name.strip_prefix("WireSelected:") {
            if let Err(error) = serde_json::from_str::<Value>(&raw) {
                return refused(error);
            }
            let value = serde_json::from_str::<Value>(&raw).ok();
            let key = value
                .as_ref()
                .and_then(|v| v.get(field))
                .and_then(Value::as_str);
            return answer_text(json!({"ok": true, "data": {"key": key}}));
        }
        if let Some(keys) = name
            .strip_prefix("WireNulls:")
            .or_else(|| name.strip_prefix("WireNullMap:"))
        {
            let keys = serde_json::from_str::<Vec<String>>(keys).ok();
            let value = serde_json::from_str::<Value>(&raw).ok();
            return answer_text(match (keys, value) {
                (Some(keys), Some(Value::Object(value))) if name.starts_with("WireNullMap:") => {
                    let nulls: serde_json::Map<_, _> = keys
                        .into_iter()
                        .filter(|key| value.get(key).is_some_and(Value::is_null))
                        .map(|key| (key, Value::Bool(true)))
                        .collect();
                    json!({"ok": true, "data": nulls})
                }
                (Some(keys), Some(Value::Object(value))) => json!({"ok": true, "data":
                    keys.into_iter().filter(|key| value.get(key).is_some_and(Value::is_null)).collect::<Vec<_>>()}),
                _ => super::host_failure::host_code_envelope("decode_failed", json!({})),
            });
        }
        if let Some(field) = name.strip_prefix("WireShorthand:") {
            let value = serde_json::from_str::<Value>(&raw).ok();
            return answer_text(match value {
                Some(Value::String(text)) => json!({"ok": true, "data": {field: text}}),
                Some(value) => json!({"ok": true, "data": value}),
                None => super::host_failure::host_code_envelope("decode_failed", json!({})),
            });
        }
        if name == "ToolArguments" {
            if raw.trim().is_empty() {
                return answer_text(json!({"ok": true, "data": {}}));
            }
            return match serde_json::from_str::<Value>(&raw) {
                Ok(value) => match ish_data_plane::tool_arguments::argument_object(&value) {
                    Some(members) => answer_text(json!({"ok": true, "data": members})),
                    None => answer_text(error_envelope(invalid_argument(
                        "tool arguments must be a JSON object",
                    ))),
                },
                Err(error) => refused(error),
            };
        }
        if name == "WireMember" {
            let input = serde_json::from_str::<Value>(&raw).ok();
            return answer_text(match input.as_ref() {
                Some(v)
                    if ["nullish", "empty_text", "plain", "sent"]
                        .iter()
                        .all(|key| v[key].is_boolean()) =>
                {
                    let action = if v["nullish"] == true {
                        if v["sent"] == true {
                            "null"
                        } else {
                            "omit"
                        }
                    } else if v["plain"] == true && v["empty_text"] == true {
                        "omit"
                    } else {
                        "value"
                    };
                    json!({"ok": true, "data": action})
                }
                _ => super::host_failure::host_code_envelope("decode_failed", json!({})),
            });
        }
        if name == "WireGoField" {
            let input = serde_json::from_str::<Value>(&raw).ok();
            return answer_text(
                match input
                    .as_ref()
                    .and_then(|v| v.get("options"))
                    .and_then(Value::as_str)
                {
                    Some(options) => {
                        let has = |option| options.split(',').any(|part| part == option);
                        let input = input.as_ref().unwrap();
                        let omitted = (has("omitempty") && input["empty"] == true)
                            || (has("omitzero") && input["zero"] == true);
                        let quoted = has("string") && input["quotable"] == true;
                        json!({"ok": true, "data": {"omit": omitted, "quote": quoted}})
                    }
                    None => super::host_failure::host_code_envelope("decode_failed", json!({})),
                },
            );
        }
        if name == "WireDominant" {
            let fields = serde_json::from_str::<Vec<Value>>(&raw).ok();
            return answer_text(match fields {
                Some(fields)
                    if fields.iter().all(|f| {
                        f["name"].is_string() && f["depth"].is_u64() && f["tagged"].is_boolean()
                    }) =>
                {
                    let mut best: std::collections::BTreeMap<&str, (u64, usize, bool)> =
                        Default::default();
                    for (index, field) in fields.iter().enumerate() {
                        let name = field["name"].as_str().unwrap();
                        let rank = field["depth"].as_u64().unwrap() * 2
                            + u64::from(field["tagged"] != true);
                        match best.get_mut(name) {
                            Some((old, _, shared)) if *old == rank => *shared = true,
                            Some((old, _, _)) if *old < rank => {}
                            _ => {
                                best.insert(name, (rank, index, false));
                            }
                        }
                    }
                    let mut indexes: Vec<_> = best
                        .values()
                        .filter(|(_, _, shared)| !shared)
                        .map(|(_, index, _)| *index)
                        .collect();
                    indexes.sort_unstable();
                    json!({"ok": true, "data": indexes})
                }
                _ => super::host_failure::host_code_envelope("decode_failed", json!({})),
            });
        }
        if name == "WireMissingNulls" {
            let input = serde_json::from_str::<Value>(&raw).ok();
            return answer_text(
                match input
                    .as_ref()
                    .and_then(|v| v.get("keys"))
                    .and_then(Value::as_array)
                    .zip(
                        input
                            .as_ref()
                            .and_then(|v| v.get("nulls"))
                            .and_then(Value::as_array),
                    ) {
                    Some((keys, nulls)) => {
                        json!({"ok": true, "data": nulls.iter().filter(|key| !keys.contains(key)).collect::<Vec<_>>() })
                    }
                    None => super::host_failure::host_code_envelope("decode_failed", json!({})),
                },
            );
        }
        if name == "WirePresence" {
            let values = super::read_wrapped::<Value>(&raw, super::WRAPPER_DEPTH).ok();
            return answer_text(match values.as_ref().and_then(Value::as_array) {
                Some(values)
                    if values
                        .iter()
                        .all(|v| v["set"].is_boolean() && v["null"].is_boolean()) =>
                {
                    let actions: Vec<_> = values.iter().map(presence_action).collect();
                    json!({"ok": true, "data": actions})
                }
                _ => super::host_failure::host_code_envelope("decode_failed", json!({})),
            });
        }
        if name == "WireRecord" {
            let value = serde_json::from_str::<Value>(&raw).ok();
            return answer_text(match value {
                Some(value) if !value.is_null() => json!({"ok": true, "data": value}),
                _ => super::host_failure::host_code_envelope("decode_failed", json!({})),
            });
        }
        if name == "WireFields" {
            let input = serde_json::from_str::<Value>(&raw).ok();
            let keys = input
                .as_ref()
                .and_then(|v| v.get("keys"))
                .and_then(Value::as_array);
            let known = input
                .as_ref()
                .and_then(|v| v.get("known"))
                .and_then(Value::as_array);
            return answer_text(match (keys, known) {
                (Some(keys), Some(known)) => {
                    json!({"ok": true, "data": keys.iter().filter(|key| !known.contains(key)).collect::<Vec<_>>()})
                }
                _ => super::host_failure::host_code_envelope("decode_failed", json!({})),
            });
        }
        if name == "WireSources" {
            if let Ok(input) = serde_json::from_str::<Value>(&raw) {
                if let Some(sources) = input["sources"].as_array() {
                    let mut owners = serde_json::Map::new();
                    for (index, keys) in sources.iter().enumerate() {
                        for key in keys
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                        {
                            owners.insert(key.to_owned(), json!(index));
                        }
                    }
                    for field in input["fields"].as_array().into_iter().flatten() {
                        if field["set"] == true || field["null"] == true {
                            if let Some(key) = field["key"].as_str() {
                                owners.insert(key.to_owned(), json!(sources.len()));
                            }
                        }
                    }
                    return answer_text(json!({"ok": true, "data": owners}));
                }
            }
            return answer_text(match serde_json::from_str::<Vec<Vec<String>>>(&raw) {
                Ok(sources) => {
                    let mut owners = serde_json::Map::new();
                    for (index, keys) in sources.into_iter().enumerate() {
                        for key in keys {
                            owners.insert(key, json!(index));
                        }
                    }
                    json!({"ok": true, "data": owners})
                }
                Err(_) => super::host_failure::host_code_envelope("decode_failed", json!({})),
            });
        }
        if name == "WireQuote" {
            return answer_text(
                match serde_json::from_str::<Value>(&raw)
                    .map_err(|error| error.to_string())
                    .and_then(super::host_wire::wire_quote)
                {
                    Ok(text) => json!({"ok": true, "data": text}),
                    Err(_) => super::host_failure::host_code_envelope("encode_failed", json!({})),
                },
            );
        }
        // `WireFloats` keeps the marks of floats that are not finite (text another text holds); `WireRequest` writes their bare tokens
        if name == "WireFloats" || name == "WireRequest" {
            // a request with records is folded; the depth is that of what is sent
            let folded = if name == "WireRequest" && raw.contains("\\u0000ish") {
                super::host_wire::host_records_text(&raw)
            } else {
                Ok(super::non_finite::floats(&raw))
            };
            let marked = match folded {
                Ok(marked) => marked,
                // a text with a lone surrogate cannot be folded: what is handed on is refused where it is read, as the same
                // text without records is
                Err(_) if super::replace_lone_surrogates(&raw) != raw => r#""\ud800""#.to_string(),
                Err(error) => return answer_text(super::error_envelope(error)),
            };
            return answer_text(if wire_depth(&marked) {
                json!({"ok": true, "data": if name == "WireRequest" { super::non_finite::bare_tokens(&marked) } else { marked }})
            } else {
                super::host_failure::host_code_envelope("encode_failed", json!({}))
            });
        }
        if name == "WireUtf8" || name == "WireUtf16" {
            return answer_text(
                match serde_json::from_str::<Value>(&raw)
                    .map_err(|error| error.to_string())
                    .and_then(|units| super::wire_walk::text(units, name == "WireUtf16"))
                {
                    Ok(text) => json!({"ok": true, "data": text}),
                    Err(_) => error_envelope(super::parse_request_json(r#""\ud800""#).unwrap_err()),
                },
            );
        }
        if name == "WireWalkPath" {
            return answer_text(
                match serde_json::from_str::<Value>(&raw)
                    .map_err(|error| error.to_string())
                    .and_then(|path| super::wire_walk::plan(path, *MAX_DEPTH))
                {
                    Ok(plan) => json!({"ok": true, "data": plan}),
                    Err(_) => super::host_failure::host_code_envelope("encode_failed", json!({})),
                },
            );
        }
        if name == "WireWalkDepth" {
            return answer_text(match serde_json::from_str::<Value>(&raw) {
                Ok(input) if wire_walk_depth(&input) => {
                    json!({"ok": true, "data": null})
                }
                _ => super::host_failure::host_code_envelope("encode_failed", json!({})),
            });
        }
        if name == "WireOmitEmptyExtra" {
            return answer_text(match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(extra)) if extra.is_empty() => json!({"ok": true, "data": null}),
                Ok(Value::Object(extra)) => json!({"ok": true, "data": extra}),
                _ => super::host_failure::host_code_envelope("decode_failed", json!({})),
            });
        }
        if name == "WireInvalidText" {
            return answer_text(error_envelope(
                super::parse_request_json(r#""\ud800""#).unwrap_err(),
            ));
        }
        if name == "WireDate" || name == "WireDateRead" {
            let code = if name == "WireDate" {
                "encode_failed"
            } else {
                "decode_failed"
            };
            return answer_text(super::host_failure::host_code_envelope(code, json!({})));
        }
        if name == "HostUnheard" {
            unheard(&raw);
            return answer_text(json!({"ok": true, "data": null}));
        }
        if name == "HostFailureReport" {
            // a lone surrogate in an error's text is replaced, not refused: the failed request must be answered
            let read = serde_json::from_str::<Value>(&raw)
                .or_else(|_| serde_json::from_str::<Value>(&super::replace_lone_surrogates(&raw)));
            return answer_text(match read {
                Ok(input) => json!({"ok": true, "data": {"report": host_failure_report(&input)}}),
                Err(_) => super::host_failure::host_code_envelope("decode_failed", json!({})),
            });
        }
        if let Some(refusal) = super::request_walk::undeclared_in(&raw) {
            return answer_text(refusal);
        }
        if name == "Declared" {
            return answer_text(json!({"ok": true, "data": {"variant": "Declared"}}));
        }
        if let Some(member) = name.strip_prefix("OpenedHandle") {
            let member = member.strip_prefix(':').unwrap_or("handle");
            return answer_text(opened_handle(&raw, member).unwrap_or_else(error_envelope));
        }
        if name == "Base64" {
            let valid = serde_json::from_str::<String>(&raw)
                .ok()
                .and_then(|text| decode_base64(&text).ok())
                .is_some();
            return answer_text(if valid {
                json!({"ok": true, "data": {"variant": "Base64"}})
            } else {
                super::host_failure::host_code_envelope("decode_failed", json!({}))
            });
        }
        if name == "HostRecords" {
            return answer_text(match super::host_wire::host_records_text(&raw) {
                Ok(text) => json!({"ok": true, "data": {"text": text}}),
                Err(error) => super::error_envelope(error),
            });
        }
        if name == "WireDecode" {
            return answer_text(super::wire_decode::answer(&raw));
        }
        if name == "HostWireShape" {
            return answer_text(super::host_wire_shape::answer(&raw));
        }
        if let Some(answered) = host_value_answer(&name, &raw) {
            let answer = match answered {
                Ok(data) => json!({"ok": true, "data": data}),
                Err(error) => error_envelope(error),
            };
            return CString::new(answer.to_string())
                .expect("an envelope has no NUL")
                .into_raw();
        }
        match serde_json::from_str::<Value>(&raw) {
            Ok(value) => match union_variant(&name, &value) {
                Ok(variant) => json!({"ok": true, "data": {"variant": variant}}),
                Err(_)
                    if matches!(
                        name.as_ref(),
                        "Condition" | "ContentPart" | "StorageRequest"
                    ) =>
                {
                    super::host_failure::host_code_envelope("decode_failed", json!({}))
                }
                Err(error) => error_envelope(error),
            },
            Err(error) => error_envelope(invalid_argument(format!("invalid JSON: {error}"))),
        }
    };
    CString::new(answer.to_string())
        .expect("an envelope has no NUL")
        .into_raw()
}

/// Runs a host callback nobody waits for: what it panics with is a warning, as [`unheard`] writes one, and its caller goes on.
pub fn unheard_panic(callback: Box<dyn FnOnce() + Send>) {
    if let Err(raised) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)) {
        let report = serde_json::json!({"message": panic_message(&*raised), "fallback": "panic"});
        unheard(&host_failure_report(&report).to_string());
    }
}

/// An error an SDK has no caller to give to (a release, a notice, debug text): a warning, like any problem nobody
/// asked about. `report` is the failure report of the error (`HostFailureReport`); it is masked and bounded as
/// every warning is.
pub fn unheard(report: &str) {
    crate::warnings::ish_warn!("an error nobody was waiting for: {report}");
}

/// The envelope `{"ok":true,"data":{..}}` text as a C string.
fn answer_text(answer: Value) -> *mut c_char {
    CString::new(answer.to_string())
        .unwrap_or_else(|_| CString::new(super::envelope::NUL_BYTE_ENVELOPE).unwrap())
        .into_raw()
}

/// Check encoded JSON nesting against the wire limit: NULL when the text fits, else the `encode_failed` envelope
/// (release it with ish_ffi_free). Every encode asks, so a text that fits costs no answer.
///
/// # Safety
/// `raw` must be null or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_wire_depth(raw: *const c_char) -> *mut c_char {
    let valid = !raw.is_null() && wire_depth(&CStr::from_ptr(raw).to_string_lossy());
    if valid {
        return std::ptr::null_mut();
    }
    answer_text(super::host_failure::host_code_envelope(
        "encode_failed",
        json!({}),
    ))
}

/// Normalises native answer text `raw` that crossed the boundary (see `ffi/envelope.rs`): a success envelope as it
/// is; a failure envelope with a non-empty string `code` (`unclassified_error` when it has none) and an object
/// `details` (`{}` when absent or null); and the failure `envelope_malformed` (see `host_codes` in
/// `schemas/error-codes.json`) for text that is not an envelope. A NULL `raw` is `envelope_malformed` too.
/// Release the answer with ish_ffi_free.
///
/// # Safety
/// `raw` must be null or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_envelope_normalize(raw: *const c_char) -> *mut c_char {
    if raw.is_null() {
        return answer_text(super::envelope::normalize(""));
    }
    let raw = CStr::from_ptr(raw);
    let text = raw.to_string_lossy();
    if matches!(text, std::borrow::Cow::Borrowed(_)) && super::envelope::is_success(&text) {
        return raw.to_owned().into_raw();
    }
    answer_text(super::envelope::normalize(&text))
}

/// The typed details of error `code` with `details_json` per `schemas/error-codes.json`. Answers
/// `{"ok":true,"data":{"details":{..}|null}}`: the documented members that are present with their JSON kind. An
/// optional member the details lack or hold with another kind is left out; when a required one is (details that are not
/// a JSON object lack them all), `details` is `null`. An unknown code answers an empty record. Never an error.
/// Release the answer with ish_ffi_free.
///
/// # Safety
/// `code` and `details_json` must each be null or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_error_details(
    code: *const c_char,
    details_json: *const c_char,
) -> *mut c_char {
    let text = |raw: *const c_char| (!raw.is_null()).then(|| CStr::from_ptr(raw).to_string_lossy());
    let details = text(details_json).and_then(|raw| super::envelope::relay(&raw).ok());
    let typed = typed_error_details(text(code).as_deref(), &details.unwrap_or(Value::Null));
    answer_text(json!({"ok": true, "data": {"details": typed}}))
}

/// The failure envelope of a host-side error the catalogue defines (`host_codes` in `schemas/error-codes.json`):
/// `{"ok":false,"error":<the code's message template with every {name} replaced by the details member of that name>,
/// "code":<code>,"details":<details>}`. `details_json` is a JSON object (NULL or `null` mean none). An unknown code, a
/// code the catalogue does not list under `host_codes`, details that are not an object, or a template member the details
/// lack is the failure `invalid_argument`. The host opens the answer through its normal envelope path, so no SDK keeps
/// a message table of its own. The failures that happen before the library loads (`library_not_found`,
/// `library_load_failed`, `library_symbol_missing`) cannot call this and stay with each loader. Release the answer with
/// ish_ffi_free.
///
/// # Safety
/// `code` and `details_json` must each be null or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_host_error(
    code: *const c_char,
    details_json: *const c_char,
) -> *mut c_char {
    let answer = (|| -> Result<Value, String> {
        if code.is_null() {
            return Err(super::invalid_argument(
                "ish_ffi_host_error requires a code",
            ));
        }
        let code = CStr::from_ptr(code).to_string_lossy();
        let details = if details_json.is_null() {
            json!({})
        } else {
            let raw = CStr::from_ptr(details_json).to_string_lossy();
            match super::envelope::relay(&raw) {
                Ok(Value::Null) => json!({}),
                Ok(value @ Value::Object(_)) => value,
                Ok(_) => {
                    return Err(super::invalid_argument(
                        "ish_ffi_host_error details must be a JSON object",
                    ))
                }
                Err(error) => {
                    return Err(super::invalid_argument(format!(
                        "ish_ffi_host_error details are not valid JSON: {error}"
                    )))
                }
            }
        };
        super::host_failure::checked_host_code_envelope(&code, details)
    })();
    match answer {
        Ok(envelope) => answer_text(envelope),
        Err(error) => ffi_error(error),
    }
}

/// Pass operation and payload as UTF-8, NUL-terminated strings. The return
/// value is a JSON envelope: {"ok":true,"data":...} or {"ok":false,"error":"..."}.
/// Release every non-null response with ish_ffi_free.
///
/// Context document retrieval is implemented once in Rust and is available to
/// every binding through ish_ffi_call:
///   context.document.inspect {handle,key}
///   context.document.search {handle,key,query,limit?}
///   context.document.compare {handle,key,queries:[{label,query}],limit_each?}
///   context.document.read {handle,key,start_line?,end_line?,path?,full?}
///   context.document.stats {handle,key}
///   context.read_formatted {handle,key,start_line?,end_line?}
///   context.search_formatted {handle,key,query,use_regex?,max_matches?}
///   context.list_formatted {handle}
///   context.storage.create {storage_dir}
///   context.file.write {storage_dir?,handle?,filename,content}
///   context.file.read {storage_dir?,handle?,filename}
///   (context.create {storage_dir?} binds a directory to the handle; the
///   storage-backed context operations use it when they get no storage_dir)
///   context.offload_output {output,max_bytes?,directory?,entity_name?,span_id?,preview_chars?}
///   model.cacheable_text {content}
///   context.agent_tools {handle,agent_name?,default_key?,storage_dir?}
///   context.blackboard.action {handle,agent_name?,action,...}
///   context.tool_action {handle,tool,agent_name?,...}
/// These operations detect JSON, YAML, code, Markdown, and text; paths and line
/// ranges in results refer to the original stored value. Large reads are
/// bounded unless full=true is explicitly requested.
///
/// Standard C-ABI entry point for JSON operations.
///
/// # Safety
/// Each non-null pointer must refer to a valid NUL-terminated byte string and
/// remain readable for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_call(
    operation: *const c_char,
    payload_json: *const c_char,
) -> *mut c_char {
    super::pin::pin_library();
    let op = if operation.is_null() {
        ""
    } else {
        match CStr::from_ptr(operation).to_str() {
            Ok(value) => value,
            Err(error) => return ffi_error(format!("Operation is not valid UTF-8: {error}")),
        }
    };
    let payload = if payload_json.is_null() {
        "{}"
    } else {
        match CStr::from_ptr(payload_json).to_str() {
            Ok(value) => value,
            Err(error) => return ffi_error(format!("Payload is not valid UTF-8: {error}")),
        }
    };
    let response = catch_unwind(AssertUnwindSafe(|| {
        super::ish_invoke_json_from_host(op, payload)
    }))
    .unwrap_or_else(|_| {
        error_envelope("Rust core panicked during operation".to_string()).to_string()
    });
    CString::new(response)
        .unwrap_or_else(|_| CString::new(super::envelope::NUL_BYTE_ENVELOPE).unwrap())
        .into_raw()
}

/// Frees a C string returned by an ish FFI function.
///
/// # Safety
/// `response` must be null or a pointer returned by an ish FFI function that has
/// not already been freed.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_free(response: *mut c_char) {
    if !response.is_null() {
        let _ = CString::from_raw(response);
    }
}

struct CStorageConnector {
    callback: IshStorageCallback,
    release_result: IshStorageResultFreeCallback,
    on_close: IshStorageCloseCallback,
    user_data: usize,
    /// Scan mode: the host only answers `scan` (whole collection); the core applies
    /// `crate::storage::connector::apply_query` for filters, ordering and limits.
    scan_mode: bool,
}

struct CWorkflowStepHandler {
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
    step_name: Option<String>,
}

#[async_trait]
impl crate::workflows::StepHandler for CWorkflowStepHandler {
    async fn execute(
        &self,
        handler: &str,
        input: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let handler = handler.to_owned();
        let input = function_arguments(input)?.to_string();
        super::run_on_host_callback_thread("ish-workflow-callback", move || {
            (|| {
                let step = handler.clone();
                let handler = CString::new(handler).map_err(|error| error.to_string())?;
                let input = CString::new(input).map_err(|error| error.to_string())?;
                let mut result = std::ptr::null();
                let status = unsafe {
                    callback(
                        handler.as_ptr(),
                        input.as_ptr(),
                        &mut result,
                        user_data as *mut c_void,
                    )
                };
                if result.is_null() {
                    return Err(format!(
                        "workflow step callback returned no result (status {status})"
                    ));
                }
                let text = unsafe { CStr::from_ptr(result) }
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|error| {
                        format!("workflow step callback returned invalid UTF-8: {error}")
                    });
                unsafe { release(result, user_data as *mut c_void) };
                let text = text?;
                if status != 0 {
                    return Err(super::host_failure::record("step", Some(&step), text));
                }
                super::parse_host_json(&text).map_err(|error| {
                    let reason = super::json_reason(&error);
                    format!("workflow step callback returned invalid JSON: {reason}")
                })
            })()
        })
        .await?
    }
}

#[async_trait]
impl crate::workflows::StepFn for CWorkflowStepHandler {
    async fn execute(&self, input: serde_json::Value) -> Result<serde_json::Value, String> {
        let callback = self.callback;
        let release = self.release;
        let user_data = self.user_data;
        let step_name = self
            .step_name
            .clone()
            .ok_or_else(|| "workflow callback step name is missing".to_string())?;
        let input = function_arguments(input)?;
        super::run_on_host_callback_thread("ish-workflow-callback", move || {
            (|| {
                let step = step_name.clone();
                let name = CString::new(step_name).map_err(|error| error.to_string())?;
                let input = CString::new(input.to_string()).map_err(|error| error.to_string())?;
                let mut result = std::ptr::null();
                let status = unsafe {
                    callback(
                        name.as_ptr(),
                        input.as_ptr(),
                        &mut result,
                        user_data as *mut c_void,
                    )
                };
                if result.is_null() {
                    return Err(format!(
                        "workflow step callback returned no result (status {status})"
                    ));
                }
                let text = unsafe { CStr::from_ptr(result) }
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|error| {
                        format!("workflow step callback returned invalid UTF-8: {error}")
                    });
                unsafe { release(result, user_data as *mut c_void) };
                let text = text?;
                if status != 0 {
                    return Err(super::host_failure::record("step", Some(&step), text));
                }
                super::parse_host_json(&text).map_err(|error| {
                    let reason = super::json_reason(&error);
                    format!("workflow step callback returned invalid JSON: {reason}")
                })
            })()
        })
        .await?
    }
}

/// Run a Rust-owned declarative graph. Step callbacks receive the named
/// handler and JSON input and return a JSON result. They may run concurrently
/// on Tokio workers and must be thread-safe. The optional request member
/// "registered_handlers" lists the handler names the host can service; Rust then
/// fails before running a step with "no callback registered for workflow step
/// '<name>'" when a node names another handler. The optional "state_overrides" object is merged
/// over "initial_state" (the host's keyword arguments).
///
/// Run a declarative workflow graph using host callbacks for named steps.
/// Callback results must be JSON values. Callbacks run on native callback
/// threads and may be invoked concurrently.
///
/// # Safety
/// All input pointers must reference valid NUL-terminated strings, and the
/// callback pointers and user data must remain valid for the duration of the
/// call. Callbacks must not unwind across the C boundary.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_workflow_graph_run(
    request_json: *const c_char,
    on_step: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    ish_ffi_workflow_graph_run_cancelable(
        request_json,
        on_step,
        release_result,
        user_data,
        std::ptr::null(),
    )
}

/// Cancelable `ish_ffi_workflow_graph_run`: the request, callbacks and response are those of
/// `ish_ffi_workflow_graph_run`. `token` may be NULL; once it is cancelled Rust starts no further
/// step and the run fails with "workflow graph cancelled", code `stream_cancelled` (a step already
/// running finishes or fails first; a cancelled run is not compensated). The request's
/// `raise_on_pending_approval` (default false) turns a run paused for approval into the
/// `approval_required` error (details `{kind, reason, snapshot_id, action, step_name, state}`).
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// # Safety
/// As `ish_ffi_workflow_graph_run`; a non-null `token` must stay live until the call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_workflow_graph_run_cancelable(
    request_json: *const c_char,
    on_step: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let cancellation = call_token(token)?.map(|token| token.token.clone());
        if request_json.is_null() {
            return Err(crate::ffi::invalid_argument("request_json is required"));
        }
        let request_text = CStr::from_ptr(request_json)
            .to_str()
            .map_err(|error| format!("request_json is invalid UTF-8: {error}"))?;
        let request: serde_json::Value =
            super::extra_members::parse_entry_request("ish_ffi_workflow_graph_run", request_text)?;
        // The graph is the handle of a graph being built (`workflow.graph.create`); Rust builds it.
        // A `graph` beside it, or instead of it, is refused: a graph is run one way.
        let graph_json = super::workflow_graph::graph_from_handle(
            super::global_registry(),
            &request,
            "ish_ffi_workflow_graph_run",
            "graph_handle",
        )?
        .to_string();
        let workflow_id = request
            .get("workflow_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| crate::ffi::invalid_argument("workflow_id is required"))?
            .to_owned();
        let initial_state = crate::workflows::merge_state_overrides(
            request
                .get("initial_state")
                .cloned()
                .ok_or_else(|| crate::ffi::invalid_argument("initial_state is required"))?,
            request.get("state_overrides"),
        );
        let persistence_handle = request
            .get("handle")
            .and_then(serde_json::Value::as_str)
            .ok_or("handle is required")?;
        let on_step = on_step.ok_or("workflow step callback is required")?;
        let release = release_result.ok_or("workflow step result-free callback is required")?;
        // `registered_handlers` lists the handler names the host can service. Rust owns the
        // "no callback registered" failure and raises it before any step runs. Omit the field when
        // the host answers every name (for example with a fallback handler).
        if let Some(registered) = request.get("registered_handlers") {
            crate::workflows::Workflow::validate_spec_json(&graph_json)
                .map_err(super::invalid_argument)?;
            let graph: serde_json::Value =
                serde_json::from_str(&graph_json).map_err(|error| error.to_string())?;
            super::workflow::refuse_unregistered_step_handlers(&graph, registered)?;
        }
        super::ensure_outside_tokio_runtime()?;
        let registry = super::global_registry();
        let logger = registry
            .persistence
            .get(persistence_handle)
            .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
            .clone();
        let handlers = CWorkflowStepHandler {
            callback: on_step,
            release,
            user_data: user_data as usize,
            step_name: None,
        };
        let raise_pending = flag_option(&request, "raise_on_pending_approval")?;
        let outcome = super::run_on_ffi_current_thread_runtime(async move {
            crate::workflows::Workflow::run_spec_json_cancelable(
                &logger,
                &workflow_id,
                initial_state,
                &graph_json,
                &handlers,
                cancellation,
            )
            .await
        })??;
        let data = serde_json::to_value(outcome).map_err(|error| error.to_string())?;
        pending_approval_outcome(data, raise_pending, "node_id")
    }));
    entry_answer(
        "ish_ffi_workflow_graph_run",
        "running workflow graph",
        result,
    )
}

/// Adapts the graph step handler to the ordered-sequence handler: Rust passes the opaque
/// `handler_id` of the step and the current state.
struct CWorkflowSequenceHandler(CWorkflowStepHandler);

#[async_trait]
impl crate::workflows::WorkflowSequenceHandler for CWorkflowSequenceHandler {
    async fn execute(
        &self,
        handler_id: &str,
        state: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        crate::workflows::StepHandler::execute(&self.0, handler_id, state).await
    }
}

/// Run an ordered workflow sequence with Rust-owned positions, durable replay, approval,
/// retry/backoff and cancellation. `request_json` is `{"handle", "workflow_id",
/// "initial_state" (object), "state_overrides"? (object merged over the initial state),
/// "steps": [{"name"?, "handler_id", "durable", "requires_approval"?, "retries"?,
/// "backoff_seconds"?, "backoff_factor"?}]}`; a `null` option is unset and a step without a name
/// is named `step_<index>`. `handle` is a persistence or workflow store handle. The callback
/// receives `(handler_id, state_json)` and returns the next state as a JSON value through the
/// paired release callback. The response data is the sequence outcome: `{"status": "completed",
/// "output"}` or `{"status": "pending_approval", "snapshot_id", "step_name", "state",
/// "approval": {"reason", "snapshot_id", "action": {"name", "arguments"}}}` (the approval request
/// a host raises as-is). With `"raise_on_pending_approval": true` a paused run fails instead with
/// code `approval_required`, the text `Approval required: <reason>` and details `{kind, reason,
/// snapshot_id, action, step_name, state}`. With `"require_object_output": true` a completed run whose output is not a
/// JSON object fails with code `invalid_type`. A step result may write a non-finite number as a bare
/// `NaN` / `Infinity`, read as null.
/// `token` may be NULL; a cancelled token stops the sequence before the next step (code
/// `stream_cancelled`; a token already cancelled when the call starts runs no step).
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// `require_object_output` and `raise_on_pending_approval` of another type than a boolean are refused
/// (`invalid_type`).
///
/// # Safety
/// The request string and callback pointers must remain valid for the duration of the call. The
/// callbacks must be thread-safe and must not unwind across the C boundary.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_workflow_sequence_run(
    request_json: *const c_char,
    on_step: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let cancellation = call_token(token)?.map(|token| token.token.clone());
        if request_json.is_null() {
            return Err(crate::ffi::invalid_argument("request_json is required"));
        }
        let request_text = CStr::from_ptr(request_json)
            .to_str()
            .map_err(|error| format!("request_json is invalid UTF-8: {error}"))?;
        let request: serde_json::Value = super::extra_members::parse_entry_request(
            "ish_ffi_workflow_sequence_run",
            request_text,
        )?;
        let handle = request
            .get("handle")
            .and_then(serde_json::Value::as_str)
            .ok_or("handle is required")?
            .to_owned();
        let require_object_output = flag_option(&request, "require_object_output")?;
        let workflow_id = request
            .get("workflow_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| crate::ffi::invalid_argument("workflow_id is required"))?
            .to_owned();
        let state = crate::workflows::merge_state_overrides(
            request
                .get("initial_state")
                .cloned()
                .ok_or_else(|| crate::ffi::invalid_argument("initial_state is required"))?,
            request.get("state_overrides"),
        );
        let steps = crate::workflows::sequence_steps_from_json(
            request
                .get("steps")
                .cloned()
                .ok_or_else(|| crate::ffi::invalid_argument("steps is required"))?,
        )?;
        let on_step = on_step.ok_or("workflow step callback is required")?;
        let release = release_result.ok_or("workflow step result-free callback is required")?;
        let registry = super::global_registry();
        let store: std::sync::Arc<dyn crate::workflows::DurableStepStore> =
            if let Some(store) = registry.workflow_stores.get(&handle) {
                store.clone()
            } else {
                std::sync::Arc::new(
                    registry
                        .persistence
                        .get(&handle)
                        .ok_or_else(|| {
                            crate::ffi::invalid_argument("Invalid workflow persistence handle")
                        })?
                        .clone(),
                )
            };
        let handler = CWorkflowSequenceHandler(CWorkflowStepHandler {
            callback: on_step,
            release,
            user_data: user_data as usize,
            step_name: None,
        });
        super::ensure_outside_tokio_runtime()?;
        let raise_pending = flag_option(&request, "raise_on_pending_approval")?;
        let outcome = super::run_on_ffi_current_thread_runtime(async move {
            crate::workflows::run_sequence_cancelable(
                store.as_ref(),
                &workflow_id,
                state,
                &steps,
                &handler,
                cancellation,
            )
            .await
        })??;
        let data = serde_json::to_value(outcome).map_err(|error| error.to_string())?;
        if require_object_output && data["status"] == "completed" && !data["output"].is_object() {
            return Err(super::invalid_type(format!(
                "workflow output must be an object, got {}",
                json_type_name(&data["output"])
            )));
        }
        pending_approval_outcome(data, raise_pending, "step_name")
    }));
    entry_answer(
        "ish_ffi_workflow_sequence_run",
        "running workflow sequence",
        result,
    )
}

/// The optional member `name` of `request` as `read` takes it: unset when absent or null; any other value `read`
/// refuses is `invalid_type`, never the default.
pub(super) fn typed_option<'a, T>(
    request: &'a serde_json::Value,
    name: &str,
    expected: &str,
    read: impl FnOnce(&'a serde_json::Value) -> Option<T>,
) -> Result<Option<T>, String> {
    match request.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => read(value).map(Some).ok_or_else(|| {
            super::invalid_type(format!(
                "{name} must be {expected}, got {}",
                json_type_name(value)
            ))
        }),
    }
}

/// A boolean option of a workflow request (default false).
fn flag_option(request: &serde_json::Value, name: &str) -> Result<bool, String> {
    Ok(typed_option(request, name, "a boolean", serde_json::Value::as_bool)?.unwrap_or(false))
}

/// A workflow run outcome, or, when the run paused for approval and the request set
/// `raise_on_pending_approval`, the `approval_required` error: text `Approval required: <reason>`,
/// details `{kind, reason, snapshot_id, action, step_name, state}` (`step_field` names the paused
/// step in the outcome: `step_name` of a sequence, `node_id` of a graph).
fn pending_approval_outcome(
    data: serde_json::Value,
    raise: bool,
    step_field: &str,
) -> Result<serde_json::Value, String> {
    if !raise || data["status"] != "pending_approval" {
        return Ok(data);
    }
    let approval = &data["approval"];
    let step_name = data[step_field].clone();
    let reason = approval["reason"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "Workflow step '{}' requires manual approval.",
                step_name.as_str().unwrap_or_default()
            )
        });
    let snapshot_id = approval
        .get("snapshot_id")
        .cloned()
        .unwrap_or_else(|| data["snapshot_id"].clone());
    let text = ish_data_plane::host_error::approval_required_text(&reason);
    // left out where the approval has none: an empty object is no tool call
    let action = approval
        .get("action")
        .filter(|action| !action.is_null())
        .cloned();
    let state = data["state"].clone();
    let mut details = json!({
        "kind": "approval_required",
        "reason": reason,
        "snapshot_id": snapshot_id,
        "step_name": step_name,
        "state": state,
    });
    if let Some(action) = action {
        details["action"] = action;
    }
    // A graph run can pause on several steps at once and lists them all.
    if let Some(approvals) = data.get("approvals") {
        details["approvals"] = approvals.clone();
    }
    Err(super::coded_error_with_details(
        "approval_required",
        text,
        details,
    ))
}

/// The JSON type of `value`, as error text names it.
pub(crate) fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Completion-mode `ish_ffi_workflow_sequence_run`: each step is requested through `notify` as
/// `(handler_id, state_json)` and completed with the next state.
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// # Safety
/// As `ish_ffi_workflow_sequence_run` and `ish_ffi_workflow_graph_run_completion`.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_workflow_sequence_run_completion(
    request_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
    callback_timeout_ms: u32,
) -> *mut c_char {
    let Some(notify) = notify else {
        return ffi_error("completion callback is required".into());
    };
    let host = OwnedCompletionHost::new(
        notify,
        user_data,
        token_arg(token).as_deref(),
        u64::from(callback_timeout_ms),
    );
    ish_ffi_workflow_sequence_run(
        request_json,
        Some(super::completion::tool_trampoline),
        Some(super::completion::tool_trampoline_release),
        host.ptr(),
        token,
    )
}

/// Run one durable host-callback step with Rust-owned replay, approval,
/// retry/backoff, elapsed-time measurement, and terminal persistence policy.
/// The callback receives `(step_name, input_json)` and must return a JSON
/// value through the paired release callback.
/// `request_json` includes handle, workflow_id, step_name, step_key, input, and optional
/// retry/approval settings.
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// The settings are `retries` (a non-negative integer), `backoff_seconds` and `backoff_factor` (numbers) and
/// `requires_approval` (a boolean); an absent or null one has its default, and a value of another type is refused
/// (`invalid_type`).
///
/// # Safety
/// The request string and callback pointers must remain valid for the duration
/// of the call. The callbacks must be thread-safe and must not unwind across
/// the C boundary.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_workflow_callback_step_run(
    request_json: *const c_char,
    on_step: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let cancellation = call_token(token)?.map(|token| token.token.clone());
        if request_json.is_null() {
            return Err(crate::ffi::invalid_argument("request_json is required"));
        }
        let request_text = CStr::from_ptr(request_json)
            .to_str()
            .map_err(|error| format!("request_json is invalid UTF-8: {error}"))?;
        let request: serde_json::Value = super::extra_members::parse_entry_request(
            "ish_ffi_workflow_callback_step_run",
            request_text,
        )?;
        let get_str = |name: &str| {
            request
                .get(name)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument(format!("{name} is required")))
        };
        let handle = get_str("handle")?.to_owned();
        let workflow_id = get_str("workflow_id")?.to_owned();
        let step_name = get_str("step_name")?.to_owned();
        let step_key = get_str("step_key")
            .ok()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| super::invalid_argument("step_key is required"))?
            .to_owned();
        let on_step = on_step.ok_or("workflow step callback is required")?;
        let release = release_result.ok_or("workflow step result-free callback is required")?;
        let input = request
            .get("input")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let retries = typed_option(
            &request,
            "retries",
            "a non-negative integer",
            serde_json::Value::as_u64,
        )?
        .unwrap_or(0)
        .min(20) as usize;
        let number = |name| typed_option(&request, name, "a number", serde_json::Value::as_f64);
        let backoff_seconds = number("backoff_seconds")?.unwrap_or(0.5);
        let backoff_factor = number("backoff_factor")?.unwrap_or(2.0);
        let requires_approval = flag_option(&request, "requires_approval")?;
        let registry = super::global_registry();
        let store: std::sync::Arc<dyn crate::workflows::DurableStepStore> =
            if let Some(store) = registry.workflow_stores.get(&handle) {
                store.clone()
            } else {
                std::sync::Arc::new(
                    registry
                        .persistence
                        .get(&handle)
                        .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
                        .clone(),
                )
            };
        let handler = CWorkflowStepHandler {
            callback: on_step,
            release,
            user_data: user_data as usize,
            step_name: Some(step_name.clone()),
        };
        super::ensure_outside_tokio_runtime()?;
        let outcome = super::run_on_ffi_current_thread_runtime(async move {
            crate::workflows::run_durable_step_with_store_cancelable(
                store.as_ref(),
                &workflow_id,
                &step_name,
                &step_key,
                input,
                requires_approval,
                retries,
                backoff_seconds,
                backoff_factor,
                &handler,
                cancellation,
            )
            .await
        })??;
        serde_json::to_value(outcome).map_err(|error| error.to_string())
    }));
    entry_answer(
        "ish_ffi_workflow_callback_step_run",
        "running workflow callback step",
        result,
    )
}

/// The idempotency key of a side effect: stable for one intent and step, so a retry of the same step carries the
/// same key (`ish_ffi_transactional_side_effect_run` derives it when the request gives none).
pub(crate) fn derived_idempotency_key(intent_id: &str, step_id: &str) -> String {
    format!("{intent_id}:{step_id}")
}

/// Rust owns intent timestamps, idempotency, replay, status reconciliation,
/// and final transitions. The callback receives tool_name and JSON input.
/// Status lookup uses tool_name "__ish_status_lookup" with
/// {"idempotency_key": ...}; return JSON null for a confirmed miss. The optional
/// request member "registered_handlers" lists the callback names the host can
/// service (tool_name and __ish_status_lookup); Rust then fails with "no callback
/// registered for tool '<name>'" for an unlisted tool and runs without a status
/// lookup when __ish_status_lookup is not listed. The contract is published in
/// crates/ish-core/schemas/host-callbacks.json.
///
/// Execute a transactional side effect through Rust-owned intent preparation,
/// idempotency/replay, status reconciliation, and completion transitions.
/// The host callback is invoked as `(tool_name, arguments_json)`; for a status
/// query `tool_name` is `__ish_status_lookup` and the input is a JSON object
/// containing `idempotency_key`. A status callback returns JSON `null` for a
/// confirmed miss or a JSON value for a found result.
///
/// # Safety
/// All pointers must remain valid for the duration of the call. Host callbacks
/// must not unwind across the C boundary.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_transactional_side_effect_run(
    request_json: *const c_char,
    on_callback: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        if request_json.is_null() {
            return Err(crate::ffi::invalid_argument("request_json is required"));
        }
        let request_text = CStr::from_ptr(request_json)
            .to_str()
            .map_err(|error| format!("request_json is invalid UTF-8: {error}"))?;
        let request: serde_json::Value = super::extra_members::parse_entry_request(
            "ish_ffi_transactional_side_effect_run",
            request_text,
        )?;
        let get_str = |name: &str| {
            request
                .get(name)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument(format!("{name} is required")))
        };
        let handle = get_str("handle")?;
        let on_callback = on_callback.ok_or("side-effect callback is required")?;
        let release = release_result.ok_or("side-effect result-free callback is required")?;
        let tier = match get_str("capability_tier")? {
            "stable_idempotency" => crate::CapabilityTier::StableIdempotency,
            "status_lookup" => crate::CapabilityTier::StatusLookup,
            "neither" => crate::CapabilityTier::Neither,
            other => {
                return Err(crate::ffi::invalid_argument(format!(
                    "unknown side-effect capability tier '{other}'"
                )))
            }
        };
        let arguments = request
            .get("arguments")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let arguments_json = serde_json::to_string(&arguments)
            .map_err(|error| format!("Could not serialize side-effect arguments: {error}"))?;
        // `registered_handlers` lists the callback names the host can service: the tool name and,
        // for a status lookup, `__ish_status_lookup`. Rust owns both failures.
        let registered: Option<std::collections::HashSet<String>> = match request
            .get("registered_handlers")
        {
            None | Some(serde_json::Value::Null) => None,
            Some(list) => Some(
                list.as_array()
                    .ok_or_else(|| {
                        crate::ffi::invalid_type("registered_handlers must be an array of strings")
                    })?
                    .iter()
                    .map(|name| {
                        name.as_str().map(str::to_owned).ok_or_else(|| {
                            crate::ffi::invalid_type(
                                "registered_handlers must be an array of strings",
                            )
                        })
                    })
                    .collect::<Result<_, _>>()?,
            ),
        };
        if let Some(registered) = &registered {
            let tool_name = get_str("tool_name")?;
            if !registered.contains(tool_name) {
                return Err(format!("no callback registered for tool '{tool_name}'"));
            }
        }
        let status_lookup_registered = registered
            .as_ref()
            .is_none_or(|names| names.contains("__ish_status_lookup"));
        // Rust derives the idempotency key from the intent and the step; a caller may still give one.
        let intent_id = get_str("intent_id")?;
        let step_id = get_str("step_id")?;
        let idempotency_key = match request.get("idempotency_key") {
            None | Some(serde_json::Value::Null) => derived_idempotency_key(intent_id, step_id),
            Some(serde_json::Value::String(key)) if !key.is_empty() => key.clone(),
            Some(_) => {
                return Err(super::invalid_argument(
                    "idempotency_key must be a non-empty string",
                ))
            }
        };
        let intent = crate::SideEffectIntent::pending(
            intent_id,
            step_id,
            &idempotency_key,
            get_str("tool_name")?,
            arguments_json,
            tier,
        );
        let logger = super::global_registry()
            .persistence
            .get(handle)
            .ok_or_else(|| crate::ffi::invalid_argument("Invalid persistence handle"))?
            .clone();
        let user_data = user_data as usize;
        super::ensure_outside_tokio_runtime()?;
        // This operation is synchronous at the C ABI boundary. Keep both the
        // persistence transition and its host callback off Tokio entirely:
        // Go's Windows callback runtime can disturb Tokio's thread-local
        // EnterGuard when entered from a Tokio blocking worker.
        let output = super::host_threads::spawn(
            std::thread::Builder::new().name("ish-side-effect-run".into()),
            move || {
                // The failed side-effect callback, if it failed: the persisted intent keeps the
                // untagged text, and only the call's error names the callback.
                let failed_callback = std::cell::Cell::new(None);
                let invoke = |name: &str, input: &str| -> Result<String, String> {
                    failed_callback.set(None);
                    let name = CString::new(name).map_err(|error| error.to_string())?;
                    let input = CString::new(input).map_err(|error| error.to_string())?;
                    let mut output = std::ptr::null();
                    let status = unsafe {
                        on_callback(
                            name.as_ptr(),
                            input.as_ptr(),
                            &mut output,
                            user_data as *mut c_void,
                        )
                    };
                    if output.is_null() {
                        return Err(format!(
                            "side-effect callback returned no result (status {status})"
                        ));
                    }
                    let copied = unsafe { CStr::from_ptr(output) }
                        .to_str()
                        .map(str::to_owned)
                        .map_err(|error| {
                            format!("side-effect callback returned invalid UTF-8: {error}")
                        });
                    unsafe { release(output, user_data as *mut c_void) };
                    let copied = copied?;
                    if status != 0 {
                        let name = name.to_str().ok();
                        let (failure, message) = super::host_failure::parse_reported(
                            super::host_failure::take_noted("side_effect", name),
                            "side_effect",
                            name,
                            &copied,
                        );
                        failed_callback.set(failure);
                        return Err(message);
                    }
                    Ok(copied)
                };
                let execute_failure = std::cell::Cell::new(None);
                let mut intent = intent;
                let tool_name = intent.tool_name.clone();
                logger
                    .execute_transactional_side_effect(
                        &mut intent,
                        |arguments_json| {
                            let handed = function_arguments(
                                super::parse_request_json(arguments_json)
                                    .map_err(super::invalid_argument)?,
                            )?;
                            let raw =
                                invoke(&tool_name, &handed.to_string()).inspect_err(|_| {
                                    execute_failure.set(failed_callback.get());
                                })?;
                            let value: serde_json::Value = super::parse_request_json(&raw)
                                .map_err(|error| {
                                    // invalid_argument (a NaN or Infinity result included).
                                    super::invalid_argument(format!(
                                        "side-effect callback returned invalid JSON: {}",
                                        error.trim_start_matches(super::INVALID_ARGUMENT_PREFIX)
                                    ))
                                })?;
                            serde_json::to_string(&value).map_err(|error| error.to_string())
                        },
                        status_lookup_registered.then_some(|key: &str| {
                            let input = serde_json::json!({"idempotency_key": key}).to_string();
                            let raw = invoke("__ish_status_lookup", &input)?;
                            let value: serde_json::Value = super::parse_request_json(&raw)
                                .map_err(|error| {
                                    // invalid_argument (a NaN or Infinity result included).
                                    super::invalid_argument(format!(
                                        "status lookup callback returned invalid JSON: {}",
                                        error.trim_start_matches(super::INVALID_ARGUMENT_PREFIX)
                                    ))
                                })?;
                            if value.is_null() {
                                Ok(None)
                            } else {
                                serde_json::to_string(&value)
                                    .map(Some)
                                    .map_err(|error| error.to_string())
                            }
                        }),
                    )
                    .map_err(|error| match error {
                        crate::persistence::DurabilityError::ManualReconciliationRequired {
                            ..
                        } => format!("{MANUAL_RECONCILIATION_PREFIX} {error}"),
                        // The execute callback's failure is the call's error: it names it.
                        // A result Rust refused (invalid JSON, a non-finite number) is
                        // invalid_argument; the callback's own failure is the call's error and
                        // names the callback.
                        crate::persistence::DurabilityError::ExecutionFailed(ref refused)
                            if refused.starts_with(super::INVALID_ARGUMENT_PREFIX) =>
                        {
                            super::invalid_argument(error.to_string().replacen(
                                super::INVALID_ARGUMENT_PREFIX,
                                "",
                                1,
                            ))
                        }
                        crate::persistence::DurabilityError::ExecutionFailed(_) => {
                            super::host_failure::tag(execute_failure.get(), error.to_string())
                        }
                        other => other.to_string(),
                    })
            },
        )
        .map_err(|error| format!("failed to start side-effect runner thread: {error}"))?
        .join()
        .map_err(|_| "side-effect runner thread panicked".to_string())??;
        serde_json::from_str(&output)
            .map_err(|error| format!("Invalid side-effect result: {error}"))
    }));
    entry_answer(
        "ish_ffi_transactional_side_effect_run",
        "running transactional side effect",
        result,
    )
}

impl Drop for CStorageConnector {
    fn drop(&mut self) {
        // The last connector Arc can be released by a Tokio worker after an
        // async workflow finishes. Keep host callbacks off runtime threads:
        // Go's callback runtime can otherwise disturb Tokio's thread-local
        // context on Windows.
        let callback = self.on_close;
        let user_data = self.user_data;
        // Every way to drop the last share comes here. Only `handle.close` waits for a host that
        // answers its close later ([`super::completion::storage_close`]).
        let waited = super::host_storage::caller_waits();
        let blocked = if waited { super::loops::current() } else { 0 };
        // The wait for the host is made off the worker (when this is one): the worker's queued
        // tasks move to another thread first, so none of them waits behind the host.
        let close = move || {
            let _held = super::loops::holding(blocked);
            let _nobody = super::host_storage::nobody_waits_if(!waited);
            unsafe { callback(user_data as *mut c_void) };
            super::host_storage::take_close_failure()
        };
        let failure = super::off_the_worker(|| {
            match super::host_threads::spawn(
                std::thread::Builder::new().name("ish-storage-close-callback".into()),
                close,
            ) {
                Ok(thread) => thread.join().ok().flatten(),
                Err(_) => close(),
            }
        });
        // The close that dropped the connector answers with it ([`super::handles`]).
        if let Some(failure) = failure {
            super::host_storage::keep_close_failure(failure);
        }
    }
}

impl CStorageConnector {
    fn call(&self, request: serde_json::Value) -> Result<serde_json::Value, String> {
        let callback = self.callback;
        let release_result = self.release_result;
        let user_data = self.user_data;
        // As in `drop`: a store written from a runtime worker waits for the host off the worker.
        let blocked = super::loops::current();
        super::off_the_worker(move || {
            super::host_threads::spawn(
                std::thread::Builder::new().name("ish-storage-callback".into()),
                move || {
                    let _held = super::loops::holding(blocked);
                    let request =
                        CString::new(request.to_string()).map_err(|error| error.to_string())?;
                    let mut response: *const c_char = std::ptr::null();
                    let status = unsafe {
                        callback(request.as_ptr(), &mut response, user_data as *mut c_void)
                    };
                    let mut failure_text = None;
                    let parsed = if response.is_null() {
                        Err(format!(
                            "storage callback returned no JSON response (status {status})"
                        ))
                    } else {
                        let text = unsafe { CStr::from_ptr(response) }
                            .to_str()
                            .map(str::to_owned)
                            .map_err(|error| {
                                format!("storage callback returned invalid UTF-8: {error}")
                            });
                        unsafe { release_result(response, user_data as *mut c_void) };
                        text.and_then(|text| {
                            failure_text = Some(text.clone());
                            super::parse_json_text(&text).map_err(|error| {
                                let reason = super::json_reason(&error);
                                format!("storage callback returned invalid JSON: {reason}")
                            })
                        })
                    };
                    if status != 0 {
                        // A failing host reports `{"error": text}`, a bare JSON string, or plain text.
                        // The host's failure report (`{"type", "message", ...}`) is parsed by
                        // `record`, like every host callback failure.
                        let message = match parsed {
                            Ok(serde_json::Value::Object(map))
                                if map.get("message").is_some_and(serde_json::Value::is_string)
                                    || map
                                        .get("type")
                                        .is_some_and(serde_json::Value::is_string) =>
                            {
                                failure_text
                            }
                            Ok(serde_json::Value::Object(map)) => map
                                .get("error")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned),
                            Ok(serde_json::Value::String(text)) => Some(text),
                            Ok(_) => None,
                            Err(_) => failure_text.filter(|text| !text.is_empty()),
                        }
                        .unwrap_or_else(|| format!("storage callback failed with status {status}"));
                        return Err(super::host_failure::record("storage", None, message));
                    }
                    parsed
                },
            )
            .map_err(|error| format!("failed to start storage callback thread: {error}"))?
            .join()
            .map_err(|_| "storage callback thread panicked".to_string())?
        })
    }
}

impl StorageConnector for CStorageConnector {
    fn get(&self, collection: &str, key: &str) -> Result<Option<serde_json::Value>, String> {
        let response = self.call(json!({"op":"get","collection":collection,"key":key}))?;
        if response.is_null() {
            Ok(None)
        } else {
            Ok(Some(response))
        }
    }
    fn put(&self, collection: &str, key: &str, record: serde_json::Value) -> Result<(), String> {
        self.call(json!({"op":"put","collection":collection,"key":key,"record":record}))
            .map(|_| ())
    }
    fn put_if(
        &self,
        collection: &str,
        key: &str,
        record: serde_json::Value,
        expected_revision: Option<u64>,
    ) -> Result<bool, String> {
        let response=self.call(json!({"op":"put_if","collection":collection,"key":key,"record":record,"expected_revision":expected_revision}))?;
        response
            .as_bool()
            .ok_or_else(|| "storage put_if callback response must be a boolean".into())
    }
    fn query(
        &self,
        collection: &str,
        filters: &std::collections::BTreeMap<String, serde_json::Value>,
        order_by: Option<&str>,
        descending: bool,
        limit: Option<usize>,
    ) -> Result<Vec<serde_json::Value>, String> {
        if self.scan_mode {
            let response = self.call(json!({"op":"scan","collection":collection}))?;
            // A null answer is an empty collection.
            let rows = if response.is_null() {
                Vec::new()
            } else {
                response
                    .as_array()
                    .cloned()
                    .ok_or("storage scan callback response must be an array")?
            };
            return Ok(crate::storage::connector::apply_query(
                rows, filters, order_by, descending, limit,
            ));
        }
        let response=self.call(json!({"op":"query","collection":collection,"filters":filters,"order_by":order_by,"descending":descending,"limit":limit}))?;
        if response.is_null() {
            return Ok(Vec::new());
        }
        response
            .as_array()
            .cloned()
            .ok_or_else(|| "storage query callback response must be an array".into())
    }
    fn delete(&self, collection: &str, key: &str) -> Result<bool, String> {
        let response = self.call(json!({"op":"delete","collection":collection,"key":key}))?;
        response
            .as_bool()
            .ok_or_else(|| "storage delete callback response must be a boolean".into())
    }
}

/// Opens a Rust persistence handle backed by host storage callbacks. The
/// close callback runs once when the handle is closed and its last reference
/// is released. Free the returned envelope with ish_ffi_free. Options may set
/// "scan_mode": true so the host answers only get/put/put_if/scan/delete and Rust
/// applies query filters, ordering and limits. Request and response shapes are
/// published in crates/ish-core/schemas/host-callbacks.json.
///
/// Register host-language storage as a persistence handle. Requests contain
/// an op, collection, and operation-specific fields. Responses are raw JSON:
/// get returns a record or null, put any JSON value, put_if and delete
/// booleans, and query an array. Nonzero callback status returns an error.
/// With `"scan_mode": true` in `options_json` Rust never sends `query`: it sends
/// `{"op":"scan","collection":...}`, expects every record of the collection as an
/// array, and applies filters, ordering and limits itself. The request and
/// response shapes are published in `crates/ish-core/schemas/host-callbacks.json`.
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. The
/// callback pointers and `user_data` must remain valid until the registered
/// persistence handle is closed and its final reference is dropped.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_persistence_open_connector(
    options_json: *const c_char,
    on_storage: Option<IshStorageCallback>,
    release_result: Option<IshStorageResultFreeCallback>,
    on_close: Option<IshStorageCloseCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let on_storage = on_storage.ok_or("storage callback is required")?;
        let release_result = release_result.ok_or("storage result-free callback is required")?;
        let on_close = on_close.ok_or("storage close callback is required")?;
        let options = if options_json.is_null() {
            json!({})
        } else {
            let text = CStr::from_ptr(options_json)
                .to_str()
                .map_err(|error| format!("options_json is invalid UTF-8: {error}"))?;
            super::extra_members::parse_entry_request("ish_ffi_persistence_open_connector", text)?
        };
        if options
            .get("workflow_adapter")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            super::storage_rules::check_step_store(&options)?;
            let connector = Arc::new(CStorageConnector {
                callback: on_storage,
                release_result,
                on_close,
                user_data: user_data as usize,
                scan_mode: false,
            });
            let store =
                crate::workflows::step_store::CallbackStepStore(move |method: &str, arguments| {
                    connector.call(
                        json!({"op":"workflow_adapter","method":method,"arguments":arguments}),
                    )
                });
            let id = super::next_handle("workflow_store");
            super::global_registry()
                .workflow_stores
                .insert(id.clone(), Arc::new(store));
            return Ok(json!({"handle": id, "warnings": []}));
        }
        let capacity = match options.get("capacity") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(
                crate::persistence::parse_persistence_usize(value.as_u64(), "capacity")
                    .map_err(super::invalid_argument)?,
            ),
        };
        let (mode, capacity, policy) = crate::persistence::SqliteWalLogger::normalize_options(
            options.get("mode").and_then(serde_json::Value::as_str),
            capacity,
            options
                .get("overflow_policy")
                .and_then(serde_json::Value::as_str),
        )
        .map_err(super::invalid_argument)?;
        let scan_mode = super::storage_rules::connector_scan_mode(&options)?;
        let connector: SharedStorageConnector = Arc::new(CStorageConnector {
            callback: on_storage,
            release_result,
            on_close,
            user_data: user_data as usize,
            scan_mode,
        });
        let logger =
            crate::persistence::SqliteWalLogger::from_connector(connector, mode, capacity, policy);
        let id = super::next_handle("wal");
        super::global_registry()
            .persistence
            .insert(id.clone(), logger);
        Ok(json!({"handle": id, "warnings": []}))
    }));
    entry_answer(
        "ish_ffi_persistence_open_connector",
        "registering storage connector",
        result,
    )
}

/// Allocate a cancellation token that can be shared between threads. The returned pointer is an
/// opaque handle Rust never dereferences: it is the token's checked id (as
/// `ish_ffi_cancellation_token_create`), so cancelling, failing or freeing it after it was freed is
/// a no-op instead of undefined behaviour, and a host needs no lock around its token.
#[no_mangle]
pub extern "C" fn ish_ffi_cancellation_token_new() -> *mut IshCancellationToken {
    ish_ffi_cancellation_token_create() as usize as *mut IshCancellationToken
}

/// Request cancellation of an active cancelable stream. Null and freed tokens are ignored.
///
/// # Safety
/// `token` is an opaque handle from `ish_ffi_cancellation_token_new` (or null); Rust never
/// dereferences it, so any value is safe.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_cancellation_token_cancel(token: *const IshCancellationToken) {
    let _ = ish_ffi_cancellation_token_cancel_id(token as usize as u64);
}

/// Release a token; calls started with it keep it until they end. Null and freed tokens are
/// ignored, so a token may be freed while another thread still cancels it.
///
/// # Safety
/// `token` is an opaque handle from `ish_ffi_cancellation_token_new` (or null); any value is safe.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_cancellation_token_free(token: *mut IshCancellationToken) {
    let _ = ish_ffi_cancellation_token_release(token as usize as u64);
}

/// The live token behind a token handle argument of an entry point (null, freed or unknown: none).
/// The caller holds the returned token for the call, so freeing the handle early is safe.
pub(crate) fn token_arg(token: *const IshCancellationToken) -> Option<Arc<IshCancellationToken>> {
    token_by_id(token as usize as u64).ok()
}

/// The token of a call that runs under it: none for null; a freed or unknown one is refused, since the call would
/// otherwise run without any way to cancel it.
fn call_token(
    token: *const IshCancellationToken,
) -> Result<Option<Arc<IshCancellationToken>>, String> {
    if token.is_null() {
        return Ok(None);
    }
    token_arg(token)
        .map(Some)
        .ok_or_else(|| super::invalid_argument("the cancellation token is unknown or freed"))
}

/// A handle for `token` that entry points resolve (`token_arg`) until it is released again.
fn token_handle(token: &Arc<IshCancellationToken>) -> u64 {
    let id = ish_ffi_cancellation_token_create();
    token_registry().lock().insert(id, token.clone());
    id
}

/// Cancellation tokens addressed by checked ids (`ish_ffi_cancellation_token_create`): a host never
/// holds a pointer, so a stale, foreign or released id is a status code, never undefined behaviour.
/// A call started with an id holds the token until it ends, so releasing the id early is safe.
fn token_registry() -> &'static ParkingMutex<HashMap<u64, Arc<IshCancellationToken>>> {
    static TOKENS: OnceLock<ParkingMutex<HashMap<u64, Arc<IshCancellationToken>>>> =
        OnceLock::new();
    TOKENS.get_or_init(Default::default)
}

/// Status of the id-based token functions: the id was never issued or is released.
pub const TOKEN_UNKNOWN: i32 = 1;
/// Status of the id-based token functions: id 0, which is never issued.
pub const TOKEN_INVALID: i32 = 3;

pub(crate) fn token_by_id(id: u64) -> Result<Arc<IshCancellationToken>, i32> {
    if id == 0 {
        return Err(TOKEN_INVALID);
    }
    let live = token_registry().lock().get(&id).cloned();
    live.or_else(|| super::host_listeners::kept_token(id))
        .ok_or(TOKEN_UNKNOWN)
}

/// Allocate a cancellation token and return its id (never 0; ids are process-wide and never
/// reused). Use it with `ish_ffi_cancellation_token_cancel_id`, `ish_ffi_cancellation_token_fail_id`,
/// `ish_ffi_cancellation_token_release` and `ish_ffi_spawn_completion`.
#[no_mangle]
pub extern "C" fn ish_ffi_cancellation_token_create() -> u64 {
    register_token(CancellationToken::new())
}

/// A token cancelled with its parent, but whose own cancellation does not cancel the parent.
/// Zero denotes no parent, and so does an id that is unknown: a host may release a call's token while the
/// call still runs (the id is then forgotten), and the call's handlers must still get a token and answer.
pub fn cancellation_child(parent: u64) -> Result<u64, String> {
    let token = token_by_id(parent).map_or_else(
        |_| CancellationToken::new(),
        |parent| parent.token.child_token(),
    );
    Ok(register_token(token))
}

fn register_token(token: CancellationToken) -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let token = Arc::new(IshCancellationToken {
        token,
        failure: Arc::new(ParkingMutex::new(None)),
    });
    token_registry().lock().insert(id, token);
    id
}

/// Cancel the token `id`. Returns 0, 1 for an id never issued or already released, 3 for id 0.
/// Callable from any thread with any id.
#[no_mangle]
pub extern "C" fn ish_ffi_cancellation_token_cancel_id(id: u64) -> i32 {
    match token_by_id(id) {
        Ok(token) => {
            let _ = catch_unwind(AssertUnwindSafe(|| token.token.cancel()));
            0
        }
        Err(status) => status,
    }
}

/// 1 when the token `id` was cancelled (by `ish_ffi_cancellation_token_cancel_id`, a failing host handler
/// reported with `ish_ffi_cancellation_token_fail_id`, or Rust), otherwise 0; an id never issued, released (and
/// no longer kept by a listener cell) or 0 reads as not cancelled. Callable from any thread, so a host that cannot run a notice while a handler runs
/// (a single-threaded host) reads the state Rust holds. This is the state a host's `Cancellation` reports.
#[no_mangle]
pub extern "C" fn ish_ffi_cancellation_token_is_cancelled_id(id: u64) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        token_by_id(id).is_ok_and(|token| token.token.is_cancelled()) as i32
    }))
    .unwrap_or(0)
}

/// How many token ids are live (created with `ish_ffi_cancellation_token_create` and not yet released): a host
/// proves with it that it releases every token it creates, whatever way a call or a stream ended.
#[no_mangle]
pub extern "C" fn ish_ffi_cancellation_token_live_count() -> u64 {
    token_registry().lock().len() as u64
}

/// As `ish_ffi_cancellation_token_fail` for the token `id`; statuses as
/// `ish_ffi_cancellation_token_cancel_id`.
///
/// # Safety
/// `message` must be null or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_cancellation_token_fail_id(
    id: u64,
    message: *const c_char,
) -> i32 {
    match token_by_id(id) {
        Ok(token) => {
            fail_token(&token, message);
            0
        }
        Err(status) => status,
    }
}

/// Release the id of a token; calls started with it keep the token until they end. Statuses as
/// `ish_ffi_cancellation_token_cancel_id` (a second release returns 1).
#[no_mangle]
pub extern "C" fn ish_ffi_cancellation_token_release(id: u64) -> i32 {
    if id == 0 {
        return TOKEN_INVALID;
    }
    match token_registry().lock().remove(&id) {
        Some(_) => 0,
        None => TOKEN_UNKNOWN,
    }
}

/// Drives a Rust-owned agent run and invokes `on_event` for each serialized
/// `StreamEvent`. The callback must copy the event string before returning.
///
/// # Safety
/// `payload_ptr` must be null or point to a valid NUL-terminated UTF-8 string.
/// If `on_event` is non-null, its function pointer and `user_data` must remain
/// valid for the duration of this call.
unsafe fn ffi_agent_run_with_callbacks(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    user_data: *mut c_void,
    cancellation: Option<RunCancellation>,
    host_tool_callbacks: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
) -> *mut c_char {
    ffi_agent_run_with_decision_callbacks(
        payload_ptr,
        on_event,
        on_policy,
        None,
        user_data,
        cancellation,
        host_tool_callbacks,
    )
}

unsafe fn ffi_agent_run_with_decision_callbacks(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<(IshPolicyDecisionCallback, IshPolicyDecisionFreeCallback)>,
    user_data: *mut c_void,
    cancellation: Option<RunCancellation>,
    host_tool_callbacks: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
) -> *mut c_char {
    ffi_agent_run_with_lifecycle_callbacks(
        payload_ptr,
        on_event,
        on_policy,
        on_policy_decision,
        user_data,
        cancellation,
        host_tool_callbacks,
        None,
        None,
        super::HostRunExtras::default(),
    )
}

#[allow(clippy::too_many_arguments)] // This internal dispatcher preserves the C callback ABI families.
unsafe fn ffi_agent_run_with_lifecycle_callbacks(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<(IshPolicyDecisionCallback, IshPolicyDecisionFreeCallback)>,
    user_data: *mut c_void,
    cancellation: Option<RunCancellation>,
    host_tool_callbacks: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
    lifecycle_callbacks: Option<(IshLifecycleCallback, IshLifecycleResultFreeCallback)>,
    model_callbacks: Option<(IshModelCallCallback, IshModelResultFreeCallback)>,
    extras: super::HostRunExtras,
) -> *mut c_char {
    let streams = named_streams(payload_ptr);
    let response = streams.run(|| {
        agent_run_response(
            payload_ptr,
            on_event,
            on_policy,
            on_policy_decision,
            user_data,
            cancellation,
            host_tool_callbacks,
            lifecycle_callbacks,
            model_callbacks,
            extras,
        )
    });
    streams.record_outcome(&response);
    response_envelope(response)
}

/// The agent streams a run request names (`stream_handle`), taken when the run starts: they record
/// the run's outcome (`agent.stream.result`) even when their handle is released while the run goes.
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated string.
unsafe fn named_streams(payload_ptr: *const c_char) -> super::stream::NamedStreams {
    if payload_ptr.is_null() {
        return super::stream::NamedStreams::none();
    }
    // Read lossily: a payload that is not UTF-8 still names its stream, which then gets the
    // run's error as its outcome.
    super::stream::NamedStreams::in_payload(&CStr::from_ptr(payload_ptr).to_string_lossy())
}

/// The answer of the entry point `entry`, whose data the response trace holds under that name (its response schema is in
/// host-callbacks.json). `doing` is what a panic interrupted.
fn entry_answer(
    entry: &str,
    doing: &str,
    result: std::thread::Result<Result<Value, String>>,
) -> *mut c_char {
    let envelope = match result {
        Ok(Ok(data)) => {
            super::trace_abi_data(entry, &data);
            super::success_envelope(data)
        }
        Ok(Err(error)) => error_envelope(error),
        Err(_) => error_envelope(format!("Rust core panicked while {doing}")),
    };
    CString::new(super::json_text(&envelope))
        .unwrap_or_else(|_| CString::new(super::envelope::NUL_BYTE_ENVELOPE).unwrap())
        .into_raw()
}

fn response_envelope(response: Result<Value, String>) -> *mut c_char {
    let envelope = match response {
        Ok(mut data) => {
            // Both callers answer an agent run.
            super::unset_members::omit("agent.run", &mut data);
            super::trace_abi_data("agent.run", &data);
            super::success_envelope(data)
        }
        Err(error) => error_envelope(error),
    };
    CString::new(super::json_text(&envelope))
        .unwrap_or_else(|_| CString::new(super::envelope::NUL_BYTE_ENVELOPE).unwrap())
        .into_raw()
}

/// The response of one agent run through the classic callback family (see
/// `ffi_agent_run_with_lifecycle_callbacks`).
#[allow(clippy::too_many_arguments)] // This internal dispatcher preserves the C callback ABI families.
unsafe fn agent_run_response(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<(IshPolicyDecisionCallback, IshPolicyDecisionFreeCallback)>,
    user_data: *mut c_void,
    cancellation: Option<RunCancellation>,
    host_tool_callbacks: Option<(IshToolCallCallback, IshToolResultFreeCallback, usize)>,
    lifecycle_callbacks: Option<(IshLifecycleCallback, IshLifecycleResultFreeCallback)>,
    model_callbacks: Option<(IshModelCallCallback, IshModelResultFreeCallback)>,
    extras: super::HostRunExtras,
) -> Result<Value, String> {
    catch_unwind(AssertUnwindSafe(|| -> Result<Value, String> {
        let payload = if payload_ptr.is_null() {
            "{}"
        } else {
            CStr::from_ptr(payload_ptr).to_str().map_err(|error| {
                // The stream the payload names is done at once (see `named_streams`).
                super::stream::abandon_unattached_in(
                    &CStr::from_ptr(payload_ptr).to_string_lossy(),
                );
                format!("Invalid UTF-8 payload: {error}")
            })?
        };
        let args =
            super::extra_members::parse_entry_request("agent.run", payload).inspect_err(|_| {
                super::stream::abandon_unattached_in(payload);
            })?;
        // The handles the run names stay open until it returns (see `handles::Pins`).
        let _pins = super::handles::Pins::of(&args);
        let context = user_data as usize;
        // `stream_handle`: the run streams into a Rust pull stream (see `stream`), under a token
        // that closing the stream cancels.
        let stream = match super::stream::stream_handle(&args)? {
            Some(handle) => Some(super::stream::attach(handle, cancellation.as_ref())?),
            None => None,
        };
        let host_failure_slot = cancellation.as_ref().map(|run| run.failure.clone());
        let (stream, cancellation) = match stream {
            Some((stream, run)) => (Some(stream), Some(run)),
            None => (None, cancellation),
        };
        // The stream is done whenever this call returns, also when the run never started.
        struct Finish(Option<Arc<super::stream::AgentStream>>);
        impl Drop for Finish {
            fn drop(&mut self) {
                if let Some(stream) = &self.0 {
                    stream.finish();
                }
            }
        }
        let _finish = Finish(stream.clone());
        let failure_slot = cancellation.as_ref().map(|run| run.failure.clone());
        let reported_failure = || {
            failure_slot
                .as_ref()
                .and_then(|slot| slot.lock().clone())
                .or_else(|| {
                    host_failure_slot
                        .as_ref()
                        .and_then(|slot| slot.lock().clone())
                })
        };
        let cancellation = cancellation.map(|run| run.token);
        if let Some(stream) = &stream {
            // A streamed run starts at the consumer's first pull.
            stream.wait_started();
        }
        if cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            // Cancelled before the run started (a token already cancelled, a stream closed before its
            // first pull): no model call is made and the run returns a result with stop reason
            // `cancelled`, unless the consumer reported a failure, which ends it with that error.
            if let Some(message) = reported_failure() {
                return Err(format!(
                    "{}{message}",
                    super::completion::STREAM_HANDLER_FAILED_PREFIX
                ));
            }
        }
        super::ensure_outside_tokio_runtime()?;
        // Keep Tokio's synchronous runtime entry off cgo/Go-managed threads.
        // Go callbacks on Windows can disturb Tokio's thread-local EnterGuard
        // when the shared runtime is entered directly on the foreign caller.
        let outcome = super::host_threads::spawn(
            std::thread::Builder::new().name("ish-agent-run".into()),
            move || {
                let stream_sink = stream;
                let streaming = stream_sink.is_some() || on_event.is_some();
                let mut emit = move |event: crate::types::StreamEvent| {
                    if let Some(stream) = &stream_sink {
                        if let Ok(value) = serde_json::to_value(&event) {
                            stream.push(value);
                        }
                    }
                    if let Some(callback) = on_event {
                        if let Ok(serialized) = serde_json::to_string(&event) {
                            if let Ok(serialized) = CString::new(serialized) {
                                let _ = super::run_on_host_callback_thread_sync(
                                    "ish-stream-event-callback",
                                    move || unsafe {
                                        callback(serialized.as_ptr(), context as *mut c_void)
                                    },
                                );
                            }
                        }
                    }
                };
                let access_control = on_policy_decision
                    .map(|(callback, release)| {
                        Arc::new(DecisionAccessControl(CJsonDataPlaneAccessControl {
                            callback,
                            release,
                            user_data: context,
                            _keep: None,
                        }))
                            as Arc<dyn crate::permissions::DataPlaneAccessControl>
                    })
                    .or_else(|| {
                        on_policy.map(|callback| {
                            Arc::new(CDataPlaneAccessControl {
                                callback,
                                user_data: context,
                            })
                                as Arc<dyn crate::permissions::DataPlaneAccessControl>
                        })
                    });
                let stream_callback: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)> =
                    if streaming { Some(&mut emit) } else { None };
                run_agent(
                    &args,
                    global_registry(),
                    stream_callback,
                    access_control,
                    cancellation,
                    host_tool_callbacks,
                    lifecycle_callbacks.map(|(callback, release)| (callback, release, context)),
                    model_callbacks.map(|(callback, release)| (callback, release, context)),
                    extras,
                )
            },
        )
        .map_err(|error| format!("failed to start agent run thread: {error}"))?
        .join()
        .map_err(|_| "agent run thread panicked".to_string())?;
        if let Some(stream) = &_finish.0 {
            stream.finish_and_wait_drained();
        }
        // A host that reported a handler failure through the token (or a stream consumer that
        // failed) owns the outcome: the run was cancelled (or finished) only because of it.
        if let Some(message) = reported_failure() {
            return Err(format!(
                "{}{message}",
                super::completion::STREAM_HANDLER_FAILED_PREFIX
            ));
        }
        outcome
    }))
    .unwrap_or_else(|_| Err("Rust core panicked while running the agent".into()))
}

#[allow(clippy::too_many_arguments)] // The v2 dispatcher adapts the stable C callback family.
unsafe fn ffi_agent_run_callbacks_v2(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    on_model: Option<IshModelCallCallback>,
    release_model_result: Option<IshModelResultFreeCallback>,
    user_data: *mut c_void,
    token: Option<RunCancellation>,
    require_stream: bool,
) -> *mut c_char {
    if require_stream && on_event.is_none() {
        return refused_run(
            payload_ptr,
            "on_event callback is required for streaming".into(),
        );
    }
    if on_policy_decision.is_some() != release_policy_result.is_some()
        || on_tool.is_some() != release_tool_result.is_some()
        || on_lifecycle.is_some() != release_lifecycle_result.is_some()
        || on_model.is_some() != release_model_result.is_some()
    {
        return refused_run(
            payload_ptr,
            "callback and matching release callback must be provided together".into(),
        );
    }
    if on_policy.is_some() && on_policy_decision.is_some() {
        return refused_run(
            payload_ptr,
            "provide either on_policy or on_policy_decision, not both".into(),
        );
    }
    ffi_agent_run_with_lifecycle_callbacks(
        payload_ptr,
        on_event,
        on_policy,
        on_policy_decision.zip(release_policy_result),
        user_data,
        token,
        on_tool
            .zip(release_tool_result)
            .map(|(callback, release)| (callback, release, user_data as usize)),
        on_lifecycle.zip(release_lifecycle_result),
        on_model.zip(release_model_result),
        super::HostRunExtras::default(),
    )
}

/// Full callback entry points permit policy, host tools, and lifecycle hooks
/// together. Callback/release pairs are both non-null or both null.
///
/// Full agent callback entry point. Any callback family may be null; callback
/// and matching release pairs must be provided together. All callbacks share
/// `user_data` and must be thread-safe for the duration of the run.
///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match and callbacks must not unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_callbacks_v2(
    payload_json: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    ffi_agent_run_callbacks_v2(
        payload_json,
        None,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        None,
        None,
        user_data,
        None,
        false,
    )
}

///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match. `token` must be live and not
/// freed until the call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_callbacks_v2_cancelable(
    payload_json: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_callbacks_v2(
        payload_json,
        None,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        None,
        None,
        user_data,
        Some(token.run_cancellation()),
        false,
    )
}

///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match and callbacks must not unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_callbacks_v2(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    ffi_agent_run_callbacks_v2(
        payload_json,
        on_event,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        None,
        None,
        user_data,
        None,
        true,
    )
}

///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match. `token` must be live and not
/// freed until the call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_callbacks_v2_cancelable(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_callbacks_v2(
        payload_json,
        on_event,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        None,
        None,
        user_data,
        Some(token.run_cancellation()),
        true,
    )
}

/// v3 adds a host model implementation callback to the complete run contract.
///
/// Callback API v3 adds a host model callback while preserving the v2
/// lifecycle, policy, tool, event, and cancellation contract.
///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match and callbacks must not unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_callbacks_v3(
    payload_json: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    on_model: Option<IshModelCallCallback>,
    release_model_result: Option<IshModelResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    ffi_agent_run_callbacks_v2(
        payload_json,
        None,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        on_model,
        release_model_result,
        user_data,
        None,
        false,
    )
}

///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match and callbacks must not unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_callbacks_v3(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    on_model: Option<IshModelCallCallback>,
    release_model_result: Option<IshModelResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    ffi_agent_run_callbacks_v2(
        payload_json,
        on_event,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        on_model,
        release_model_result,
        user_data,
        None,
        true,
    )
}

///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match. `token` must be live and not
/// freed until the call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_callbacks_v3_cancelable(
    payload_json: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    on_model: Option<IshModelCallCallback>,
    release_model_result: Option<IshModelResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_callbacks_v2(
        payload_json,
        None,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        on_model,
        release_model_result,
        user_data,
        Some(token.run_cancellation()),
        false,
    )
}

///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Every
/// supplied callback and `user_data` must remain valid and thread-safe until
/// return; callback/release pairs must match. `token` must be live and not
/// freed until the call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_callbacks_v3_cancelable(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    on_policy_decision: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    on_lifecycle: Option<IshLifecycleCallback>,
    release_lifecycle_result: Option<IshLifecycleResultFreeCallback>,
    on_model: Option<IshModelCallCallback>,
    release_model_result: Option<IshModelResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_callbacks_v2(
        payload_json,
        on_event,
        on_policy,
        on_policy_decision,
        release_policy_result,
        on_tool,
        release_tool_result,
        on_lifecycle,
        release_lifecycle_result,
        on_model,
        release_model_result,
        user_data,
        Some(token.run_cancellation()),
        true,
    )
}

/// Event JSON is valid only for the duration of the callback.
///
/// Drives a Rust-owned agent run and invokes `on_event` for each serialized
/// `StreamEvent`. The callback must copy the event string before returning.
///
/// # Safety
/// `payload_json` must be null or point to a valid NUL-terminated UTF-8 string.
/// `on_event` and `user_data` must remain valid for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    if on_event.is_none() {
        return refused_run(payload_json, "on_event callback is required".into());
    }
    ffi_agent_run_with_callbacks(payload_json, on_event, None, user_data, None, None)
}

/// Keep token alive until the call returns; it may be cancelled concurrently.
///
/// Cancelable version of `ish_ffi_agent_stream`. Keep the token alive until
/// this function returns; another thread may call token_cancel during the call.
///
/// # Safety
/// `payload_json` must be null or point to a valid NUL-terminated UTF-8 string.
/// `token` must point to a live token created by
/// `ish_ffi_cancellation_token_new` and remain live until this call returns.
/// A non-null callback and its `user_data` must remain valid for the duration
/// of the call. The token must not be freed concurrently.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_cancelable(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    if on_event.is_none() {
        return refused_run(payload_json, "on_event callback is required".into());
    }
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_json,
        on_event,
        None,
        user_data,
        Some(token.run_cancellation()),
        None,
    )
}

/// Cancelable streaming agent run with host data-plane authorization.
/// Keep the token and callback state alive until this function returns.
///
/// # Safety
/// `payload_json` must be null or point to a valid NUL-terminated UTF-8 string.
/// `token` must point to a live token created by
/// `ish_ffi_cancellation_token_new` and remain live until this call returns.
/// Both callbacks and `user_data` must remain valid for the duration of the
/// call. The token must not be freed concurrently.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy_cancelable(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    if on_event.is_none() || on_policy.is_none() {
        return refused_run(
            payload_json,
            "on_event and on_policy callbacks are required".into(),
        );
    }
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_json,
        on_event,
        on_policy,
        user_data,
        Some(token.run_cancellation()),
        None,
    )
}

/// The borrowed request contains calling_agent, source_tool, target_tool, and
/// payload_length. Return 1 to allow, 0 to deny, and any other value to fail
/// closed. The callback and user_data remain valid for this call and must be
/// safe for concurrent invocation. Do not unwind or re-enter ISH.
///
/// Runs an agent while delegating data-plane authorization checks to a host
/// callback. The callback receives a borrowed JSON request and returns 1 to
/// allow, 0 to deny, and any other value to fail closed with an error.
///
/// # Safety
/// `payload_json` must be null or point to a valid NUL-terminated UTF-8 string.
/// `on_policy` must remain valid for the duration of this call. `user_data`
/// must remain valid and the callback must be safe for concurrent invocation.
/// Copy the request string if it must outlive the callback. Do not unwind or
/// re-enter ISH from the callback.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy(
    payload_json: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    if on_policy.is_none() {
        return refused_run(payload_json, "on_policy callback is required".into());
    }
    ffi_agent_run_with_callbacks(payload_json, None, on_policy, user_data, None, None)
}

/// Cancellable non-stream run; model requests retain non-stream semantics.
///
/// Run an agent with cooperative cancellation and without switching to stream
/// model requests. Keep the token alive until this function returns.
///
/// # Safety
/// `payload_json` must be null or point to a valid NUL-terminated UTF-8 string.
/// `token` must be a live cancellation token and must not be freed concurrently.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_cancelable(
    payload_json: *const c_char,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_json,
        None,
        None,
        std::ptr::null_mut(),
        Some(token.run_cancellation()),
        None,
    )
}

/// Run an agent with host authorization and cooperative cancellation.
///
/// # Safety
/// The token, callback, and user data must remain valid for this call. The
/// callback must be safe for concurrent invocation and must not unwind or
/// re-enter ISH.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy_cancelable(
    payload_json: *const c_char,
    on_policy: Option<IshPolicyCheckCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    if on_policy.is_none() {
        return refused_run(payload_json, "on_policy callback is required".into());
    }
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_json,
        None,
        on_policy,
        user_data,
        Some(token.run_cancellation()),
        None,
    )
}

/// Drives a Rust-owned streaming agent run with host data-plane authorization.
/// Both callbacks receive borrowed JSON strings that are valid only during the
/// callback. The shared `user_data` pointer must remain valid for the call.
///
/// # Safety
/// The payload must be a valid NUL-terminated UTF-8 string when non-null. Both
/// callbacks and `user_data` must remain valid for the duration of the call;
/// the callbacks must be safe for concurrent invocation, must not unwind, and
/// must not re-enter ISH.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyCheckCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    if on_event.is_none() || on_policy.is_none() {
        return refused_run(
            payload_json,
            "on_event and on_policy callbacks are required".into(),
        );
    }
    ffi_agent_run_with_callbacks(payload_json, on_event, on_policy, user_data, None, None)
}

/// Runs an agent with a host callback returning JSON policy decisions. The
/// callback may return bool or `{allowed, reason, sanitized_payload}`; Rust
/// validates the result and applies sanitizer replacements during reference
/// resolution. `release_result` must release the returned JSON string.
///
/// # Safety
/// Payload, callbacks, and user data must remain valid for the call. Callbacks
/// must be thread-safe, must not unwind, and must not re-enter ISH.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy_decision(
    payload_json: *const c_char,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_result: Option<IshPolicyDecisionFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (Some(on_policy), Some(release_result)) = (on_policy, release_result) else {
        return refused_run(
            payload_json,
            "on_policy and release_result callbacks are required".into(),
        );
    };
    ffi_agent_run_with_decision_callbacks(
        payload_json,
        None,
        None,
        Some((on_policy, release_result)),
        user_data,
        None,
        None,
    )
}

#[no_mangle]
///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call; the
/// cancellation token must be live and not freed until this call returns.
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy_decision_cancelable(
    payload_json: *const c_char,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_result: Option<IshPolicyDecisionFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (Some(on_policy), Some(release_result)) = (on_policy, release_result) else {
        return refused_run(
            payload_json,
            "on_policy and release_result callbacks are required".into(),
        );
    };
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_with_decision_callbacks(
        payload_json,
        None,
        None,
        Some((on_policy, release_result)),
        user_data,
        Some(token.run_cancellation()),
        None,
    )
}

#[no_mangle]
///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. The event,
/// policy, and release callbacks and `user_data` must remain valid and
/// thread-safe for the call and must not unwind across the C ABI.
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy_decision(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_result: Option<IshPolicyDecisionFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (Some(on_event), Some(on_policy), Some(release_result)) =
        (on_event, on_policy, release_result)
    else {
        return refused_run(
            payload_json,
            "on_event, on_policy, and release_result callbacks are required".into(),
        );
    };
    ffi_agent_run_with_decision_callbacks(
        payload_json,
        Some(on_event),
        None,
        Some((on_policy, release_result)),
        user_data,
        None,
        None,
    )
}

#[no_mangle]
///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call; the
/// cancellation token must be live and not freed until this call returns.
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy_decision_cancelable(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_result: Option<IshPolicyDecisionFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (Some(on_event), Some(on_policy), Some(release_result)) =
        (on_event, on_policy, release_result)
    else {
        return refused_run(
            payload_json,
            "on_event, on_policy, and release_result callbacks are required".into(),
        );
    };
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_with_decision_callbacks(
        payload_json,
        Some(on_event),
        None,
        Some((on_policy, release_result)),
        user_data,
        Some(token.run_cancellation()),
        None,
    )
}

/// Combined policy-decision and host-tool execution. Both callback families
/// share user_data and must remain valid and thread-safe until return.
///
/// Runs an agent with both host policy decisions and host-language tools.
/// Rust owns request scheduling and invokes both callbacks through the same
/// runtime run. The callback state must remain valid and thread-safe until
/// return; callbacks must not unwind or re-enter ISH.
///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy_decision_and_tools(
    payload_json: *const c_char,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (Some(on_policy), Some(release_policy_result), Some(on_tool), Some(release_tool_result)) = (
        on_policy,
        release_policy_result,
        on_tool,
        release_tool_result,
    ) else {
        return refused_run(
            payload_json,
            "policy and tool callbacks with their release callbacks are required".into(),
        );
    };
    ffi_agent_run_with_decision_callbacks(
        payload_json,
        None,
        None,
        Some((on_policy, release_policy_result)),
        user_data,
        None,
        Some((on_tool, release_tool_result, user_data as usize)),
    )
}

/// Cancelable form of `ish_ffi_agent_run_with_policy_decision_and_tools`.
///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call; the
/// cancellation token must be live and not freed until this call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_policy_decision_and_tools_cancelable(
    payload_json: *const c_char,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (Some(on_policy), Some(release_policy_result), Some(on_tool), Some(release_tool_result)) = (
        on_policy,
        release_policy_result,
        on_tool,
        release_tool_result,
    ) else {
        return refused_run(
            payload_json,
            "policy and tool callbacks with their release callbacks are required".into(),
        );
    };
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_with_decision_callbacks(
        payload_json,
        None,
        None,
        Some((on_policy, release_policy_result)),
        user_data,
        Some(token.run_cancellation()),
        Some((on_tool, release_tool_result, user_data as usize)),
    )
}

/// Streaming form of `ish_ffi_agent_run_with_policy_decision_and_tools`.
///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy_decision_and_tools(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (
        Some(on_event),
        Some(on_policy),
        Some(release_policy_result),
        Some(on_tool),
        Some(release_tool_result),
    ) = (
        on_event,
        on_policy,
        release_policy_result,
        on_tool,
        release_tool_result,
    )
    else {
        return refused_run(
            payload_json,
            "event, policy, and tool callbacks with release callbacks are required".into(),
        );
    };
    ffi_agent_run_with_decision_callbacks(
        payload_json,
        Some(on_event),
        None,
        Some((on_policy, release_policy_result)),
        user_data,
        None,
        Some((on_tool, release_tool_result, user_data as usize)),
    )
}

/// Cancelable streaming form of `ish_ffi_agent_stream_with_policy_decision_and_tools`.
///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. Callback
/// pointers and `user_data` must remain valid and thread-safe for the call; the
/// cancellation token must be live and not freed until this call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_policy_decision_and_tools_cancelable(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_policy: Option<IshPolicyDecisionCallback>,
    release_policy_result: Option<IshPolicyDecisionFreeCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_tool_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (
        Some(on_event),
        Some(on_policy),
        Some(release_policy_result),
        Some(on_tool),
        Some(release_tool_result),
    ) = (
        on_event,
        on_policy,
        release_policy_result,
        on_tool,
        release_tool_result,
    )
    else {
        return refused_run(
            payload_json,
            "event, policy, and tool callbacks with release callbacks are required".into(),
        );
    };
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_with_decision_callbacks(
        payload_json,
        Some(on_event),
        None,
        Some((on_policy, release_policy_result)),
        user_data,
        Some(token.run_cancellation()),
        Some((on_tool, release_tool_result, user_data as usize)),
    )
}

/// Host-language tools are tool objects without an `operation` field in the
/// agent.run JSON request. Rust owns the loop and dispatches those tools to the
/// callbacks below.
///
/// Run an agent with host-language tools. A tool definition without an
/// `operation` field is dispatched to `on_tool`; Rust owns scheduling, schema
/// presentation, approvals, guardrails, and the model loop. The callback
/// returns borrowed UTF-8 output and `release_result` frees it after copying.
/// Both callbacks must be thread-safe, must not unwind or re-enter ISH, and
/// their state must remain live until this function returns.
///
/// # Safety
/// All non-null pointers must remain valid for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_tools(
    payload_json: *const c_char,
    on_tool: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (Some(on_tool), Some(release_result)) = (on_tool, release_result) else {
        return refused_run(
            payload_json,
            "on_tool and release_result callbacks are required".into(),
        );
    };
    ffi_agent_run_with_callbacks(
        payload_json,
        None,
        None,
        user_data,
        None,
        Some((on_tool, release_result, user_data as usize)),
    )
}

/// Run an agent with host-language tools and cooperative cancellation.
///
/// # Safety
/// The token, callbacks, and callback state must remain valid and thread-safe
/// until this function returns. They must not unwind or re-enter ISH.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_with_tools_cancelable(
    payload_json: *const c_char,
    on_tool: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (Some(on_tool), Some(release_result)) = (on_tool, release_result) else {
        return refused_run(
            payload_json,
            "on_tool and release_result callbacks are required".into(),
        );
    };
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_json,
        None,
        None,
        user_data,
        Some(token.run_cancellation()),
        Some((on_tool, release_result, user_data as usize)),
    )
}

/// Streaming form of `ish_ffi_agent_run_with_tools`.
///
/// # Safety
/// All callbacks and callback state must remain valid, thread-safe, and
/// non-reentrant until this function returns. Tool results are borrowed by
/// Rust only until `release_result` is called.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_tools(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    let (Some(on_event), Some(on_tool), Some(release_result)) = (on_event, on_tool, release_result)
    else {
        return refused_run(
            payload_json,
            "on_event, on_tool, and release_result callbacks are required".into(),
        );
    };
    ffi_agent_run_with_callbacks(
        payload_json,
        Some(on_event),
        None,
        user_data,
        None,
        Some((on_tool, release_result, user_data as usize)),
    )
}

/// Cancelable streaming form of `ish_ffi_agent_stream_with_tools`.
///
/// # Safety
/// The token, callbacks, and callback state must remain valid and thread-safe
/// until this function returns. The token must not be freed concurrently.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_with_tools_cancelable(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    on_tool: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let (Some(on_event), Some(on_tool), Some(release_result)) = (on_event, on_tool, release_result)
    else {
        return refused_run(
            payload_json,
            "on_event, on_tool, and release_result callbacks are required".into(),
        );
    };
    let Some(token) = token_arg(token) else {
        return refused_run(payload_json, "cancellation token is required".into());
    };
    ffi_agent_run_with_callbacks(
        payload_json,
        Some(on_event),
        None,
        user_data,
        Some(token.run_cancellation()),
        Some((on_tool, release_result, user_data as usize)),
    )
}

/// Host handlers behind `ish_ffi_call_with_handlers`: a tool-shaped callback
/// `(handler_name, args_json) -> result_json` that Rust calls on the caller's thread.
struct CHostCall {
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
    token: Option<tokio_util::sync::CancellationToken>,
}

/// What a function of arguments is handed for a value a caller gave (a step's input, a graph's state, a side effect's arguments): an object
/// as it is, `{}` for null or blank text, and no other value. The rule of a tool call's arguments, applied here for every host.
fn function_arguments(value: serde_json::Value) -> Result<serde_json::Value, String> {
    ish_data_plane::tool_arguments::argument_object(&value)
        .map(serde_json::Value::Object)
        .ok_or_else(|| super::invalid_argument("tool arguments must be a JSON object"))
}

/// Call a tool-shaped host callback `(handler_name, args_json) -> result_json` and parse the
/// result. A nonzero status makes the result text the handler's error.
fn call_tool_callback(
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
    name: &str,
    args: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let c_name = CString::new(name).map_err(|error| error.to_string())?;
    let c_args = CString::new(args.to_string()).map_err(|error| error.to_string())?;
    let mut output = std::ptr::null();
    let status = unsafe {
        callback(
            c_name.as_ptr(),
            c_args.as_ptr(),
            &mut output,
            user_data as *mut c_void,
        )
    };
    if output.is_null() {
        return Err(format!(
            "host handler '{name}' returned no result (status {status})"
        ));
    }
    let copied = unsafe { CStr::from_ptr(output) }
        .to_str()
        .map(str::to_owned)
        .map_err(|error| format!("host handler '{name}' returned invalid UTF-8: {error}"));
    unsafe { release(output, user_data as *mut c_void) };
    let text = copied?;
    if status != 0 {
        return Err(super::host_failure::record("handler", Some(name), text));
    }
    super::parse_json_text(&text).map_err(|error| {
        let reason = super::json_reason(&error);
        format!("host handler '{name}' returned invalid JSON: {reason}")
    })
}

impl super::host_ops::HostCall for CHostCall {
    fn call(&self, name: &str, args: &serde_json::Value) -> Result<serde_json::Value, String> {
        if self
            .token
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
        {
            return Err("operation cancelled".into());
        }
        call_tool_callback(self.callback, self.release, self.user_data, name, args)
    }

    fn cancelled(&self) -> bool {
        self.token
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
    }
}

/// Subagent handlers behind an async delegation fleet. Unlike [`CHostCall`] the callback stays
/// registered until the fleet closes and is called from Rust-owned job threads, concurrently.
struct CFleetHost {
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
}

impl super::host_ops::HostCall for CFleetHost {
    fn call(&self, name: &str, args: &serde_json::Value) -> Result<serde_json::Value, String> {
        call_tool_callback(self.callback, self.release, self.user_data, name, args)
    }
}

/// Opens an async delegation fleet: Rust owns the job threads, cancellation
/// and drain; the host supplies only the named subagent handlers.
/// options_json is {"subagents": [names], "db_path"?: string}; the response
/// data is {"handle", "store_handle"}. The tool callback receives
/// (subagent_name, {"job_id","prompt"}) on a Rust job thread and returns the
/// subagent output as a JSON string (nonzero status: the text is the job's
/// error), and the reserved name "__ish_cancel" with {"job_id"} to ask the host
/// to stop that job's handler (the handler is then expected to return an error
/// soon, and the job is recorded as cancelled; the host answers false while it
/// has no running handler for the job, and Rust asks again). The callback
/// may run on several Rust threads at the same time and must be thread-safe.
/// The close callback runs exactly once, after the fleet is closed and its job
/// threads are joined; the host must keep the callback state alive until then.
/// When an error is returned nothing is retained and the close callback does
/// not run. Launch, cancel, list, drain and close are the async_fleet.*
/// operations; async_fleet.tool_definitions returns descriptors that agent.run
/// executes in Rust. The contract is published in
/// crates/ish-core/schemas/host-callbacks.json
/// (entry_points.ish_ffi_async_jobs_open_fleet).
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. The callbacks and
/// `user_data` must stay valid and thread-safe until `on_close` has run.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_async_jobs_open_fleet(
    options_json: *const c_char,
    on_subagent: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    on_close: Option<IshStorageCloseCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    open_fleet_envelope(options_json, || {
        let on_subagent = on_subagent.ok_or("subagent callback is required")?;
        let release = release_result.ok_or("subagent result-free callback is required")?;
        let on_close = on_close.ok_or("fleet close callback is required")?;
        let user_data = user_data as usize;
        let host: Arc<dyn super::host_ops::HostCall + Send> = Arc::new(CFleetHost {
            callback: on_subagent,
            release,
            user_data,
        });
        let close: Box<dyn FnOnce() + Send> =
            Box::new(move || unsafe { on_close(user_data as *mut c_void) });
        Ok((host, close))
    })
}

/// Completion form of ish_ffi_async_jobs_open_fleet for hosts whose subagent
/// handlers are asynchronous (Python coroutines, JavaScript promises). The
/// options and response are those of ish_ffi_async_jobs_open_fleet. Each job is
/// one completion request notify(id, subagent_name, {"job_id","prompt"}) issued
/// from a Rust job thread; the host returns at once and completes the id with
/// ish_ffi_callback_complete (the subagent output as a JSON string) or
/// ish_ffi_callback_fail (the job's error). Cancelling a job (async_fleet.cancel,
/// the cancel_subagent tool, or closing the fleet) abandons its request: Rust
/// sends the reserved notice "__ish_cancel" (id 0, {"id","reason":"cancelled"})
/// and the host cancels that request's handler; the job is recorded as
/// cancelled. No "__ish_cancel" request with a job_id is ever sent in this
/// form. The callbacks outlive the call: after the fleet is closed and its job
/// threads are joined Rust sends the reserved notice "__ish_fleet_closed"
/// (id 0) exactly once and never calls notify again; when an error is returned
/// nothing is retained and that notice is not sent. callback_timeout_ms > 0
/// fails a job whose request is not completed in time (0: no limit). The
/// contract is published in crates/ish-core/schemas/host-callbacks.json
/// (entry_points.ish_ffi_async_jobs_open_fleet.completion_form).
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. `notify` and `user_data`
/// must stay valid and thread-safe until the "__ish_fleet_closed" notice.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_async_jobs_open_fleet_completion(
    options_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    callback_timeout_ms: u32,
) -> *mut c_char {
    let out = open_fleet_envelope(options_json, || {
        let notify = notify.ok_or("completion callback is required")?;
        running_host()?;
        let mut host = completion_host(notify, user_data, None, u64::from(callback_timeout_ms));
        host.answers_failures = true;
        let user_data = user_data as usize;
        let host: Arc<dyn super::host_ops::HostCall + Send> =
            Arc::new(super::completion::FleetCompletionHost(host));
        let close: Box<dyn FnOnce() + Send> = Box::new(move || {
            super::completion::send_notice(
                notify,
                user_data,
                super::completion::FLEET_CLOSED_NOTICE,
            )
        });
        Ok((host, close))
    });
    serving(options_json, notify, user_data, out)
}

/// Opens a sandbox backend: the application's own functions run an agent's commands and carry its
/// files, for a `sandbox.create` that names the handle as `backend_handle`. options_json is
/// {"functions": [names], "working_dir"?: string, "scope"?: "session"|"shared"}; "execute",
/// "upload_files" and "download_files" are required, "close" is not. The response data is
/// {"handle", "working_dir"}. The tool callback receives (function name, request JSON) on a Rust
/// thread and returns the answer as JSON (nonzero status: the failure report); requests and answers
/// are published in crates/ish-core/schemas/host-callbacks.json (callbacks.sandbox). It is called
/// several at a time, a second "execute" while one runs included, and must be thread-safe. The close
/// callback runs once, when the handle is closed and the last sandbox made with it is gone; the host
/// keeps the callback state alive until then. When an error is returned nothing is retained and the
/// close callback does not run.
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. The callbacks and
/// `user_data` must stay valid and thread-safe until `on_close` has run.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_sandbox_open_backend(
    options_json: *const c_char,
    on_function: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    on_close: Option<IshStorageCloseCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    open_backend_envelope(options_json, || {
        let callback = on_function.ok_or("sandbox callback is required")?;
        let release = release_result.ok_or("sandbox result-free callback is required")?;
        let on_close = on_close.ok_or("sandbox close callback is required")?;
        let user_data = user_data as usize;
        let host: Arc<dyn super::host_ops::HostCall + Send> = Arc::new(CFleetHost {
            callback,
            release,
            user_data,
        });
        let close: Box<dyn FnOnce() + Send> =
            Box::new(move || unsafe { on_close(user_data as *mut c_void) });
        Ok((host, close))
    })
}

/// Completion form of ish_ffi_sandbox_open_backend: each call of a function is one request
/// notify(id, function name, request JSON), completed with ish_ffi_callback_complete (the answer) or
/// ish_ffi_callback_fail (the failure report). A call ish gives up (its tool call was cancelled, or
/// the function took too long) sends the notice "__ish_cancel" (id 0, {"id","reason"}). After the
/// handle is closed and the last sandbox made with it is gone Rust sends "__ish_sandbox_closed"
/// (id 0) once and never calls notify again; a failed open retains nothing and sends no notice.
/// callback_timeout_ms > 0 fails a request not completed in time (0: only ish's own limits).
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. `notify` and `user_data`
/// must stay valid and thread-safe until the "__ish_sandbox_closed" notice.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_sandbox_open_backend_completion(
    options_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    callback_timeout_ms: u32,
) -> *mut c_char {
    let out = open_backend_envelope(options_json, || {
        let notify = notify.ok_or("completion callback is required")?;
        running_host()?;
        let mut host = completion_host(notify, user_data, None, u64::from(callback_timeout_ms));
        host.answers_failures = true;
        let user_data = user_data as usize;
        let host: Arc<dyn super::host_ops::HostCall + Send> =
            Arc::new(super::completion::FleetCompletionHost(host));
        let close: Box<dyn FnOnce() + Send> = Box::new(move || {
            super::completion::send_notice(
                notify,
                user_data,
                super::completion::SANDBOX_CLOSED_NOTICE,
            )
        });
        Ok((host, close))
    });
    serving(options_json, notify, user_data, out)
}

/// Parse the options of a sandbox backend and open it with the functions `host` answers.
unsafe fn open_backend_envelope(
    options_json: *const c_char,
    host: impl FnOnce() -> Result<FleetHostParts, String>,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let (host, on_close) = host()?;
        let text = if options_json.is_null() {
            "{}"
        } else {
            CStr::from_ptr(options_json)
                .to_str()
                .map_err(|error| format!("options_json is invalid UTF-8: {error}"))?
        };
        let options =
            super::extra_members::parse_entry_request("ish_ffi_sandbox_open_backend", text)?;
        super::host_sandbox::open(super::global_registry(), &options, host, on_close)
    }));
    entry_answer(
        "ish_ffi_sandbox_open_backend",
        "opening a sandbox backend",
        result,
    )
}

type FleetHostParts = (
    Arc<dyn super::host_ops::HostCall + Send>,
    Box<dyn FnOnce() + Send>,
);

/// Parse the fleet options, build the host with `host` and open the fleet; the response envelope.
unsafe fn open_fleet_envelope(
    options_json: *const c_char,
    host: impl FnOnce() -> Result<FleetHostParts, String>,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let (host, on_close) = host()?;
        let options = if options_json.is_null() {
            json!({})
        } else {
            let text = CStr::from_ptr(options_json)
                .to_str()
                .map_err(|error| format!("options_json is invalid UTF-8: {error}"))?;
            super::extra_members::parse_entry_request("ish_ffi_async_jobs_open_fleet", text)?
        };
        if !options.is_object() {
            return Err(crate::ffi::invalid_type(
                "options_json must be a JSON object",
            ));
        }
        super::async_fleet::open_fleet(super::global_registry(), &options, host, on_close)
    }));
    entry_answer(
        "ish_ffi_async_jobs_open_fleet",
        "opening an async fleet",
        result,
    )
}

/// Registers a host callback that a Rust handle keeps, as a storage connector or an async fleet
/// keeps its callbacks: the handler its operations call when a call registers none.
/// options_json is {"owner": handle, "handler": name}. A data policy handle (data_policy.create)
/// keeps its "policy_engine": the data_policy.engine.* operations ask it whenever the call itself
/// registers no policy_engine (DataPlanePolicy.with_engine in every SDK). The tool callback
/// receives (handler, arguments) on any Rust thread, possibly several at a time, and returns the
/// handler's JSON result (nonzero status: the result text is the handler's error). Registering
/// again for the same owner and handler replaces the callback. The close callback runs exactly
/// once, after the owner is closed (or the callback replaced) and the last call using it has
/// returned; the host must keep the callback state alive until then. The response data is
/// {"owner", "handler"}. When an error is returned (an unknown owner or a handler the owner does
/// not keep: invalid_argument) nothing is retained and the close callback does not run. The
/// contract is published in crates/ish-core/schemas/host-callbacks.json
/// (entry_points.ish_ffi_host_callback_open).
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. The callbacks and
/// `user_data` must stay valid and thread-safe until `on_close` has run.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_host_callback_open(
    options_json: *const c_char,
    on_call: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    on_close: Option<IshStorageCloseCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    open_host_callback_envelope(options_json, || {
        let on_call = on_call.ok_or("host callback is required")?;
        let release = release_result.ok_or("host callback result-free callback is required")?;
        let on_close = on_close.ok_or("host callback close callback is required")?;
        let user_data = user_data as usize;
        let host: Arc<dyn super::host_ops::HostCall + Send> = Arc::new(CFleetHost {
            callback: on_call,
            release,
            user_data,
        });
        let close: Box<dyn FnOnce() + Send> =
            Box::new(move || unsafe { on_close(user_data as *mut c_void) });
        Ok((host, close))
    })
}

/// Completion form of ish_ffi_host_callback_open for hosts whose handlers are asynchronous
/// (Python coroutines, JavaScript promises). The options and response are those of
/// ish_ffi_host_callback_open. Each handler call is one completion request
/// notify(id, handler, arguments_json), completed with ish_ffi_callback_complete (the JSON result)
/// or ish_ffi_callback_fail (the handler's error). The callbacks outlive the call: once the owner
/// is closed (or the callback replaced) and the last call using it has returned, Rust sends the
/// reserved notice "__ish_host_callback_closed" (id 0) exactly once and never calls notify again;
/// when an error is returned nothing is retained and that notice is not sent. A nonzero
/// callback_timeout_ms fails a handler call that is not completed in time (0: no limit). The contract is published
/// in crates/ish-core/schemas/host-callbacks.json
/// (entry_points.ish_ffi_host_callback_open.completion_form).
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. `notify` and `user_data`
/// must stay valid and thread-safe until the "__ish_host_callback_closed" notice.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_host_callback_open_completion(
    options_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    callback_timeout_ms: u32,
) -> *mut c_char {
    let out = open_host_callback_envelope(options_json, || {
        let notify = notify.ok_or("completion callback is required")?;
        running_host()?;
        let host = completion_host(notify, user_data, None, u64::from(callback_timeout_ms));
        let user_data = user_data as usize;
        let host: Arc<dyn super::host_ops::HostCall + Send> =
            Arc::new(super::completion::FleetCompletionHost(host));
        let close: Box<dyn FnOnce() + Send> = Box::new(move || {
            super::completion::send_notice(
                notify,
                user_data,
                super::completion::HOST_CALLBACK_CLOSED_NOTICE,
            )
        });
        Ok((host, close))
    });
    serving(options_json, notify, user_data, out)
}

/// Opens the host functions of one agent (its tools, workflows, host subagents and handlers) for the
/// sessions it starts, loads or serves. options_json is {"handlers"?: integer}: the handler bits of
/// ish_ffi_agent_run_completion_v2 (the callback kinds the agent has besides its tools). The
/// response data is {"handle"}: name it as `agent_host` in session.start, session.load,
/// session.serve_acp or session.serve_http, then close it with handle.close. Every request of a
/// turn of those sessions goes to notify(id, name, arguments_json), with the names, arguments and
/// results of an agent run in completion mode, from Rust threads and several at once, and is
/// completed with ish_ffi_callback_complete or ish_ffi_callback_fail. The functions outlive the
/// call: once the handle is closed and the last session or server using it is gone, Rust sends the
/// reserved notice "__ish_agent_host_closed" (id 0) exactly once and never calls notify again; when
/// an error is returned nothing is retained and that notice is not sent. A nonzero
/// callback_timeout_ms fails a request that is not completed in time (0: no limit). The contract is
/// published in crates/ish-core/schemas/host-callbacks.json (entry_points.ish_ffi_agent_host_open_completion).
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. `notify` and `user_data`
/// must stay valid and thread-safe until the "__ish_agent_host_closed" notice.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_host_open_completion(
    options_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    callback_timeout_ms: u32,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let options = if options_json.is_null() {
            json!({})
        } else {
            let text = CStr::from_ptr(options_json)
                .to_str()
                .map_err(|error| format!("options_json is invalid UTF-8: {error}"))?;
            super::extra_members::parse_entry_request("ish_ffi_agent_host_open_completion", text)?
        };
        let notify = notify.ok_or("completion callback is required")?;
        running_host()?;
        super::agent_host::open(&options, notify, user_data as usize, callback_timeout_ms)
    }));
    let envelope = match result {
        Ok(Ok(data)) => json!({"ok":true,"data":data}),
        Ok(Err(error)) => super::error_envelope(error),
        Err(_) => super::error_envelope(
            "Rust core panicked while opening the functions of an agent".to_string(),
        ),
    };
    let out = CString::new(super::json_text(&envelope))
        .unwrap_or_else(|_| CString::new(super::envelope::NUL_BYTE_ENVELOPE).unwrap())
        .into_raw();
    serving(options_json, notify, user_data, out)
}

/// Parse the host-callback options, check that the owner keeps that handler, build the host with
/// `host` and register it; the response envelope. Nothing is built (so no close runs) on an error.
unsafe fn open_host_callback_envelope(
    options_json: *const c_char,
    host: impl FnOnce() -> Result<FleetHostParts, String>,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let options = if options_json.is_null() {
            json!({})
        } else {
            let text = CStr::from_ptr(options_json)
                .to_str()
                .map_err(|error| format!("options_json is invalid UTF-8: {error}"))?;
            super::extra_members::parse_entry_request("ish_ffi_host_callback_open", text)?
        };
        let field = |name: &str| {
            options
                .get(name)
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    super::invalid_argument(format!(
                        "options_json requires a non-empty string {name}"
                    ))
                })
        };
        let (owner, handler) = (field("owner")?, field("handler")?);
        let registry = super::global_registry();
        super::host_ops::host_callback_owner(registry, &owner, &handler)?;
        let (host, close) = host()?;
        let kept = Arc::new(super::host_ops::RegisteredHostCallback::new(host, close));
        super::host_ops::keep_host_callback(registry, &owner, &handler, kept);
        Ok(json!({"owner": owner, "handler": handler}))
    }));
    entry_answer(
        "ish_ffi_host_callback_open",
        "registering a host callback",
        result,
    )
}

/// The synchronous handlers of an agent HTTP server (`ish_ffi_http_server_open`).
struct CHttpHost {
    callback: IshToolCallCallback,
    release: IshToolResultFreeCallback,
    user_data: usize,
}

impl super::host_ops::HostCall for CHttpHost {
    fn call(&self, name: &str, args: &serde_json::Value) -> Result<serde_json::Value, String> {
        call_tool_callback(self.callback, self.release, self.user_data, name, args)
    }
}

/// Opens the agent HTTP server: Rust owns the socket (bind, accept, reading,
/// admission, routing, keep-alive, timeouts, disconnect detection, SSE framing,
/// approval webhooks); the host supplies only its handlers. options_json is
/// {"handlers": [names], "options"?: {"host"?, "port"?, "auth_token"?,
/// "max_body_bytes"?, "request_timeout_seconds"?, "handler_timeout_ms"?,
/// "keepalive_seconds"?, "public_base_url"?, "webhook_url"?,
/// "webhook_timeout_seconds"?, "webhook_max_redirects"?,
/// "allow_private_webhooks"?}}; every omitted option takes Rust's default. The
/// response data is the handle and the resolved settings. Nothing listens until
/// http_server.start; http_server.address and http_server.stop complete the
/// handle. The tool callback receives (handler_name, args_json) on Rust
/// connection threads, several at a time: run {prompt}, stream {prompt, ndjson}
/// and events {topic} (each opens a producer), stream_next {max_events: 1} (answers
/// {"events": [item], "done": bool}, one Rust stream pull), stream_close {}, approval_lookup
/// {snapshot_id}, approval_resume {snapshot_id, approved, feedback} and
/// on_approval_required {snapshot_id, reason, action}; every call carries the
/// request's "request_id". Rust alone times the default handler deadline of
/// run, approval_lookup and approval_resume (the request timeout, unless a hard
/// handler timeout is set): hosts arm no timer. A nonzero status is the
/// handler's error. When Rust abandons a running handler (the client left, the
/// deadline or the hard timeout is spent, the server stops) it calls the reserved name
/// "__ish_cancel" with {request_id} from another thread and stops waiting. The
/// close callback runs exactly once, after http_server.stop and once no handler
/// call is running; the host must keep the callback state alive until then.
/// When an error is returned nothing is retained and the close callback does
/// not run. The contract is published in
/// crates/ish-core/schemas/host-callbacks.json
/// (entry_points.ish_ffi_http_server_open).
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. The callbacks and
/// `user_data` must stay valid and thread-safe until `on_close` has run.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_http_server_open(
    options_json: *const c_char,
    on_handler: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    on_close: Option<IshStorageCloseCallback>,
    user_data: *mut c_void,
) -> *mut c_char {
    open_http_server_envelope(options_json, || {
        let on_handler = on_handler.ok_or("handler callback is required")?;
        let release = release_result.ok_or("handler result-free callback is required")?;
        let on_close = on_close.ok_or("server close callback is required")?;
        let user_data = user_data as usize;
        let host: Arc<dyn super::host_ops::HostCall + Send> = Arc::new(CHttpHost {
            callback: on_handler,
            release,
            user_data,
        });
        let close: Box<dyn FnOnce() + Send> =
            Box::new(move || unsafe { on_close(user_data as *mut c_void) });
        Ok(super::http_listener::Callbacks::new(host, true, close))
    })
}

/// Completion form of ish_ffi_http_server_open for hosts whose handlers are
/// asynchronous (Python coroutines, JavaScript promises). The options and
/// response are those of ish_ffi_http_server_open. Each handler call is one
/// completion request notify(id, handler_name, args_json) issued from a Rust
/// connection thread; the host returns at once and completes the id with
/// ish_ffi_callback_complete (the handler's JSON result) or
/// ish_ffi_callback_fail (its error). When Rust abandons a running handler it
/// sends the reserved notice "__ish_cancel" (id 0, {"id","reason"}) and the host
/// cancels that request's handler; no "__ish_cancel" request is sent in this
/// form. After http_server.stop, once no handler call is running, Rust sends
/// the reserved notice "__ish_http_server_closed" (id 0) exactly once and never
/// calls notify again; when an error is returned nothing is retained and that
/// notice is not sent. callback_timeout_ms > 0 fails a handler call that is not
/// completed in time (0: no limit beyond the server's own deadlines). The
/// contract is published in crates/ish-core/schemas/host-callbacks.json
/// (entry_points.ish_ffi_http_server_open.completion_form).
///
/// # Safety
/// A non-null `options_json` must reference valid NUL-terminated UTF-8. `notify` and `user_data`
/// must stay valid and thread-safe until the "__ish_http_server_closed" notice.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_http_server_open_completion(
    options_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    callback_timeout_ms: u32,
) -> *mut c_char {
    let out = open_http_server_envelope(options_json, || {
        let notify = notify.ok_or("completion callback is required")?;
        running_host()?;
        let mut host = completion_host(notify, user_data, None, u64::from(callback_timeout_ms));
        host.answers_failures = true;
        let user_data = user_data as usize;
        let host: Arc<dyn super::host_ops::HostCall + Send> =
            Arc::new(super::completion::FleetCompletionHost(host));
        let close: Box<dyn FnOnce() + Send> = Box::new(move || {
            super::completion::send_notice(notify, user_data, super::http_listener::CLOSED_NOTICE)
        });
        Ok(super::http_listener::Callbacks::new(host, false, close))
    });
    serving(options_json, notify, user_data, out)
}

/// Parse the server options, build the callbacks with `callbacks` and open the server; the
/// response envelope. On an error the callbacks are dropped without their close running.
unsafe fn open_http_server_envelope(
    options_json: *const c_char,
    callbacks: impl FnOnce() -> Result<Arc<super::http_listener::Callbacks>, String>,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let options = if options_json.is_null() {
            json!({})
        } else {
            let text = CStr::from_ptr(options_json)
                .to_str()
                .map_err(|error| format!("options_json is invalid UTF-8: {error}"))?;
            super::extra_members::parse_entry_request("ish_ffi_http_server_open", text)?
        };
        let callbacks = callbacks()?;
        super::http_listener::open(&options, callbacks.clone()).inspect_err(|_| {
            super::http_listener::Callbacks::forget_close(&callbacks);
        })
    }));
    entry_answer("ish_ffi_http_server_open", "opening an HTTP server", result)
}

/// Run an operation that plans in Rust, calls named host handlers, and
/// completes in Rust. request_json is {"operation", "payload"} with operation
/// one of mcp.server.handle, mcp.server.serve_stdio, a2a.message.send
/// and data_policy.engine.{check,sanitize,unmask}; payload is the
/// request of the catalog operation of the same name. The tool callback
/// receives (handler_name, args_json) and returns a JSON result (nonzero
/// status: the result text is the handler's error). The optional payload member
/// "registered_handlers" lists the handler names the host can service; Rust
/// never calls the host for another name. The callback runs on the calling
/// thread. A cancelled token (may be NULL) fails the call with "operation
/// cancelled" before the next handler call, also the call of a handler a handle keeps (a data
/// policy's engine, whose pending completion request the token abandons). mcp.server.serve_stdio reads its
/// input through __ish_stdio_read ({"max_bytes"} -> base64 chunk, "" at end of
/// input) and writes each response line through __ish_stdio_write ({"data"})
/// when those names are listed in "registered_handlers", and the process's
/// standard input and output otherwise. The contract is published in
/// crates/ish-core/schemas/host-callbacks.json
/// (entry_points.ish_ffi_call_with_handlers).
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// # Safety
/// All pointers must remain valid for the duration of the call. The callback
/// must not unwind across the C boundary. `token` may be null.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_call_with_handlers(
    request_json: *const c_char,
    on_handler: Option<IshToolCallCallback>,
    release_result: Option<IshToolResultFreeCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let cancellation = call_token(token)?.map(|token| token.token.clone());
        if request_json.is_null() {
            return Err(crate::ffi::invalid_argument("request_json is required"));
        }
        let request_text = CStr::from_ptr(request_json)
            .to_str()
            .map_err(|error| format!("request_json is invalid UTF-8: {error}"))?;
        // `{"operation", "payload"}`: the payload keeps the whole read depth.
        let request: serde_json::Value = super::parse_wrapped_request(request_text, 1)?;
        // The wrapper is a request of its own: closed and typed like any.
        let request = wrapper("ish_ffi_call_with_handlers", request)?;
        let operation = request
            .get("operation")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| crate::ffi::invalid_argument("operation is required"))?;
        if !super::host_ops::HOST_OPERATIONS.contains(&operation) {
            return Err(crate::ffi::invalid_argument(format!(
                "operation '{operation}' does not take host handlers; expected one of {}",
                super::host_ops::HOST_OPERATIONS.join(", ")
            )));
        }
        let mut payload = super::request_walk::shape(operation, request["payload"].clone())?;
        let on_handler = on_handler.ok_or("host handler callback is required")?;
        let release = release_result.ok_or("host handler result-free callback is required")?;
        super::extra_members::fold(operation, &mut payload)?;
        super::required_members::require(operation, &payload)?;
        super::trace_abi_request(operation, || payload.to_string());
        if let Some(fault) = super::abi_hooks::fault(operation) {
            return Err(fault);
        }
        let host = CHostCall {
            callback: on_handler,
            release,
            user_data: user_data as usize,
            token: cancellation.clone(),
        };
        // A policy engine the policy's handle keeps is not reached through `host`: it is not asked once the token is
        // cancelled, and the token also ends a wait for it (as with `ish_ffi_call_with_completion_handlers`).
        if operation.starts_with("data_policy.engine.")
            && super::host_ops::HostCall::cancelled(&host)
        {
            return Err("operation cancelled".into());
        }
        let outcome = super::with_call_cancellation(cancellation, || {
            super::host_ops::dispatch(operation, &payload, super::global_registry(), &host)
        });
        let mut data = outcome.ok_or_else(|| {
            crate::ffi::invalid_argument(format!(
                "operation '{operation}' does not take host handlers"
            ))
        })??;
        super::abi_hooks::poison_value(operation, &mut data);
        super::unset_members::omit(operation, &mut data);
        super::trace_abi_data(operation, &data);
        Ok(data)
    }));
    let envelope = match result {
        Ok(Ok(data)) => super::success_envelope(data),
        Ok(Err(error)) => super::error_envelope(error),
        Err(_) => super::error_envelope(
            "Rust core panicked while running a host-handler operation".to_string(),
        ),
    };
    CString::new(super::json_text(&envelope))
        .unwrap_or_else(|_| CString::new(super::envelope::NUL_BYTE_ENVELOPE).unwrap())
        .into_raw()
}

/// A call's wrapper, `{"operation", "payload"}` and what its entry point adds: a request of its own, closed and typed
/// like any. The payload is the operation's request, an object the operation reads.
fn wrapper(entry_point: &str, mut request: Value) -> Result<Value, String> {
    let payload = request
        .as_object_mut()
        .and_then(|members| members.remove_entry("payload"));
    let mut request = super::request_walk::shape(entry_point, request)?;
    if let Some(members) = request.as_object_mut() {
        let (name, payload) = payload.ok_or_else(|| {
            crate::ffi::invalid_argument(format!("{entry_point} requires payload"))
        })?;
        if !payload.is_object() {
            return Err(crate::ffi::invalid_type("payload must be an object"));
        }
        members.insert(name, payload);
    }
    Ok(request)
}

/// Build a completion host from a notify pointer, the call's token and a timeout in ms (0 = none).
fn completion_host(
    notify: IshCompletionCallback,
    user_data: *mut c_void,
    token: Option<&IshCancellationToken>,
    timeout_ms: u64,
) -> super::completion::CompletionHost {
    super::completion::CompletionHost {
        notify,
        user_data: user_data as usize,
        token: token.map(|token| token.token.clone()),
        timeout: (timeout_ms > 0).then(|| std::time::Duration::from_millis(timeout_ms)),
        closed: tokio_util::sync::CancellationToken::new(),
        inflight: super::completion::Inflight::default(),
        answers_failures: false,
    }
}

/// The completion host of a v2 agent run: its requests follow the caller's token, or, with no caller
/// token, the run's own (made for host-served events; a failing event handler cancels it), so a
/// request in flight when that handler fails hears `__ish_cancel` at once, as with a caller token,
/// instead of when the run returns.
fn run_completion_host(
    notify: IshCompletionCallback,
    user_data: *mut c_void,
    token: Option<&IshCancellationToken>,
    timeout_ms: u64,
    cancellation: Option<&RunCancellation>,
) -> super::completion::CompletionHost {
    let mut host = completion_host(notify, user_data, token, timeout_ms);
    if host.token.is_none() {
        host.token = cancellation.map(|run| run.token.clone());
    }
    host
}

/// A completion host whose address is handed to trampolines. A host-callback thread of an abandoned
/// step or tool request can outlive the native call, so the host lives on the heap rather than on
/// the call's stack; when the call returns it is closed (such a thread stops waiting and never calls
/// `notify` again) and retired, not freed.
struct OwnedCompletionHost(Option<Box<super::completion::CompletionHost>>);

impl OwnedCompletionHost {
    fn new(
        notify: IshCompletionCallback,
        user_data: *mut c_void,
        token: Option<&IshCancellationToken>,
        timeout_ms: u64,
    ) -> Self {
        Self(Some(Box::new(completion_host(
            notify, user_data, token, timeout_ms,
        ))))
    }

    fn ptr(&self) -> *mut c_void {
        self.0.as_deref().map_or(std::ptr::null(), |host| {
            host as *const super::completion::CompletionHost
        }) as *mut c_void
    }
}

impl Drop for OwnedCompletionHost {
    fn drop(&mut self) {
        if let Some(host) = self.0.take() {
            host.close();
            super::completion::retire(host);
        }
    }
}

/// Completion-mode form of `ish_ffi_call_with_handlers`: instead of a blocking tool callback the
/// host registers `notify`, which Rust calls with a pending request `(id, name, args_json)` for
/// every handler it needs and then waits on that id only. The host returns from `notify` at once
/// and completes the id later from any thread with `ish_ffi_callback_complete`,
/// `ish_ffi_callback_fail` or `ish_ffi_callback_cancel`, so handlers of one call run
/// concurrently and may wait on one another. `request_json` is `{"operation", "payload",
/// "callback_timeout_ms"?}`; `callback_timeout_ms` is the per-handler deadline (0 or absent:
/// none). A missed deadline fails the handler with `HandlerTimeout:` (error code
/// `handler_timeout`); a cancelled token fails it with `operation cancelled`. Rust tells the host a
/// pending id was abandoned with the reserved name `__ish_cancel` and `{"id","reason"}` (id 0).
/// `operation` may also name any other catalog operation: it takes no handlers and runs as with
/// `ish_ffi_call` (same envelope), except that a cancelled `token` stops `sandbox.process.execute`
/// (killing the child's process group) and the `mcp.transport.*` requests (abandoning them) with
/// `operation cancelled`.
/// The contract is published in crates/ish-core/schemas/host-callbacks.json
/// (`entry_points.ish_ffi_call_with_completion_handlers`).
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// # Safety
/// `request_json` must be a valid NUL-terminated UTF-8 string. `notify` and `user_data` must stay
/// valid and thread-safe until this function returns; `notify` must not block or unwind. `token`
/// may be null; when set it must stay live until the call returns.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_call_with_completion_handlers(
    request_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let mut plain_envelope: Option<String> = None;
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let call_token = call_token(token)?;
        let cancellation = call_token.as_ref().map(|token| token.token.clone());
        if request_json.is_null() {
            return Err(crate::ffi::invalid_argument("request_json is required"));
        }
        let request_text = CStr::from_ptr(request_json)
            .to_str()
            .map_err(|error| format!("request_json is invalid UTF-8: {error}"))?;
        // `{"operation", "payload"}`: the payload keeps the whole read depth.
        let request: serde_json::Value = super::parse_wrapped_request(request_text, 1)?;
        let request = wrapper("ish_ffi_call_with_completion_handlers", request)?;
        let timeout_ms = match request.get("callback_timeout_ms") {
            None | Some(serde_json::Value::Null) => 0,
            Some(value) => value.as_u64().ok_or_else(|| {
                crate::ffi::invalid_argument("callback_timeout_ms must be a non-negative integer")
            })?,
        };
        let operation = request
            .get("operation")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| crate::ffi::invalid_argument("operation is required"))?;
        if !super::host_ops::HOST_OPERATIONS.contains(&operation) {
            // Any other catalog operation runs as with `ish_ffi_call`, under the call's token.
            let payload = &request["payload"];
            plain_envelope = Some(super::with_call_cancellation(cancellation, || {
                super::ish_invoke_json_from_host(operation, &payload.to_string())
            }));
            return Ok(serde_json::Value::Null);
        }
        let mut payload = super::request_walk::shape(operation, request["payload"].clone())?;
        let notify = notify.ok_or("completion callback is required")?;
        super::extra_members::fold(operation, &mut payload)?;
        super::required_members::require(operation, &payload)?;
        super::trace_abi_request(operation, || payload.to_string());
        if let Some(fault) = super::abi_hooks::fault(operation) {
            return Err(fault);
        }
        let host = completion_host(notify, user_data, call_token.as_deref(), timeout_ms);
        // The call's token also reaches a host callback a handle keeps (a data policy's engine).
        let outcome = super::with_call_cancellation(cancellation, || {
            super::host_ops::dispatch(operation, &payload, super::global_registry(), &host)
        })
        .ok_or_else(|| {
            crate::ffi::invalid_argument(format!(
                "operation '{operation}' does not take host handlers"
            ))
        })?;
        if let Some(message) = call_token.and_then(|token| token.failure.lock().clone()) {
            return Err(format!(
                "{}{message}",
                super::completion::STREAM_HANDLER_FAILED_PREFIX
            ));
        }
        let mut data = outcome?;
        super::abi_hooks::poison_value(operation, &mut data);
        super::unset_members::omit(operation, &mut data);
        super::trace_abi_data(operation, &data);
        Ok(data)
    }));
    if let (Ok(Ok(_)), Some(envelope)) = (&result, plain_envelope) {
        return CString::new(envelope)
            .unwrap_or_else(|_| CString::new(super::envelope::NUL_BYTE_ENVELOPE).unwrap())
            .into_raw();
    }
    let envelope = match result {
        Ok(Ok(data)) => super::success_envelope(data),
        Ok(Err(error)) => error_envelope(error),
        Err(_) => super::error_envelope(
            "Rust core panicked while running a host-handler operation".to_string(),
        ),
    };
    CString::new(super::json_text(&envelope))
        .unwrap_or_else(|_| CString::new(super::envelope::NUL_BYTE_ENVELOPE).unwrap())
        .into_raw()
}

/// A run refused before it started: a stream it names is done at once, with the refusal as its
/// outcome, so its consumer does not wait for a run that never comes.
///
/// # Safety
/// `payload_ptr` must be null or a valid NUL-terminated string.
unsafe fn refused_run(payload_ptr: *const c_char, error: String) -> *mut c_char {
    if !payload_ptr.is_null() {
        // Read lossily: a payload that is not UTF-8 still ends the stream it names.
        super::stream::refuse_run_in(&CStr::from_ptr(payload_ptr).to_string_lossy(), &error);
    }
    ffi_error(error)
}

#[allow(clippy::too_many_arguments)] // Mirrors the C entry point it backs.
unsafe fn ffi_agent_completion_v2(
    payload_ptr: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
    callback_timeout_ms: u32,
    handlers: u32,
) -> *mut c_char {
    use super::completion as completion_mode;
    let Some(notify) = notify else {
        return refused_run(payload_ptr, "completion callback is required".into());
    };
    let handlers = match completion_mode::handler_kinds(handlers) {
        Ok(handlers) => handlers,
        Err(error) => return refused_run(payload_ptr, error),
    };
    if !payload_ptr.is_null() {
        // The run and stream entries are the `agent.run` operation: traced like every operation that goes through `ish_invoke_json`.
        let text = CStr::from_ptr(payload_ptr).to_string_lossy();
        super::trace_abi_request("agent.run", || {
            super::request_walk::traced("agent.run", &text)
        });
        if let Some(fault) = super::abi_hooks::fault("agent.run") {
            return refused_run(payload_ptr, fault);
        }
    }
    let token = match call_token(token) {
        Ok(token) => token,
        Err(error) => return refused_run(payload_ptr, error),
    };
    let token = token.as_deref();
    let streams = named_streams(payload_ptr);
    let host_events = handlers & completion_mode::HANDLER_EVENT != 0;
    // Host-served events report a failing handler on the run's token (a fresh one without `token`).
    let cancellation = token
        .map(IshCancellationToken::run_cancellation)
        .or_else(|| {
            host_events.then(|| super::RunCancellation {
                token: tokio_util::sync::CancellationToken::new(),
                failure: Arc::new(parking_lot::Mutex::new(None)),
            })
        });
    let mut host = run_completion_host(
        notify,
        user_data,
        token,
        u64::from(callback_timeout_ms),
        cancellation.as_ref(),
    );
    if !streams.is_empty() {
        // Closing the run's stream cancels the run: the host's requests follow it as they follow the
        // call's token (abandoned, or told with `__ish_cancel` when Rust awaits them).
        let followed = host.token.as_ref().map_or_else(
            tokio_util::sync::CancellationToken::new,
            tokio_util::sync::CancellationToken::child_token,
        );
        for stream in streams.iter() {
            stream.link_cancellation(followed.clone());
        }
        host.token = Some(followed);
    }
    let run = Box::new(completion_mode::CompletionRun {
        host,
        on_event,
        event_user_data: user_data as usize,
        events: cancellation.clone().filter(|_| host_events),
    });
    let run_ptr = &*run as *const completion_mode::CompletionRun;
    // A model or tool request thread can outlive the run (an abandoned request): `run` is closed
    // and retired, not freed, when the run returns.
    let response = streams.run(|| {
        agent_run_response(
            payload_ptr,
            (on_event.is_some() || host_events).then_some(
                completion_mode::run_event_trampoline
                    as unsafe extern "C" fn(*const c_char, *mut c_void),
            ),
            None,
            (handlers & completion_mode::HANDLER_POLICY_DECISION != 0).then_some((
                completion_mode::policy_decision_trampoline as IshPolicyDecisionCallback,
                completion_mode::json_result_release as IshPolicyDecisionFreeCallback,
            )),
            run_ptr as *mut c_void,
            cancellation,
            Some((
                completion_mode::tool_trampoline,
                completion_mode::tool_trampoline_release,
                &(*run_ptr).host as *const completion_mode::CompletionHost as usize,
            )),
            (handlers & completion_mode::HANDLER_LIFECYCLE != 0).then_some((
                completion_mode::lifecycle_trampoline as IshLifecycleCallback,
                completion_mode::json_result_release as IshLifecycleResultFreeCallback,
            )),
            (handlers & completion_mode::HANDLER_MODEL != 0).then_some((
                completion_mode::model_trampoline as IshModelCallCallback,
                completion_mode::json_result_release as IshModelResultFreeCallback,
            )),
            super::HostRunExtras {
                staged_tools: handlers & completion_mode::HANDLER_TOOL_STAGES != 0,
                draft_model: (handlers & completion_mode::HANDLER_DRAFT_MODEL != 0).then_some((
                    completion_mode::draft_model_trampoline as IshModelCallCallback,
                    completion_mode::json_result_release as IshModelResultFreeCallback,
                    run_ptr as usize,
                )),
            },
        )
    });
    #[cfg(test)]
    super::test_pause::at("agent_run.before_host_close", &format!("{user_data:p}"));
    // The host hears of every request the run abandoned before the run's stream (if any) has its
    // outcome: a consumer that waits for `agent.stream.result` sees those notices first.
    run.host.close();
    completion_mode::retire(run);
    streams.record_outcome(&response);
    // The test hook poisons the answer the host receives, as the dispatcher does for every other operation.
    response_envelope(response.map(|mut data| {
        super::abi_hooks::poison_value("agent.run", &mut data);
        data
    }))
}

/// Completion-mode agent run: host tools are requested through `notify` as pending ids (see
/// `ish_ffi_call_with_completion_handlers`) instead of a blocking tool callback, so the tool calls
/// of one model turn run concurrently and tools may wait on one another. Each tool is requested as
/// `(tool_name, arguments_json)` and completed with a result text; `ish_ffi_callback_fail` is a
/// tool failure reported to the model. `callback_timeout_ms` (0 = none) is the per-tool deadline.
/// `token` may be null.
/// The host can also serve policy decisions, lifecycle events and model calls.
/// `handlers` is a bit mask: 1 policy decision, 2 lifecycle, 4 model, 8 tool
/// stages, 16 draft model. Each selected kind is requested through notify under
/// the reserved name "__ish_policy_decision", "__ish_lifecycle", "__ish_model",
/// "__ish_tool_stage" or "__ish_draft_model" with the request JSON of the
/// classic callback, and completed with its JSON result (a lifecycle completion
/// of null means no change; ish_ffi_callback_fail is the nonzero classic
/// status). Kinds not selected behave as a null classic callback. Unknown bits
/// are an error.
/// Bit 8: a host tool descriptor with "staged": true is driven by Rust through
/// stages, each requested as ("__ish_tool_stage", {"stage": "prepare" |
/// "normalize" | "before" | "invoke" | "after" | "discard" | "finish", "tool",
/// "token", "arguments", "output" (after only), "publish" (finish only)}).
/// Rust mints the invocation "token" (`ish-inv-<n>`) and sends it with prepare; every later stage of
/// that invocation carries it. prepare completes {"arguments": <normalized>};
/// invoke and after complete {"output": "<text>"}; the others complete null.
/// A prepare result that is not JSON fails the run.
/// A "staged" tool without bit 8 is an error. Bit 16: agent.run
/// "speculative_draft_model": {"host": true} is served through
/// "__ish_draft_model" with the "__ish_model" request/response JSON; without
/// bit 16 it is an error. Bit 32: each stream event of the run is requested as
/// ("__ish_event", <event>) and the run waits for its completion (the text is
/// ignored); a failed completion cancels the run, which ends with code
/// stream_handler_failed naming that request (details.callback_id).
/// With `"stream_handle"` (from agent.stream.open) in the request, any agent
/// run entry point streams into that Rust pull stream: the run starts at the
/// first agent.stream.advance, blocks while the stream holds 64 events and marks
/// it done when it ends; agent.stream.close cancels it. A token already
/// cancelled when a run starts fails it with code stream_cancelled.
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// # Safety
/// `payload_json` must be null or a valid NUL-terminated UTF-8 string. `notify`, `user_data` and a
/// non-null `token` must stay valid and thread-safe until the call returns; `notify` must not
/// block or unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_run_completion_v2(
    payload_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
    callback_timeout_ms: u32,
    handlers: u32,
) -> *mut c_char {
    ffi_agent_completion_v2(
        payload_json,
        None,
        notify,
        user_data,
        token,
        callback_timeout_ms,
        handlers,
    )
}

/// Streaming form of `ish_ffi_agent_run_completion_v2`: `on_event` receives each serialized
/// `StreamEvent` and must copy it before returning. A host whose event handler fails reports it
/// with `ish_ffi_cancellation_token_fail(token, message)`; the run is cancelled and the call
/// returns the `stream_handler_failed` error. `token` may be null (then failures cannot be
/// reported).
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// # Safety
/// As `ish_ffi_agent_run_completion_v2`; `on_event` must also be thread-safe and must not unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_agent_stream_completion_v2(
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
    callback_timeout_ms: u32,
    handlers: u32,
) -> *mut c_char {
    // `on_event` is optional: a stream (`stream_handle` in the payload) is pulled through `agent.stream.advance` / `event`.
    ffi_agent_completion_v2(
        payload_json,
        on_event,
        notify,
        user_data,
        token,
        callback_timeout_ms,
        handlers,
    )
}

/// 1 when the token was cancelled (by ish_ffi_cancellation_token_cancel, a
/// failing host handler reported with ish_ffi_cancellation_token_fail, or Rust),
/// otherwise 0. A NULL token reads as not cancelled.
///
/// # Safety
/// `token` must be null or live (see `ish_ffi_cancellation_token_cancel`).
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_cancellation_token_is_cancelled(
    token: *const IshCancellationToken,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        token_arg(token).is_some_and(|token| token.token.is_cancelled()) as i32
    }))
    .unwrap_or(0)
}

/// Completion-mode forms of ish_ffi_workflow_graph_run,
/// ish_ffi_workflow_callback_step_run and ish_ffi_transactional_side_effect_run:
/// the step handler or effect is requested through notify as (name, input_json)
/// and completed with its JSON result (ish_ffi_callback_fail is a failing
/// step). request_json, retries, backoff and cancellation are those of the
/// classic entry point; token may be NULL; callback_timeout_ms (0 = none) is the
/// per-request deadline.
///
/// Completion-mode `ish_ffi_workflow_graph_run`: each step handler is requested through `notify`
/// as `(handler_name, input_json)` and completed with the step's JSON result, so steps that run
/// concurrently in a graph can be asynchronous host functions. The request is that of
/// `ish_ffi_workflow_graph_run`; `callback_timeout_ms` (0 = none) is the per-step deadline.
///
/// `token` may be NULL. Once it is cancelled Rust starts no further step and does not wait for a
/// running one (unlike `ish_ffi_workflow_graph_run_cancelable`): the host gets that step's
/// `__ish_cancel` notice and the call fails with "workflow graph cancelled", code `stream_cancelled`,
/// while the step's function may still be running. A completion sent after that is ignored. A
/// cancelled run is not compensated.
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// # Safety
/// As `ish_ffi_workflow_graph_run`; `notify`, `user_data` and a non-null `token` must stay valid
/// until the call returns and `notify` must not block or unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_workflow_graph_run_completion(
    request_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
    callback_timeout_ms: u32,
) -> *mut c_char {
    let Some(notify) = notify else {
        return ffi_error("completion callback is required".into());
    };
    let host = OwnedCompletionHost::new(
        notify,
        user_data,
        token_arg(token).as_deref(),
        u64::from(callback_timeout_ms),
    );
    ish_ffi_workflow_graph_run_cancelable(
        request_json,
        Some(super::completion::tool_trampoline),
        Some(super::completion::tool_trampoline_release),
        host.ptr(),
        token,
    )
}

/// Completion-mode `ish_ffi_workflow_callback_step_run`: the step is requested through `notify`
/// as `(step_name, input_json)` on each attempt. Retries, backoff and cancellation stay in Rust.
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// # Safety
/// As `ish_ffi_workflow_callback_step_run` and `ish_ffi_workflow_graph_run_completion`.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_workflow_callback_step_run_completion(
    request_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
    callback_timeout_ms: u32,
) -> *mut c_char {
    let Some(notify) = notify else {
        return ffi_error("completion callback is required".into());
    };
    let host = OwnedCompletionHost::new(
        notify,
        user_data,
        token_arg(token).as_deref(),
        u64::from(callback_timeout_ms),
    );
    ish_ffi_workflow_callback_step_run(
        request_json,
        Some(super::completion::tool_trampoline),
        Some(super::completion::tool_trampoline_release),
        host.ptr(),
        token,
    )
}

/// Completion-mode `ish_ffi_transactional_side_effect_run`: the effect (and the reserved
/// `__ish_status_lookup` query) is requested through `notify` as `(tool_name, arguments_json)`.
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// # Safety
/// As `ish_ffi_transactional_side_effect_run` and `ish_ffi_workflow_graph_run_completion`.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_transactional_side_effect_run_completion(
    request_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token: *const IshCancellationToken,
    callback_timeout_ms: u32,
) -> *mut c_char {
    let Some(notify) = notify else {
        return ffi_error("completion callback is required".into());
    };
    let token = match call_token(token) {
        Ok(token) => token,
        Err(error) => return ffi_error(error),
    };
    let host = OwnedCompletionHost::new(
        notify,
        user_data,
        token.as_deref(),
        u64::from(callback_timeout_ms),
    );
    ish_ffi_transactional_side_effect_run(
        request_json,
        Some(super::completion::tool_trampoline),
        Some(super::completion::tool_trampoline_release),
        host.ptr(),
    )
}

/// Completion-mode ish_ffi_persistence_open_connector. Each storage request is
/// sent through notify as ("__ish_storage", request_json) and completed with the
/// response JSON; ish_ffi_callback_fail is a nonzero storage status and its
/// error_text becomes the storage error message (non-JSON text is wrapped as
/// {"error": text}). Invalid capacity / mode / overflow_policy options fail with
/// code "invalid_argument". The connector outlives the call: after the persistence handle is closed
/// and its last reference dropped, and unless the options say `"close_function": false` (the host has
/// nothing to do at the close: the close is done at once and only the closed notice follows), Rust sends the request ("__ish_storage_close", "{}") once, which
/// the host completes (any JSON) when its store is closed, or fails; a `handle.close` that dropped
/// that reference answers with the failure, and the handle is closed all the same. No other drop of the last
/// reference (`handle.release`, a released object that held it) waits for the host: the request comes from a
/// thread of Rust's own, a failure is only logged (`ish_ffi_callback_fail` answers 4), and notify may be called
/// after the call that dropped it returned. A `handle.close` or a store request on a blocked event loop's own
/// thread is refused when the host serves it on that loop. After `ish_ffi_host_quiesce` the request is not sent
/// and `handle.close` reports no failure for it. notify and
/// user_data must stay valid until Rust then sends notify(0, "__ish_storage_closed", "{}"). callback_timeout_ms (0 = none) is the
/// per-request deadline.
/// A Promise- or coroutine-based store therefore needs no blocking callback.
///
/// # Safety
/// A non-null `options_json` must be a valid NUL-terminated UTF-8 string; `notify` must be
/// thread-safe and must not block or unwind.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_persistence_open_connector_completion(
    options_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    callback_timeout_ms: u32,
) -> *mut c_char {
    let Some(notify) = notify else {
        return ffi_error("completion callback is required".into());
    };
    if let Err(error) = running_host() {
        return ffi_error(error);
    }
    let host = Box::new(completion_host(
        notify,
        user_data,
        None,
        u64::from(callback_timeout_ms),
    ));
    let raw = Box::into_raw(host) as *mut c_void;
    let out = ish_ffi_persistence_open_connector(
        options_json,
        Some(super::completion::storage_trampoline),
        Some(super::completion::json_result_release),
        Some(if has_close_function(options_json) {
            super::completion::storage_close
        } else {
            super::completion::storage_close_unasked
        }),
        raw,
    );
    // On error Rust retained nothing and the close callback never runs, so reclaim the host.
    let failed = CStr::from_ptr(out)
        .to_str()
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .is_some_and(|value| value["ok"] != json!(true));
    if failed {
        drop(Box::from_raw(raw as *mut super::completion::CompletionHost));
    }
    serving(options_json, Some(notify), user_data, out)
}

/// Whether a connector's host is asked to close its store: `close_function` of the open options, true when they do
/// not say. Options the open refuses are read as true; nothing is retained for them.
unsafe fn has_close_function(options_json: *const c_char) -> bool {
    let options = (!options_json.is_null())
        .then(|| CStr::from_ptr(options_json).to_str().ok())
        .flatten()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
    options.is_none_or(|options| options["close_function"] != json!(false))
}

/// Why nothing that would call the host is started once it was quiesced.
fn running_host() -> Result<(), String> {
    if super::completion::hosts_quiesced() {
        return Err(super::coded_error(
            "interrupted",
            "the host runtime is shutting down (ish_ffi_host_quiesce)",
        ));
    }
    Ok(())
}

/// Record what the retained session `(notify, user_data)` serves: the handles its open answered.
unsafe fn serving(
    options_json: *const c_char,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    out: *mut c_char,
) -> *mut c_char {
    let read = |text: *const c_char| {
        (!text.is_null())
            .then(|| {
                serde_json::from_str::<serde_json::Value>(&CStr::from_ptr(text).to_string_lossy())
            })
            .and_then(Result::ok)
    };
    if let (Some(notify), Some(answer)) = (notify, read(out)) {
        let named =
            read(options_json).map_or_else(Vec::new, |value| super::handles::handles_named(&value));
        let mut served = super::handles::handles_named(&answer);
        served.retain(|id| !named.contains(id));
        super::uses::record_answer(&named, &answer);
        // Every open that kept the host is counted, also one that answers no new handle: its closed notice gives the
        // count back.
        if answer["ok"] == true {
            super::uses::serves((notify as usize, user_data as usize), served);
        }
    }
    out
}

/// Wait for a stream consumer's turn (the `ticket` of its `stream`, which every pull has), then advance the stream (a
/// request with an `operation`), or run a `command` of a host handle (`HostHandle`), under the supplied cancellation token. The notification callback is unused. The response is an ordinary JSON envelope.
///
/// A non-null `token` that is freed or unknown is refused (`invalid_argument`).
///
/// # Safety
/// `request_json` must be a NUL-terminated UTF-8 string. The token, if
/// supplied, must remain live until this call returns. Release the answer with
/// `ish_ffi_free`.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_host_stream_wait(
    request_json: *const c_char,
    _notify: Option<IshCompletionCallback>,
    _user_data: *mut c_void,
    token: *const IshCancellationToken,
) -> *mut c_char {
    let result = catch_unwind(AssertUnwindSafe(|| {
        if request_json.is_null() {
            return Err(invalid_argument("request_json is required"));
        }
        let text = CStr::from_ptr(request_json)
            .to_str()
            .map_err(|error| invalid_argument(error.to_string()))?;
        let input = super::extra_members::parse_entry_request("ish_ffi_host_stream_wait", text)?;
        super::foreign_stream::check(&input)?;
        let cancellation = call_token(token)?.map(|token| token.token.clone());
        super::with_call_cancellation(cancellation, || {
            // A close of a host handle that may wait for the host's callbacks, run off the host's thread.
            if let Some(command) = input.get("command") {
                let answer = super::host_handle::host_handle_command(command.clone())?;
                return match answer.as_str() {
                    Some(envelope) => serde_json::from_str(envelope).map_err(|e| e.to_string()),
                    None => Ok(super::success_envelope(serde_json::Value::Null)),
                };
            }
            super::foreign_stream::wait(&input)?;
            match (input["stream"].as_str(), input["operation"].as_str()) {
                (Some(stream), Some(operation)) => {
                    let cell = input["cell"].as_u64();
                    let host_receipt = input["receipt"] == "host";
                    super::foreign_stream::pull(stream, operation, cell, host_receipt)
                }
                _ => Ok(super::success_envelope(serde_json::json!({}))),
            }
        })
    }))
    .unwrap_or_else(|_| Err("Rust core panicked during stream wait".into()));
    answer_text(result.unwrap_or_else(error_envelope))
}

/// The host pointers of a spawned call, moved to the thread that runs it. The caller of
/// `ish_ffi_spawn_completion` keeps them valid until the `__ish_done` notification.
struct SpawnedCall {
    on_event: Option<IshStreamEventCallback>,
    notify: IshCompletionCallback,
    user_data: usize,
    token: Option<Arc<IshCancellationToken>>,
    callback_timeout_ms: u32,
    handlers: u32,
}

// SAFETY: the pointers are only passed on to the entry point, whose contract requires them to be
// thread-safe; the caller keeps them alive until the final notification.
unsafe impl Send for SpawnedCall {}

impl SpawnedCall {
    /// Run `entry` on this thread and return its response.
    unsafe fn run(&self, entry: &str, payload: &CStr) -> *mut c_char {
        let (p, n, u) = (
            payload.as_ptr(),
            Some(self.notify),
            self.user_data as *mut c_void,
        );
        // The entry point resolves the token through a handle of its own.
        let handle = TokenHandle(self.token.as_ref().map_or(0, token_handle));
        #[cfg(test)]
        super::test_pause::at("spawned_call.token_handle", &payload.to_string_lossy());
        let t = handle.0 as usize as *const IshCancellationToken;
        let d = super::abi_hooks::callback_timeout_ms(self.callback_timeout_ms);
        let response = match entry {
            "ish_ffi_agent_run_completion_v2" => {
                ish_ffi_agent_run_completion_v2(p, n, u, t, d, self.handlers)
            }
            "ish_ffi_agent_stream_completion_v2" => {
                ish_ffi_agent_stream_completion_v2(p, self.on_event, n, u, t, d, self.handlers)
            }
            "ish_ffi_workflow_graph_run_completion" => {
                ish_ffi_workflow_graph_run_completion(p, n, u, t, d)
            }
            "ish_ffi_workflow_sequence_run_completion" => {
                ish_ffi_workflow_sequence_run_completion(p, n, u, t, d)
            }
            "ish_ffi_workflow_callback_step_run_completion" => {
                ish_ffi_workflow_callback_step_run_completion(p, n, u, t, d)
            }
            "ish_ffi_transactional_side_effect_run_completion" => {
                ish_ffi_transactional_side_effect_run_completion(p, n, u, t, d)
            }
            "ish_ffi_call_with_completion_handlers" => {
                ish_ffi_call_with_completion_handlers(p, n, u, t)
            }
            "ish_ffi_host_stream_wait" => ish_ffi_host_stream_wait(p, n, u, t),
            _ => {
                let not_a_call = || {
                    ffi_error("ish_ffi_call request must be {\"operation\", \"payload\"}".into())
                };
                let Ok(text) = payload.to_str() else {
                    return not_a_call();
                };
                // `{"operation", "payload"}`: the payload keeps the whole read depth, as in a call without the wrapper.
                // No payload is an empty one here, as for a direct call.
                let request = match super::parse_wrapped_request(text, 1)
                    .map(|mut request| {
                        if let Some(members) = request.as_object_mut() {
                            members.entry("payload").or_insert_with(|| json!({}));
                        }
                        request
                    })
                    .and_then(|request| wrapper("ish_ffi_spawn_completion", request))
                {
                    Ok(request) => request,
                    Err(error) => return ffi_error(error),
                };
                let operation = request["operation"].as_str().map(CString::new);
                match (operation, CString::new(request["payload"].to_string())) {
                    (Some(Ok(op)), Ok(body)) => {
                        // The operation runs under the call's token: a cancellable operation (`cancellable`
                        // in operation-schemas.json) ends with `stream_cancelled` when it fires, also when it
                        // was cancelled before the call started.
                        let cancellation = self.token.as_ref().map(|token| token.token.clone());
                        super::with_call_cancellation(cancellation, || {
                            ish_ffi_call(op.as_ptr(), body.as_ptr())
                        })
                    }
                    _ => not_a_call(),
                }
            }
        };
        response
    }
}

/// The handle through which the entry point of a spawned call resolves the call's token (0: none), released when
/// dropped: also when the call panics.
struct TokenHandle(u64);

impl Drop for TokenHandle {
    fn drop(&mut self) {
        let _ = ish_ffi_cancellation_token_release(self.0);
    }
}

const SPAWN_ENTRIES: [&str; 9] = [
    "ish_ffi_agent_run_completion_v2",
    "ish_ffi_agent_stream_completion_v2",
    "ish_ffi_workflow_graph_run_completion",
    "ish_ffi_workflow_sequence_run_completion",
    "ish_ffi_workflow_callback_step_run_completion",
    "ish_ffi_transactional_side_effect_run_completion",
    "ish_ffi_call",
    "ish_ffi_call_with_completion_handlers",
    "ish_ffi_host_stream_wait",
];

/// Starts a completion entry point on a new Rust thread and returns at once, so a host whose
/// callbacks run on its event loop (Node.js) parks none of its own threads for the call. `entry`
/// names `ish_ffi_agent_run_completion_v2`, `ish_ffi_agent_stream_completion_v2`, `ish_ffi_workflow_sequence_run_completion`,
/// `ish_ffi_workflow_graph_run_completion`, `ish_ffi_workflow_callback_step_run_completion`,
/// `ish_ffi_transactional_side_effect_run_completion`, `ish_ffi_call` (then `payload_json` is
/// `{"operation", "payload"}`) or `ish_ffi_call_with_completion_handlers` (its request; the named
/// handlers are requested through `notify`), or `ish_ffi_host_stream_wait` (a stream turn); the other arguments go to it as it takes them (`on_event` to the
/// stream only; the token, `callback_timeout_ms` and `handlers` where it has them). A host's blocking call also
/// sets bit 31 of `handlers` (`SPAWN_BLOCKING_CALL`, stripped before the entry point): Rust then serves the call's
/// handlers one at a time (`BLOCKING_HANDLER_BOUND`), so a blocking call never overlaps two handlers in any SDK;
/// without the bit the call's handlers run concurrently (a fleet bounds its own with `max_concurrency`). `token_id` is
/// 0 or an id from `ish_ffi_cancellation_token_create`; the call holds that token until it ends.
/// When the entry point returns, Rust calls `notify(0, "__ish_done", response_json, user_data)`
/// once, its last call to the host for this call, and releases the response itself. Returns 0
/// when started, 1 for an unknown entry, 2 for an unknown or released `token_id`, 3 for a NULL or
/// non-UTF-8 string, 4 when no thread could be started and 6 once the host was quiesced
/// (`ish_ffi_host_quiesce`); then `notify` is never called, and a stream the payload names (`stream_handle`) that no
/// run took is done, with the refusal as its outcome.
///
/// # Safety
/// As the named entry point, except that `notify`, `on_event` and `user_data` must stay valid
/// until the `__ish_done` notification; `notify` must not unwind.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn ish_ffi_spawn_completion(
    entry: *const c_char,
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token_id: u64,
    callback_timeout_ms: u32,
    handlers: u32,
) -> i32 {
    // The thread that makes a blocking call waits for it, and its event loop with it.
    let event_loop = match handlers & super::completion::SPAWN_BLOCKING_CALL {
        0 => 0,
        _ => super::loops::current(),
    };
    spawn_completion(
        entry,
        payload_json,
        on_event,
        notify,
        user_data,
        token_id,
        callback_timeout_ms,
        handlers,
        event_loop,
    )
}

/// `ish_ffi_spawn_completion` of a call that blocks the event loop `event_loop` (0: none).
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn spawn_completion(
    entry: *const c_char,
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token_id: u64,
    callback_timeout_ms: u32,
    handlers: u32,
    event_loop: u64,
) -> i32 {
    let (status, pins) = start_completion(
        entry,
        payload_json,
        on_event,
        notify,
        user_data,
        token_id,
        callback_timeout_ms,
        handlers,
        event_loop,
    );
    finish_start(status, payload_json, pins);
    status
}

/// What a spawn does once its call has started or not: the pins of a call that did not start are
/// dropped, and the stream a refused call names ends. Dropping pins can close a released handle, which
/// runs host code, so a caller of [`start_completion`] holds no lock here.
pub(super) unsafe fn finish_start(
    status: i32,
    payload_json: *const c_char,
    pins: Option<super::handles::Pins>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| drop(pins)));
    if status != 0 {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            refused_run(payload_json, spawn_refusal(status))
        }))
        .map(|answer| ish_ffi_free(answer));
    }
}

/// The part of [`spawn_completion`] that starts the call, without running host code: its status and,
/// for a call that did not start, its pins, for [`finish_start`].
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn start_completion(
    entry: *const c_char,
    payload_json: *const c_char,
    on_event: Option<IshStreamEventCallback>,
    notify: Option<IshCompletionCallback>,
    user_data: *mut c_void,
    token_id: u64,
    callback_timeout_ms: u32,
    handlers: u32,
    event_loop: u64,
) -> (i32, Option<super::handles::Pins>) {
    super::pin::pin_library();
    // The pins of the call, which its thread takes when it starts.
    let held = std::sync::Arc::new(parking_lot::Mutex::new(None));
    let status = catch_unwind(AssertUnwindSafe(|| {
        let (Some(notify), false, false) = (notify, entry.is_null(), payload_json.is_null()) else {
            return super::completion::COMPLETION_INVALID_ARGUMENT;
        };
        let Ok(entry) = CStr::from_ptr(entry).to_str() else {
            return super::completion::COMPLETION_INVALID_ARGUMENT;
        };
        let Some(entry) = SPAWN_ENTRIES.iter().copied().find(|name| *name == entry) else {
            return 1;
        };
        if super::completion::hosts_quiesced() {
            return super::completion::SPAWN_HOSTS_QUIESCED;
        }
        let token = match token_id {
            0 => None,
            id => match token_by_id(id) {
                Ok(token) => Some(token),
                Err(_) => return 2,
            },
        };
        let payload = CStr::from_ptr(payload_json).to_owned();
        // Pinned before this call returns, so the handles stay open for the whole spawned call even when
        // the SDK objects that own them are collected while it runs (see `handles::Pins`).
        // One read of the request serves its pins and the handles it names.
        let request: serde_json::Value =
            serde_json::from_str(&payload.to_string_lossy()).unwrap_or_default();
        let pins = super::handles::Pins::of_call(entry, &request);
        // A blocking call (the caller waits on its own thread) has Rust serve its handlers one at a time.
        let blocking = handlers & super::completion::SPAWN_BLOCKING_CALL != 0;
        let call = SpawnedCall {
            on_event,
            notify,
            user_data: user_data as usize,
            token,
            callback_timeout_ms,
            handlers: handlers & !super::completion::SPAWN_BLOCKING_CALL,
        };
        // A blocking pull of the run's stream waits on this call's handlers (`uses`).
        let named = super::handles::handles_named(&request);
        for id in &named {
            super::test_pause::at("spawn.pinned", id);
        }
        drop(request);
        let host = (notify as usize, user_data as usize);
        super::uses::spawned(host, named);
        // Last before the thread: from here on `quiesce_hosts` ends the call.
        let Some(number) = super::completion::begin_call(notify, user_data as usize) else {
            super::uses::served(host);
            return super::completion::SPAWN_HOSTS_QUIESCED;
        };
        *held.lock() = Some(pins);
        let taken = held.clone();
        let spawned = std::thread::Builder::new()
            .name("ish-spawned-call".into())
            .stack_size(spawned_call_stack())
            .spawn(move || {
                super::loops::set_current(event_loop);
                if blocking {
                    super::loops::set_blocking_call();
                }
                let call = call;
                let pins = taken.lock().take();
                let bound = blocking.then(|| {
                    super::completion::bound_handlers(
                        call.notify,
                        call.user_data,
                        super::completion::BLOCKING_HANDLER_BOUND,
                    )
                });
                let response = catch_unwind(AssertUnwindSafe(|| call.run(entry, &payload)))
                    .unwrap_or_else(|_| ffi_error(format!("Rust core panicked in {entry}")));
                drop(bound);
                // The call's pins drop before the host hears it is done: a handle the host
                // releases right after the done notice closes at once.
                drop(pins);
                // First: once `__ish_done` is out the host may use `user_data` for another call.
                super::uses::served((call.notify as usize, call.user_data));
                super::completion::end_call(number, CStr::from_ptr(response));
                ish_ffi_free(response);
                super::host_threads::leave();
            });
        if spawned.is_ok() {
            return 0;
        }
        // No thread gives the count of the call back.
        super::uses::served(host);
        // A call the quiesce already ended answers 0: its host heard `__ish_done`.
        if super::completion::drop_call(number) {
            4
        } else {
            0
        }
    }))
    .unwrap_or(super::completion::COMPLETION_INVALID_ARGUMENT);
    // A thread that started may not have taken them yet: they are its own.
    let pins = (status != 0).then(|| held.lock().take()).flatten();
    (status, pins)
}

/// The stack of a spawned call's thread; a test that refuses it asks for one no system gives.
fn spawned_call_stack() -> usize {
    #[cfg(test)]
    if super::test_pause::thread_refused("ish-spawned-call") {
        return 1 << 60;
    }
    8 << 20
}

/// Why `ish_ffi_spawn_completion` answered `status`, as the outcome of a stream its refused call names.
fn spawn_refusal(status: i32) -> String {
    match status {
        1 => super::invalid_argument("ish_ffi_spawn_completion: unknown entry"),
        2 => super::invalid_argument("the cancellation token is unknown or freed"),
        4 => "ish_ffi_spawn_completion: no thread could be started".into(),
        super::completion::SPAWN_HOSTS_QUIESCED => super::coded_error(
            "interrupted",
            "the host runtime is shutting down (ish_ffi_host_quiesce)",
        ),
        _ => super::invalid_argument(
            "ish_ffi_spawn_completion: a NULL argument or an entry that is not UTF-8",
        ),
    }
}

/// Complete a pending completion-mode callback with its result text (a JSON text for named
/// handlers, the tool result text for agent tools). Callable from any thread. Returns 0 on
/// success, 1 if `id` was never issued, 2 if it already finished (completed, cancelled, timed out
/// or abandoned) and 3 for a null or non-UTF-8 string. Never undefined behaviour for any id.
///
/// # Safety
/// `result_json` must be null or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_callback_complete(id: u64, result_json: *const c_char) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if result_json.is_null() {
            return super::completion::COMPLETION_INVALID_ARGUMENT;
        }
        match CStr::from_ptr(result_json).to_str() {
            // A result that names something undeclared fails the request, as a call that does is refused.
            Ok(text) => match super::request_walk::undeclared_report(text) {
                Some(report) => super::completion::fail(id, report),
                None => super::completion::complete(id, text.to_owned()),
            },
            Err(_) => super::completion::COMPLETION_INVALID_ARGUMENT,
        }
    }))
    .unwrap_or(super::completion::COMPLETION_INVALID_ARGUMENT)
}

/// Fail a pending completion-mode callback: `error_text` is the handler's failure report, as the
/// result text of a nonzero status of the synchronous callback: compact JSON `{"type", "message"}`
/// plus `"code"` and `"details"` (any JSON) for a typed ISH error (`"type"` only marks the report
/// and is never read; plain text is the message). Same return codes as `ish_ffi_callback_complete`,
/// and 4 when the failure was delivered and no error envelope will ever name it (a server's handler,
/// whose failure is answered as its response, or a fleet job's, recorded as the job's error): the
/// host keeps the failure's error object, to attach it as the cause of the error that names the
/// request (`details.callback_id`), only after 0 and drops it after any other answer.
///
/// # Safety
/// `error_text` must be null or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_callback_fail(id: u64, error_text: *const c_char) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if error_text.is_null() {
            return super::completion::COMPLETION_INVALID_ARGUMENT;
        }
        match CStr::from_ptr(error_text).to_str() {
            Ok(text) => super::completion::fail(id, text.to_owned()),
            Err(_) => super::completion::COMPLETION_INVALID_ARGUMENT,
        }
    }))
    .unwrap_or(super::completion::COMPLETION_INVALID_ARGUMENT)
}

/// Fail a pending completion-mode callback whose host handler answered a blocking call with a pending
/// awaitable (a promise, coroutine or unfinished future). A blocking call serves its handlers
/// synchronously on the calling thread, so such a handler can never complete there; the host calls
/// this instead of completing the request, and Rust ends the call with code
/// `async_handler_in_sync_call` and its own message, the same in every SDK. The function may run
/// already, so Rust also sends the request's `__ish_cancel` notice: the host keeps the function's
/// cancellation until its work ends. Same return codes as `ish_ffi_callback_complete` (3 never occurs).
#[no_mangle]
pub extern "C" fn ish_ffi_callback_reject_async(id: u64) -> i32 {
    catch_unwind(|| super::completion::refuse(id))
        .unwrap_or(super::completion::COMPLETION_INVALID_ARGUMENT)
}

/// Tells Rust that the function the host has for the pending completion-mode callback `id` answers later: it is
/// asynchronous, or it answered with an awaitable. Rust decides whether the call that asked can wait for that. `0`:
/// it waits; start or await the work and complete the request. `2` (the request is over: in a blocking call Rust
/// refused it now, as `ish_ffi_callback_reject_async` does) or `1` (unknown id): do not start the function; one that
/// runs already keeps its cancellation until its work ends, and Rust ignores its answer.
#[no_mangle]
pub extern "C" fn ish_ffi_callback_answers_later(id: u64) -> i32 {
    catch_unwind(|| super::completion::answers_later(id))
        .unwrap_or(super::completion::COMPLETION_INVALID_ARGUMENT)
}

/// Tells Rust which event loop the calling thread runs, until it is told another: `event_loop` is a
/// nonzero number of the host's choice for the loop, 0 for none (a thread runs none until it says so). A
/// blocking operation made on the thread (`ish_ffi_call`, `ish_ffi_pump_spawn` and an
/// `ish_ffi_spawn_completion` with bit 31 of `handlers`) blocks that loop until it ends. A host that serves
/// a request on that loop (`ish_ffi_callback_on_loop`) then gets the request refused, instead of a
/// hang, when the operation waits for something that needs the answer.
#[no_mangle]
pub extern "C" fn ish_ffi_thread_loop(event_loop: u64) {
    super::loops::set_current(event_loop);
}

/// Tells Rust that the host serves the pending completion-mode callback `id` on the event loop
/// `event_loop` (a number given to `ish_ffi_thread_loop`; 0: on no loop, which also ends an earlier
/// placement). While a blocking operation made on that loop's thread waits for something it cannot get before
/// the callback is answered (by the handles the operation names and what they use), Rust fails the
/// callback as `ish_ffi_callback_reject_async` does and sends its `__ish_cancel` notice. It does not
/// matter which came first, and an operation that can end without the answer refuses nothing. The host
/// calls it before it starts its function on the loop. Same return codes as `ish_ffi_callback_complete` (3 never
/// occurs); 2 also when the callback was refused now. After any nonzero answer the host does not start
/// the function; one that runs already keeps its cancellation until it ends, because the
/// `__ish_cancel` notice of the callback may still be on its way. A host that starts its functions on
/// threads of its own asks with `event_loop` 0 right before the start: 2 says that Rust gave the
/// callback up while the thread was starting.
#[no_mangle]
pub extern "C" fn ish_ffi_callback_on_loop(id: u64, event_loop: u64) -> i32 {
    catch_unwind(|| super::loops::place(id, event_loop))
        .unwrap_or(super::completion::COMPLETION_INVALID_ARGUMENT)
}

/// Stops Rust calling into the host, for a host runtime that is shutting down (an interpreter that is
/// exiting while a run, a stream or a retained session is still alive): waits for every `notify` call
/// running now and makes none after it returns, in the whole process and for good. Its last calls are
/// made before it returns, on this thread: each spawned call that is still open gets its `__ish_done`
/// notice, with the error `spawn_failed` (status 6) as a call spawned later gets it. A request Rust
/// would send from then on fails as cancelled and a closed notice is dropped, so the host must not
/// wait for one. Every other entry point stays callable.
#[no_mangle]
pub extern "C" fn ish_ffi_host_quiesce() {
    let _ = catch_unwind(super::completion::quiesce_hosts);
}

/// Names the failure of a classic (non-completion) host callback. A host calls it on the callback's
/// own thread, from inside a callback that is about to return its failure status, and keeps its own
/// error object under the returned id. When the native call that made the callback then fails
/// because of that failure, its error envelope carries `details.callback_id` (this id),
/// `details.callback_kind` and `details.callback_name` (and the code `host_callback_failed` when no
/// more specific code applies), so the host attaches exactly that error object as the cause. A
/// completion-mode host does not call it: the id of a request it failed with `ish_ffi_callback_fail`
/// is that request's id. Ids are process-unique and never 0.
#[no_mangle]
pub extern "C" fn ish_ffi_callback_failure_id() -> u64 {
    catch_unwind(super::host_failure::new_failure_id).unwrap_or(0)
}

/// Streams one text chunk of a pending "__ish_model" request whose request JSON
/// has "stream": true (a model call Rust makes as a stream). Call it any number
/// of times before ish_ffi_callback_complete; the completion's response is the
/// final value, and its content is emitted as one chunk if none was streamed.
/// The run emits each chunk as a token event; for other requests the chunk is ignored.
/// Returns 0 when the chunk was taken (or ignored, for a request that is not a stream) and a
/// refusal otherwise: 1 if `id` was never issued, 2 if the request already finished (completed,
/// failed, cancelled, timed out or abandoned), 3 for a null or non-UTF-8 `text`. A host that gets a
/// non-zero status raises `ish_ffi_host_error("chunk_refused", {"status": <status>})`: Rust adds
/// `details.reason` and the message.
///
/// # Safety
/// `text` must be null or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_callback_chunk(id: u64, text: *const c_char) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if text.is_null() {
            return super::completion::COMPLETION_INVALID_ARGUMENT;
        }
        match CStr::from_ptr(text).to_str() {
            Ok(text) => super::completion::chunk(id, text.to_owned()),
            Err(_) => super::completion::COMPLETION_INVALID_ARGUMENT,
        }
    }))
    .unwrap_or(super::completion::COMPLETION_INVALID_ARGUMENT)
}

/// Cancel one pending completion-mode callback: the waiting request fails as cancelled (code
/// `stream_cancelled`; a cancelled tool request ends the run, it is never a model-visible tool
/// error). Same return codes as `ish_ffi_callback_complete` (3 never occurs).
#[no_mangle]
pub extern "C" fn ish_ffi_callback_cancel(id: u64) -> i32 {
    catch_unwind(|| super::completion::finish(id, Err(super::completion::CANCELLED.to_string())))
        .unwrap_or(super::completion::COMPLETION_INVALID_ARGUMENT)
}

/// Reports that a host stream or event handler failed, and cancels the run that
/// uses `token`. The call that was given the token returns the error envelope
/// code "stream_handler_failed" with the text "StreamHandlerFailed: <message>"
/// instead of a plain cancellation; the first reported message wins. Callable
/// from any thread, also after the handler returned (stream callbacks return
/// void, so this is how a failing handler becomes visible to Rust). Works with
/// every *_cancelable entry point and with the completion entry points.
/// A NULL token is ignored.
/// A null `message` reads as "stream handler failed".
///
/// # Safety
/// `token` must be null or live (see `ish_ffi_cancellation_token_cancel`); `message` must be null
/// or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn ish_ffi_cancellation_token_fail(
    token: *const IshCancellationToken,
    message: *const c_char,
) {
    if let Some(token) = token_arg(token) {
        fail_token(&token, message);
    }
}

/// # Safety
/// `message` must be null or a valid NUL-terminated string.
unsafe fn fail_token(token: &IshCancellationToken, message: *const c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let message = if message.is_null() {
            "stream handler failed".to_string()
        } else {
            CStr::from_ptr(message).to_string_lossy().into_owned()
        };
        token.failure.lock().get_or_insert(message);
        token.token.cancel();
    }));
}

fn ffi_error(error: String) -> *mut c_char {
    CString::new(error_envelope(error).to_string())
        .unwrap_or_else(|_| CString::new(super::envelope::NUL_BYTE_ENVELOPE).unwrap())
        .into_raw()
}

#[cfg(test)]
mod failure_report_tests {
    use super::host_failure_report;
    use serde_json::json;

    #[test]
    fn details_the_host_could_not_write_leave_the_code_and_message() {
        let report = host_failure_report(
            &json!({"message": "blocked", "code": "security_policy_violation",
            "details": {"half": 1}, "details_unwritable": true, "fallback": "IshError"}),
        );
        assert_eq!(
            report,
            json!({"type": "HostError", "message": "blocked",
            "code": "security_policy_violation", "details": null})
        );
    }

    #[test]
    fn an_error_nobody_waits_for_is_warned_of() {
        let log = crate::ffi::log_capture::Warnings::default();
        let _log = tracing::subscriber::set_default(log.clone());
        let report = r#"{"type":"HostError","message":"the release failed"}"#;
        super::unheard(report);
        let fields = log.fields();
        assert!(
            fields.iter().any(|field| field.contains(report)),
            "{fields:?}"
        );
    }

    #[test]
    fn the_warning_of_an_error_nobody_waits_for_hides_registered_secrets() {
        let secret = "correct-horse-battery-staple";
        let maskers = &crate::ffi::global_registry().maskers;
        let handle = "masker-of-the-unheard-test".to_string();
        maskers.insert(
            handle.clone(),
            crate::data_plane::masking::SecretMasker::new(vec![secret.into()]),
        );
        let log = crate::ffi::log_capture::Warnings::default();
        let _log = tracing::subscriber::set_default(log.clone());
        super::unheard(&format!(r#"{{"message":"login with {secret} failed"}}"#));
        maskers.remove(&handle);
        let fields = log.fields().join(" ");
        assert!(fields.contains("login with"), "{fields}");
        assert!(!fields.contains(secret), "{fields}");
    }
}

#[cfg(test)]
mod c_policy_callback_tests {
    use super::*;
    use crate::interceptors::LifecycleObserver;
    use crate::permissions::DataPlaneAccessControl;
    use crate::persistence::SqliteWalLogger;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    struct StorageCallbackState {
        rows: parking_lot::Mutex<std::collections::HashMap<String, Value>>,
        releases: AtomicUsize,
        closes: AtomicUsize,
        callback_thread: parking_lot::Mutex<Option<std::thread::ThreadId>>,
        close_thread: parking_lot::Mutex<Option<std::thread::ThreadId>>,
        close_in_tokio: AtomicBool,
    }

    unsafe extern "C" fn storage_callback(
        request: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        if request.is_null() || result.is_null() || user_data.is_null() {
            return -1;
        }
        let state = &*(user_data as *const StorageCallbackState);
        *state.callback_thread.lock() = Some(std::thread::current().id());
        let Ok(request) = CStr::from_ptr(request).to_str() else {
            return -1;
        };
        let Ok(request) = serde_json::from_str::<Value>(request) else {
            return -1;
        };
        let collection = request["collection"].as_str().unwrap_or_default();
        let key = request["key"].as_str().unwrap_or_default();
        let storage_key = format!("{collection}/{key}");
        let response = match request["op"].as_str() {
            Some("get") => state
                .rows
                .lock()
                .get(&storage_key)
                .cloned()
                .unwrap_or(Value::Null),
            Some("put") => {
                state
                    .rows
                    .lock()
                    .insert(storage_key, request["record"].clone());
                Value::Null
            }
            Some("put_if") => {
                let mut rows = state.rows.lock();
                match rows.entry(storage_key) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(request["record"].clone());
                        Value::Bool(true)
                    }
                    std::collections::hash_map::Entry::Occupied(_) => Value::Bool(false),
                }
            }
            Some("query") => Value::Array(Vec::new()),
            Some("delete") => Value::Bool(state.rows.lock().remove(&storage_key).is_some()),
            _ => return -1,
        };
        let Ok(encoded) = CString::new(response.to_string()) else {
            return -1;
        };
        *result = encoded.into_raw();
        0
    }

    unsafe extern "C" fn storage_result_free(result: *const c_char, user_data: *mut c_void) {
        if !result.is_null() {
            drop(CString::from_raw(result as *mut c_char));
            if !user_data.is_null() {
                let state = &*(user_data as *const StorageCallbackState);
                state.releases.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    unsafe extern "C" fn storage_close(user_data: *mut c_void) {
        if !user_data.is_null() {
            let state = &*(user_data as *const StorageCallbackState);
            *state.close_thread.lock() = Some(std::thread::current().id());
            state.close_in_tokio.store(
                tokio::runtime::Handle::try_current().is_ok(),
                Ordering::SeqCst,
            );
            state.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    unsafe extern "C" fn graph_step_callback(
        handler: *const c_char,
        _input: *const c_char,
        result: *mut *const c_char,
        _user_data: *mut c_void,
    ) -> i32 {
        if handler.is_null() || result.is_null() {
            return -1;
        }
        if CStr::from_ptr(handler).to_str().ok() != Some("echo") {
            return -1;
        }
        *result = CString::new(r#"{"answer":42}"#).unwrap().into_raw();
        0
    }

    unsafe extern "C" fn graph_step_result_free(result: *const c_char, _user_data: *mut c_void) {
        if !result.is_null() {
            drop(CString::from_raw(result as *mut c_char));
        }
    }

    struct SideEffectCallbackState {
        executions: AtomicUsize,
        status_result: parking_lot::Mutex<Option<String>>,
        status_error: std::sync::atomic::AtomicBool,
    }

    unsafe extern "C" fn side_effect_callback(
        name: *const c_char,
        input: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        if name.is_null() || input.is_null() || result.is_null() || user_data.is_null() {
            return 1;
        }
        let state = &*(user_data as *const SideEffectCallbackState);
        let Ok(name) = CStr::from_ptr(name).to_str() else {
            return 1;
        };
        let output = if name == "__ish_status_lookup" {
            if state.status_error.load(Ordering::SeqCst) {
                "provider unavailable".to_string()
            } else {
                state
                    .status_result
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "null".into())
            }
        } else {
            state.executions.fetch_add(1, Ordering::SeqCst);
            r#"{"executed":true}"#.into()
        };
        match CString::new(output) {
            Ok(output) => {
                *result = output.into_raw();
                if name == "__ish_status_lookup" && state.status_error.load(Ordering::SeqCst) {
                    1
                } else {
                    0
                }
            }
            Err(_) => 1,
        }
    }

    unsafe extern "C" fn side_effect_callback_release(
        result: *const c_char,
        _user_data: *mut c_void,
    ) {
        if !result.is_null() {
            drop(CString::from_raw(result as *mut c_char));
        }
    }

    fn ffi_call_json(operation: &str, payload: &Value) -> Value {
        let operation = CString::new(operation).unwrap();
        let payload = CString::new(payload.to_string()).unwrap();
        let response = unsafe { ish_ffi_call(operation.as_ptr(), payload.as_ptr()) };
        let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
        unsafe { ish_ffi_free(response) };
        serde_json::from_str(&text).unwrap()
    }

    fn run_side_effect(
        handle: &str,
        id: &str,
        key: &str,
        tier: &str,
        state: &SideEffectCallbackState,
    ) -> Value {
        let request = CString::new(
            json!({
                "handle": handle,
                "intent_id": id,
                "step_id": "step",
                "idempotency_key": key,
                "tool_name": "charge",
                "capability_tier": tier,
                "arguments": {"amount": 1}
            })
            .to_string(),
        )
        .unwrap();
        let response = unsafe {
            ish_ffi_transactional_side_effect_run(
                request.as_ptr(),
                Some(side_effect_callback),
                Some(side_effect_callback_release),
                state as *const SideEffectCallbackState as *mut c_void,
            )
        };
        let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
        unsafe { ish_ffi_free(response) };
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn the_side_effect_idempotency_key_is_derived_from_the_intent_and_step() {
        assert_eq!(derived_idempotency_key("intent", "step"), "intent:step");
        let state = SideEffectCallbackState {
            executions: AtomicUsize::new(0),
            status_result: parking_lot::Mutex::new(None),
            status_error: std::sync::atomic::AtomicBool::new(false),
        };
        let handle = ffi_call_json("persistence.create", &json!({"mode": "memory"}));
        let handle = handle["data"]["handle"].as_str().unwrap().to_owned();
        let run = |extra: Value| {
            let mut request = json!({"handle": handle, "intent_id": "derived", "step_id": "s",
                "tool_name": "charge", "capability_tier": "stable_idempotency", "arguments": {}});
            request
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let request = CString::new(request.to_string()).unwrap();
            let response = unsafe {
                ish_ffi_transactional_side_effect_run(
                    request.as_ptr(),
                    Some(side_effect_callback),
                    Some(side_effect_callback_release),
                    &state as *const SideEffectCallbackState as *mut c_void,
                )
            };
            let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
            unsafe { ish_ffi_free(response) };
            serde_json::from_str::<Value>(&text).unwrap()
        };
        assert_eq!(run(json!({}))["ok"], true);
        // The second call replays: the derived key is the same one.
        assert_eq!(
            run(json!({"idempotency_key": null}))["data"],
            json!({"executed": true})
        );
        assert_eq!(state.executions.load(Ordering::SeqCst), 1);
        let wrong = run(json!({"idempotency_key": 7}));
        assert_eq!(wrong["code"], "invalid_type", "{wrong}");
        assert_eq!(
            wrong["details"]["message"], "idempotency_key must be a string",
            "{wrong}"
        );
    }

    #[test]
    fn an_intent_can_run_many_steps_and_a_retried_step_is_a_replay() {
        for tier in ["stable_idempotency", "neither"] {
            let state = SideEffectCallbackState {
                executions: AtomicUsize::new(0),
                status_result: parking_lot::Mutex::new(None),
                status_error: std::sync::atomic::AtomicBool::new(false),
            };
            let handle = ffi_call_json("persistence.create", &json!({"mode": "memory"}));
            let handle = handle["data"]["handle"].as_str().unwrap().to_owned();
            let run = |step: &str| {
                let request = json!({"handle": handle, "intent_id": "one-intent", "step_id": step,
                    "tool_name": "charge", "capability_tier": tier, "arguments": {}});
                let request = CString::new(request.to_string()).unwrap();
                let response = unsafe {
                    ish_ffi_transactional_side_effect_run(
                        request.as_ptr(),
                        Some(side_effect_callback),
                        Some(side_effect_callback_release),
                        &state as *const SideEffectCallbackState as *mut c_void,
                    )
                };
                let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
                unsafe { ish_ffi_free(response) };
                serde_json::from_str::<Value>(&text).unwrap()
            };
            assert_eq!(run("first")["ok"], true, "{tier}");
            let second = run("second");
            assert_eq!(second["ok"], true, "{tier}: {second}");
            assert_eq!(state.executions.load(Ordering::SeqCst), 2, "{tier}");
            // Retrying either step replays its stored result instead of failing or running again.
            for step in ["first", "second"] {
                let again = run(step);
                assert_eq!(again["ok"], true, "{tier} {step}: {again}");
            }
            assert_eq!(state.executions.load(Ordering::SeqCst), 2, "{tier}");
            let by_key = ffi_call_json(
                "persistence.intent.get_by_key",
                &json!({"handle": handle, "idempotency_key": "one-intent:second"}),
            );
            assert_eq!(by_key["data"]["intent"]["step_id"], "second", "{by_key}");
        }
    }

    #[test]
    fn a_connector_store_keeps_each_step_of_an_intent_in_its_own_record() {
        let logger = SqliteWalLogger::from_connector(
            Arc::new(crate::persistence::InMemoryStorageConnector::new()),
            crate::persistence::WalMode::Memory,
            16,
            crate::persistence::OverflowPolicy::Reject,
        );
        for tier in [
            crate::CapabilityTier::StableIdempotency,
            crate::CapabilityTier::Neither,
        ] {
            let intent = |step: &str| {
                crate::SideEffectIntent::pending(
                    format!("conn-{tier:?}"),
                    step,
                    format!("conn-{tier:?}:{step}"),
                    "charge",
                    "{}",
                    tier,
                )
            };
            let id_of = |preparation| match preparation {
                crate::SideEffectPreparation::Execute { intent_id, .. } => intent_id,
                other => panic!("expected Execute, got {other:?}"),
            };
            let first = id_of(
                logger
                    .prepare_transactional_side_effect(&intent("a"))
                    .unwrap(),
            );
            let second = id_of(
                logger
                    .prepare_transactional_side_effect(&intent("b"))
                    .unwrap(),
            );
            assert_ne!(first, second);
            assert!(logger
                .get_intent_by_idempotency_key(&format!("conn-{tier:?}:b"))
                .unwrap()
                .is_some());
        }
    }

    fn seed_committed_intent(handle: &str, id: &str, key: &str) {
        let logger = global_registry().persistence.get(handle).unwrap();
        let intent = crate::SideEffectIntent::pending(
            id,
            "step",
            key,
            "charge",
            r#"{"amount":1}"#,
            crate::CapabilityTier::StatusLookup,
        );
        logger.persist_intent(&intent).unwrap();
        logger
            .update_intent_status(id, crate::SideEffectStatus::CommittedIntent, None, None)
            .unwrap();
    }

    #[test]
    fn c_transactional_side_effect_runner_owns_replay_lookup_and_reconciliation() {
        let opened = ffi_call_json("persistence.create", &json!({"mode":"memory"}));
        let handle = opened["data"]["handle"].as_str().unwrap();
        let state = SideEffectCallbackState {
            executions: AtomicUsize::new(0),
            status_result: parking_lot::Mutex::new(None),
            status_error: std::sync::atomic::AtomicBool::new(false),
        };

        let first = run_side_effect(
            handle,
            "ffi-stable",
            "ffi-stable-key",
            "stable_idempotency",
            &state,
        );
        assert_eq!(first["ok"], true, "{first}");
        let replay = run_side_effect(
            handle,
            "ffi-stable",
            "ffi-stable-key",
            "stable_idempotency",
            &state,
        );
        assert_eq!(replay["data"], json!({"executed":true}));
        assert_eq!(state.executions.load(Ordering::SeqCst), 1);

        seed_committed_intent(handle, "ffi-found", "ffi-found-key");
        *state.status_result.lock() = Some(r#"{"settled":true}"#.into());
        let found = run_side_effect(
            handle,
            "ffi-found",
            "ffi-found-key",
            "status_lookup",
            &state,
        );
        assert_eq!(found["data"], json!({"settled":true}));

        seed_committed_intent(handle, "ffi-miss", "ffi-miss-key");
        *state.status_result.lock() = None;
        let miss = run_side_effect(handle, "ffi-miss", "ffi-miss-key", "status_lookup", &state);
        assert_eq!(miss["ok"], true, "{miss}");
        assert_eq!(state.executions.load(Ordering::SeqCst), 2);

        seed_committed_intent(handle, "ffi-manual", "ffi-manual-key");
        state.status_error.store(true, Ordering::SeqCst);
        let manual = run_side_effect(
            handle,
            "ffi-manual",
            "ffi-manual-key",
            "status_lookup",
            &state,
        );
        assert_eq!(manual["ok"], false, "{manual}");
        assert!(
            manual["error"]
                .as_str()
                .unwrap()
                .contains("Manual reconciliation required"),
            "{manual}"
        );
        assert!(
            manual["error"]
                .as_str()
                .unwrap()
                .contains("ManualReconciliationRequired"),
            "{manual}"
        );
        assert_eq!(manual["code"], "manual_reconciliation_required", "{manual}");
        let logger = global_registry().persistence.get(handle).unwrap();
        assert_eq!(
            logger.get_intent("ffi-manual").unwrap().unwrap().status,
            crate::SideEffectStatus::ManualReconciliationRequired
        );
    }

    struct CallbackStepState(AtomicUsize);

    unsafe extern "C" fn retrying_step_callback(
        handler: *const c_char,
        _input: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        if handler.is_null() || result.is_null() || user_data.is_null() {
            return -1;
        }
        let state = &*(user_data as *const CallbackStepState);
        let attempt = state.0.fetch_add(1, Ordering::SeqCst);
        let output = if attempt == 0 {
            (1, "temporary host failure")
        } else {
            (0, r#"{"answer":42}"#)
        };
        *result = CString::new(output.1).unwrap().into_raw();
        output.0
    }

    #[test]
    fn c_workflow_graph_run_uses_rust_routing_and_host_step_callbacks() {
        let handle = "wal_graph_ffi_test";
        global_registry().persistence.insert(
            handle.into(),
            SqliteWalLogger::from_connector(
                Arc::new(crate::persistence::InMemoryStorageConnector::new()),
                crate::persistence::WalMode::Memory,
                16,
                crate::persistence::OverflowPolicy::Reject,
            ),
        );
        let request = CString::new(
            json!({
                "handle":handle,
                "workflow_id":"graph-test",
                "graph_handle":crate::ffi::workflow_graph::test_graph_handle(&json!({"entry":"first","max_steps":5,"nodes":[{"id":"first","handler":"echo"}],"edges":{"first":["END"]}})),
                "initial_state":{}
            })
            .to_string(),
        )
        .unwrap();
        let response = unsafe {
            ish_ffi_workflow_graph_run(
                request.as_ptr(),
                Some(graph_step_callback),
                Some(graph_step_result_free),
                std::ptr::null_mut(),
            )
        };
        let text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        let envelope: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(envelope["ok"], true, "{text}");
        assert_eq!(envelope["data"]["status"], "completed");
        assert_eq!(envelope["data"]["state"]["answer"], 42);
        global_registry().persistence.remove(handle);
    }

    #[test]
    fn c_workflow_graph_run_cancelable_stops_before_the_next_step() {
        /// The token the first step cancels and the steps that ran.
        struct Steps {
            token: *const IshCancellationToken,
            ran: AtomicUsize,
        }
        unsafe extern "C" fn cancel_in_the_first_step(
            handler: *const c_char,
            input: *const c_char,
            result: *mut *const c_char,
            user_data: *mut c_void,
        ) -> i32 {
            let steps = &*(user_data as *const Steps);
            steps.ran.fetch_add(1, Ordering::SeqCst);
            ish_ffi_cancellation_token_cancel(steps.token);
            graph_step_callback(handler, input, result, user_data)
        }
        let handle = "wal_graph_cancelable_test";
        global_registry().persistence.insert(
            handle.into(),
            SqliteWalLogger::from_connector(
                Arc::new(crate::persistence::InMemoryStorageConnector::new()),
                crate::persistence::WalMode::Memory,
                16,
                crate::persistence::OverflowPolicy::Reject,
            ),
        );
        let request = CString::new(
            json!({
                "handle":handle,
                "workflow_id":"graph-cancel",
                "graph_handle":crate::ffi::workflow_graph::test_graph_handle(&json!({"entry":"first",
                    "nodes":[{"id":"first","handler":"echo"},{"id":"second","handler":"echo"}],
                    "edges":{"first":["second"],"second":["END"]}})),
                "initial_state":{}
            })
            .to_string(),
        )
        .unwrap();
        let token = ish_ffi_cancellation_token_new();
        let steps = Steps {
            token,
            ran: AtomicUsize::new(0),
        };
        let response = unsafe {
            ish_ffi_workflow_graph_run_cancelable(
                request.as_ptr(),
                Some(cancel_in_the_first_step),
                Some(graph_step_result_free),
                &steps as *const Steps as *mut c_void,
                token,
            )
        };
        let text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        let cancelled: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(cancelled["ok"], false, "{cancelled}");
        assert_eq!(cancelled["error"], "workflow graph cancelled");
        assert_eq!(
            steps.ran.load(Ordering::SeqCst),
            1,
            "the second step ran after the token was cancelled"
        );
        unsafe { ish_ffi_cancellation_token_free(token) };
        global_registry().persistence.remove(handle);
    }

    #[test]
    fn c_workflow_graph_run_fails_before_running_when_a_handler_is_not_registered() {
        let handle = "wal_graph_registered_handlers_test";
        global_registry().persistence.insert(
            handle.into(),
            SqliteWalLogger::from_connector(
                Arc::new(crate::persistence::InMemoryStorageConnector::new()),
                crate::persistence::WalMode::Memory,
                16,
                crate::persistence::OverflowPolicy::Reject,
            ),
        );
        let graph = crate::ffi::workflow_graph::test_graph_handle(
            &json!({"entry":"first","nodes":[{"id":"first","handler":"echo"}],"edges":{"first":["END"]}}),
        );
        let run = |registered: Option<Value>| {
            let mut request = json!({"handle":handle,"workflow_id":"registered-handlers","graph_handle":graph,"initial_state":{}});
            if let Some(registered) = registered {
                request["registered_handlers"] = registered;
            }
            let request = CString::new(request.to_string()).unwrap();
            let response = unsafe {
                ish_ffi_workflow_graph_run(
                    request.as_ptr(),
                    Some(graph_step_callback),
                    Some(graph_step_result_free),
                    std::ptr::null_mut(),
                )
            };
            let text = unsafe { CStr::from_ptr(response) }
                .to_string_lossy()
                .into_owned();
            unsafe { ish_ffi_free(response) };
            serde_json::from_str::<Value>(&text).unwrap()
        };
        let missing = run(Some(json!(["other"])));
        assert_eq!(missing["ok"], false);
        assert_eq!(
            missing["error"],
            "no callback registered for workflow step 'echo'"
        );
        let listed = run(Some(json!(["echo", "other"])));
        assert_eq!(listed["ok"], true, "{listed}");
        assert_eq!(listed["data"]["state"]["answer"], 42);
        let malformed = run(Some(json!("echo")));
        assert_eq!(malformed["ok"], false);
        // An invalid graph is reported as a graph error, not as a missing handler.
        let request = CString::new(
            json!({"handle":handle,"workflow_id":"registered-handlers","graph_handle":crate::ffi::workflow_graph::test_graph_handle(&json!({"entry":"nope","nodes":[]})),"initial_state":{},"registered_handlers":[]}).to_string(),
        )
        .unwrap();
        let response = unsafe {
            ish_ffi_workflow_graph_run(
                request.as_ptr(),
                Some(graph_step_callback),
                Some(graph_step_result_free),
                std::ptr::null_mut(),
            )
        };
        let text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        assert!(text.contains("entry node 'nope' does not exist"), "{text}");
        global_registry().persistence.remove(handle);
    }

    struct ScanCallbackState {
        ops: parking_lot::Mutex<Vec<String>>,
    }

    unsafe extern "C" fn scan_only_callback(
        request: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let state = &*(user_data as *const ScanCallbackState);
        let request: Value =
            serde_json::from_str(CStr::from_ptr(request).to_str().unwrap()).unwrap();
        let op = request["op"].as_str().unwrap_or_default().to_string();
        state.ops.lock().push(op.clone());
        if op != "scan" {
            *result = CString::new(r#"{"error":"only scan is supported"}"#)
                .unwrap()
                .into_raw();
            return 1;
        }
        *result = CString::new(
            json!([
                {"n": 3, "tag": "a", "meta": {"k": 1}},
                {"n": 1, "tag": "b", "meta": {"k": 1}},
                {"n": 2, "tag": "a", "meta": {"k": 2}},
                {"n": 4, "tag": "a", "meta": {"k": 1}},
            ])
            .to_string(),
        )
        .unwrap()
        .into_raw();
        0
    }

    unsafe extern "C" fn scan_result_free(result: *const c_char, _user_data: *mut c_void) {
        if !result.is_null() {
            drop(CString::from_raw(result as *mut c_char));
        }
    }

    unsafe extern "C" fn scan_close(_user_data: *mut c_void) {}

    #[test]
    fn scan_mode_connector_applies_filter_order_and_limit_in_rust() {
        let state = ScanCallbackState {
            ops: parking_lot::Mutex::new(Vec::new()),
        };
        let connector = |scan_mode| CStorageConnector {
            callback: scan_only_callback,
            release_result: scan_result_free,
            on_close: scan_close,
            user_data: &state as *const _ as usize,
            scan_mode,
        };
        let mut filters = std::collections::BTreeMap::new();
        filters.insert("tag".to_string(), json!("a"));
        filters.insert("meta".to_string(), json!({"k": 1}));
        let rows = connector(true)
            .query("records", &filters, Some("n"), true, Some(1))
            .unwrap();
        assert_eq!(rows, vec![json!({"n": 4, "tag": "a", "meta": {"k": 1}})]);
        assert_eq!(*state.ops.lock(), vec!["scan".to_string()]);
        // Legacy mode keeps asking the host to run the query.
        let error = connector(false)
            .query("records", &filters, Some("n"), true, Some(1))
            .unwrap_err();
        assert!(error.contains("only scan is supported"), "{error}");
        assert_eq!(state.ops.lock().last().map(String::as_str), Some("query"));
    }

    fn host_callback_spec() -> Value {
        serde_json::from_str(include_str!("../../schemas/host-callbacks.json"))
            .expect("host-callbacks.json is valid JSON")
    }

    #[test]
    fn host_callback_spec_schemas_are_valid_and_accept_real_payloads() {
        use crate::abi::{validate_catalog_json, validate_catalog_schema};
        let spec = host_callback_spec();
        let entries = spec["entry_points"].as_object().unwrap();
        for (name, entry) in entries {
            for contract in ["request_schema", "response_schema"] {
                let errors = validate_catalog_schema(&entry[contract]);
                assert!(errors.is_empty(), "{name}.{contract}: {errors:?}");
            }
        }
        let storage = &spec["callbacks"]["storage"]["request_schema"];
        assert!(validate_catalog_schema(storage).is_empty());
        for request in [
            json!({"op":"get","collection":"c","key":"k"}),
            json!({"op":"put","collection":"c","key":"k","record":{"revision":1}}),
            json!({"op":"put_if","collection":"c","key":"k","record":{},"expected_revision":null}),
            json!({"op":"query","collection":"c","filters":{},"order_by":null,"descending":false,"limit":null}),
            json!({"op":"scan","collection":"c"}),
            json!({"op":"delete","collection":"c","key":"k"}),
            json!({"op":"workflow_adapter","method":"get_step_result","arguments":{}}),
        ] {
            let errors = validate_catalog_json(&request, storage);
            assert!(errors.is_empty(), "{request}: {errors:?}");
        }
        assert!(
            !validate_catalog_json(&json!({"op":"truncate","collection":"c"}), storage).is_empty()
        );

        let graph_request = &entries["ish_ffi_workflow_graph_run"]["request_schema"];
        let graph = json!({
            "entry":"start",
            "nodes":[{"id":"start","handler":"noop"},{"id":"map","kind":"map_fan_out","handler":"item","items_path":"items","output_key":"mapped","max_concurrency":2}],
            "edges":{"start":["map"]},
            "conditional_edges":{"map":{"branches":[{"when":{"all":[{"op":"lt","path":"score","value":0.8},{"not":{"op":"exists","path":"done"}}]},"to":"start"}],"default":"END"}},
            "reducers":{"sum":"sum"},
            "max_steps":24
        });
        let request = json!({"handle":"h","workflow_id":"w","graph_handle":"workflow_graph_1","initial_state":{},"registered_handlers":["noop","item"]});
        let errors = validate_catalog_json(&request, graph_request);
        assert!(errors.is_empty(), "{errors:?}");
        // A graph is run by handle: a `graph` member and a missing handle are both refused.
        assert!(!validate_catalog_json(
            &json!({"handle":"h","workflow_id":"w","graph":graph,"initial_state":{}}),
            graph_request
        )
        .is_empty());
        // The graph the handle builds is the schema workflow.graph.build returns.
        let catalog: Value =
            serde_json::from_str(include_str!("../../schemas/operation-schemas.json")).unwrap();
        let graph_schema = &catalog["operations"]["workflow.graph.build"]["response_schema"];
        let definition = json!({"$ref": "#/$defs/WorkflowGraph", "$defs": graph_schema["$defs"]});
        assert!(validate_catalog_json(&graph, &definition).is_empty());
        // Closed conditions: unknown operators, mixed variants and stray members are rejected.
        for bad in [
            json!({"op":"like","path":"x","value":1}),
            json!({"op":"exists","path":"x","value":1}),
            json!({"all":[],"any":[]}),
            json!({"op":"eq"}),
        ] {
            let mut changed = graph.clone();
            changed["conditional_edges"]["map"]["branches"][0]["when"] = bad.clone();
            assert!(
                !validate_catalog_json(&changed, &definition).is_empty(),
                "accepted {bad}"
            );
        }
    }

    #[test]
    fn open_connector_rejects_a_non_boolean_scan_mode() {
        let options = CString::new(r#"{"scan_mode":"yes"}"#).unwrap();
        let opened = unsafe {
            ish_ffi_persistence_open_connector(
                options.as_ptr(),
                Some(scan_only_callback),
                Some(scan_result_free),
                Some(scan_close),
                std::ptr::null_mut(),
            )
        };
        let text = unsafe { CStr::from_ptr(opened) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(opened) };
        assert!(text.contains("scan_mode must be a boolean"), "{text}");
    }

    fn open_with(options: &str) -> Value {
        let options = CString::new(options).unwrap();
        let opened = unsafe {
            ish_ffi_persistence_open_connector(
                options.as_ptr(),
                Some(scan_only_callback),
                Some(scan_result_free),
                Some(scan_close),
                std::ptr::null_mut(),
            )
        };
        let text = unsafe { CStr::from_ptr(opened) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(opened) };
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn open_connector_checks_the_declared_methods() {
        let ok = open_with(r#"{"connector_methods":["get","put","put_if","delete","scan"]}"#);
        assert_eq!(ok["ok"], true, "{ok}");
        let handle = ok["data"]["handle"].as_str().unwrap().to_owned();
        assert!(global_registry().persistence.contains_key(&handle));
        global_registry().persistence.remove(&handle);
        let no_delete = open_with(r#"{"connector_methods":["get","put","put_if","scan"]}"#);
        assert_eq!(no_delete["code"], "invalid_argument", "{no_delete}");
        assert!(no_delete["error"]
            .as_str()
            .unwrap()
            .contains("must implement delete"));
        let no_read = open_with(r#"{"connector_methods":["get","put","put_if","delete"]}"#);
        assert!(no_read["error"]
            .as_str()
            .unwrap()
            .contains("query(collection"));
        // The facts the 0.1.5 request carried are not part of it any more: Rust derives them.
        let step_store =
            open_with(r#"{"workflow_adapter":true,"connector_methods":["get_step_result"]}"#);
        assert_eq!(step_store["code"], "invalid_argument", "{step_store}");
        assert!(step_store["error"]
            .as_str()
            .unwrap()
            .contains("WorkflowStepStore must implement claim_workflow_step"));
        let complete = open_with(
            r#"{"workflow_adapter":true,"connector_methods":["get_step_result","claim_workflow_step","save_step_result"]}"#,
        );
        assert_eq!(complete["ok"], true, "{complete}");
        global_registry()
            .workflow_stores
            .remove(complete["data"]["handle"].as_str().unwrap());
    }

    unsafe extern "C" fn null_answer_callback(
        _request: *const c_char,
        result: *mut *const c_char,
        _user_data: *mut c_void,
    ) -> i32 {
        *result = CString::new("null").unwrap().into_raw();
        0
    }

    #[test]
    fn a_null_scan_or_query_answer_is_an_empty_collection() {
        let connector = |scan_mode| CStorageConnector {
            callback: null_answer_callback,
            release_result: scan_result_free,
            on_close: scan_close,
            user_data: 0,
            scan_mode,
        };
        let filters = std::collections::BTreeMap::new();
        for scan_mode in [true, false] {
            let rows = connector(scan_mode).query("c", &filters, None, false, None);
            assert_eq!(rows, Ok(Vec::new()), "scan_mode {scan_mode}");
        }
    }

    #[test]
    fn c_workflow_callback_step_run_owns_retry_and_replay() {
        let handle = "wal_callback_step_ffi_test";
        global_registry().persistence.insert(
            handle.into(),
            SqliteWalLogger::from_connector(
                Arc::new(crate::persistence::InMemoryStorageConnector::new()),
                crate::persistence::WalMode::Memory,
                16,
                crate::persistence::OverflowPolicy::Reject,
            ),
        );
        let state = CallbackStepState(AtomicUsize::new(0));
        let invoke = || {
            let request = CString::new(
                json!({
                    "handle":handle,
                    "workflow_id":"callback-step-test",
                    "step_name":"charge",
                    "step_key":"charge-1",
                    "input":{"amount":5},
                    "retries":1,
                    "backoff_seconds":0.0
                })
                .to_string(),
            )
            .unwrap();
            let response = unsafe {
                ish_ffi_workflow_callback_step_run(
                    request.as_ptr(),
                    Some(retrying_step_callback),
                    Some(graph_step_result_free),
                    &state as *const _ as *mut c_void,
                    std::ptr::null(),
                )
            };
            let text = unsafe { CStr::from_ptr(response) }
                .to_string_lossy()
                .into_owned();
            unsafe { ish_ffi_free(response) };
            serde_json::from_str::<Value>(&text).unwrap()
        };

        let first = invoke();
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(first["data"]["status"], "completed");
        assert_eq!(first["data"]["output"]["answer"], 42);
        assert_eq!(state.0.load(Ordering::SeqCst), 2);

        let replay = invoke();
        assert_eq!(replay["ok"], true, "{replay}");
        assert_eq!(replay["data"]["output"]["answer"], 42);
        assert_eq!(
            state.0.load(Ordering::SeqCst),
            2,
            "replay must skip callback"
        );
        global_registry().persistence.remove(handle);
    }

    unsafe extern "C" fn failing_named_step_callback(
        _handler: *const c_char,
        _input: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let named = &*(user_data as *const AtomicU64);
        named.store(ish_ffi_callback_failure_id(), Ordering::SeqCst);
        *result = CString::new("ledger mismatch in charge")
            .unwrap()
            .into_raw();
        1
    }

    #[test]
    fn a_failed_classic_step_names_its_callback_id_in_the_envelope() {
        let handle = "wal_callback_step_failure_id_test";
        global_registry().persistence.insert(
            handle.into(),
            SqliteWalLogger::from_connector(
                Arc::new(crate::persistence::InMemoryStorageConnector::new()),
                crate::persistence::WalMode::Memory,
                16,
                crate::persistence::OverflowPolicy::Reject,
            ),
        );
        let named = AtomicU64::new(0);
        let request = CString::new(
            json!({"handle":handle,"workflow_id":"failure-id","step_name":"charge",
                   "step_key":"charge-1","input":{}})
            .to_string(),
        )
        .unwrap();
        let response = unsafe {
            ish_ffi_workflow_callback_step_run(
                request.as_ptr(),
                Some(failing_named_step_callback),
                Some(graph_step_result_free),
                &named as *const _ as *mut c_void,
                std::ptr::null(),
            )
        };
        let text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        global_registry().persistence.remove(handle);
        let envelope: Value = serde_json::from_str(&text).unwrap();
        let id = named.load(Ordering::SeqCst);
        assert_ne!(id, 0);
        assert_eq!(envelope["ok"], false, "{envelope}");
        assert_eq!(envelope["code"], "host_callback_failed", "{envelope}");
        assert_eq!(envelope["error"], "ledger mismatch in charge", "{envelope}");
        assert_eq!(envelope["details"]["callback_id"], id, "{envelope}");
        assert_eq!(envelope["details"]["callback_kind"], "step", "{envelope}");
        assert_eq!(envelope["details"]["callback_name"], "charge", "{envelope}");
    }

    /// Attempts of one step: (status, named, text) per attempt, and the ids the named ones took.
    struct ScriptedStep {
        attempts: Vec<(i32, bool, &'static str)>,
        calls: AtomicUsize,
        ids: parking_lot::Mutex<Vec<u64>>,
    }

    unsafe extern "C" fn scripted_step_callback(
        _handler: *const c_char,
        _input: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let state = &*(user_data as *const ScriptedStep);
        let call = state.calls.fetch_add(1, Ordering::SeqCst);
        let (status, named, text) = state.attempts[call];
        if named {
            state.ids.lock().push(ish_ffi_callback_failure_id());
        }
        *result = CString::new(text).unwrap().into_raw();
        status
    }

    /// Run one durable callback step (`retries` retries) on a fresh in-memory store; returns the
    /// envelope and the failed step's persisted error.
    fn run_scripted_step(state: &ScriptedStep, retries: usize) -> (Value, Option<String>) {
        let handle = format!("wal_scripted_step_{}", uuid::Uuid::new_v4().simple());
        let logger = SqliteWalLogger::from_connector(
            Arc::new(crate::persistence::InMemoryStorageConnector::new()),
            crate::persistence::WalMode::Memory,
            16,
            crate::persistence::OverflowPolicy::Reject,
        );
        global_registry()
            .persistence
            .insert(handle.clone(), logger.clone());
        let request = CString::new(
            json!({"handle":handle,"workflow_id":"scripted","step_name":"charge",
                   "step_key":"charge-1","input":{},"retries":retries,"backoff_seconds":0.0})
            .to_string(),
        )
        .unwrap();
        let response = unsafe {
            ish_ffi_workflow_callback_step_run(
                request.as_ptr(),
                Some(scripted_step_callback),
                Some(graph_step_result_free),
                state as *const _ as *mut c_void,
                std::ptr::null(),
            )
        };
        let text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        global_registry().persistence.remove(&handle);
        let stored = logger
            .get_step_result("scripted", "charge", Some("charge-1"))
            .unwrap()
            .and_then(|record| record.error);
        (serde_json::from_str(&text).unwrap(), stored)
    }

    #[test]
    fn a_retried_step_failure_is_not_named_even_when_the_final_error_has_its_text() {
        // Attempt 1 fails with a named callback; Rust retries; attempt 2 fails with the same text
        // but its host named no callback. The workflow's error is attempt 2's: nothing is named.
        let state = ScriptedStep {
            attempts: vec![(1, true, "ledger mismatch"), (1, false, "ledger mismatch")],
            calls: AtomicUsize::new(0),
            ids: parking_lot::Mutex::new(Vec::new()),
        };
        let (envelope, stored) = run_scripted_step(&state, 1);
        assert_eq!(state.ids.lock().len(), 1);
        assert_eq!(envelope["ok"], false, "{envelope}");
        assert_eq!(envelope["error"], "ledger mismatch", "{envelope}");
        assert_eq!(envelope["code"], "unclassified_error", "{envelope}");
        assert!(envelope["details"]["callback_id"].is_null(), "{envelope}");
        assert_eq!(stored.as_deref(), Some("ledger mismatch"));
    }

    #[test]
    fn the_attempt_that_ended_the_workflow_is_named_and_stored_without_its_marker() {
        let state = ScriptedStep {
            attempts: vec![(1, true, "first attempt"), (1, true, "second attempt")],
            calls: AtomicUsize::new(0),
            ids: parking_lot::Mutex::new(Vec::new()),
        };
        let (envelope, stored) = run_scripted_step(&state, 1);
        let ids = state.ids.lock().clone();
        assert_eq!(ids.len(), 2);
        assert_eq!(envelope["error"], "second attempt", "{envelope}");
        assert_eq!(envelope["code"], "host_callback_failed", "{envelope}");
        assert_eq!(envelope["details"]["callback_id"], ids[1], "{envelope}");
        // Data Rust keeps never carries the marker.
        assert_eq!(stored.as_deref(), Some("second attempt"));
    }

    #[test]
    fn c_workflow_callback_step_run_rejects_an_empty_step_key() {
        let state = CallbackStepState(AtomicUsize::new(0));
        for key in [json!(""), Value::Null] {
            let mut request =
                json!({"handle":"unused","workflow_id":"w","step_name":"s","input":{}});
            if !key.is_null() {
                request["step_key"] = key;
            }
            let request = CString::new(request.to_string()).unwrap();
            let response = unsafe {
                ish_ffi_workflow_callback_step_run(
                    request.as_ptr(),
                    Some(retrying_step_callback),
                    Some(graph_step_result_free),
                    &state as *const _ as *mut c_void,
                    std::ptr::null(),
                )
            };
            let text = unsafe { CStr::from_ptr(response) }
                .to_string_lossy()
                .into_owned();
            unsafe { ish_ffi_free(response) };
            let out: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                out,
                json!({"ok":false,"error":"step_key is required","code":"invalid_argument","details":{}})
            );
        }
        assert_eq!(state.0.load(Ordering::SeqCst), 0, "no step may run");
    }

    #[test]
    fn c_storage_connector_registers_persists_and_closes_once() {
        let state = StorageCallbackState {
            rows: parking_lot::Mutex::new(std::collections::HashMap::new()),
            releases: AtomicUsize::new(0),
            closes: AtomicUsize::new(0),
            callback_thread: parking_lot::Mutex::new(None),
            close_thread: parking_lot::Mutex::new(None),
            close_in_tokio: AtomicBool::new(false),
        };
        let options = CString::new(r#"{"mode":"memory","capacity":16}"#).unwrap();
        let opened = unsafe {
            ish_ffi_persistence_open_connector(
                options.as_ptr(),
                Some(storage_callback),
                Some(storage_result_free),
                Some(storage_close),
                &state as *const _ as *mut c_void,
            )
        };
        let opened_text = unsafe { CStr::from_ptr(opened) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(opened) };
        let envelope: Value = serde_json::from_str(&opened_text).unwrap();
        assert_eq!(envelope["ok"], true, "{opened_text}");
        let handle = envelope["data"]["handle"].as_str().unwrap();
        let request = CString::new(
            json!({"handle":handle,"trace_id":"connector-trace","agent_name":"agent","input_prompt":"hello","start_time":1.0}).to_string(),
        )
        .unwrap();
        let response =
            unsafe { ish_ffi_call(c"persistence.trace.start".as_ptr(), request.as_ptr()) };
        let response_text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        assert!(response_text.contains("\"ok\":true"), "{response_text}");
        assert_eq!(state.rows.lock().len(), 1);
        assert_ne!(
            *state.callback_thread.lock(),
            Some(std::thread::current().id()),
            "storage host callbacks must run off the Rust caller thread"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            global_registry().persistence.remove(handle);
            assert!(tokio::runtime::Handle::try_current().is_ok());
        });
        assert_eq!(state.closes.load(Ordering::SeqCst), 1);
        assert_ne!(
            *state.close_thread.lock(),
            Some(std::thread::current().id()),
            "storage close callbacks must run off the Rust caller thread"
        );
        assert!(
            !state.close_in_tokio.load(Ordering::SeqCst),
            "storage close callbacks must run outside Tokio runtime threads"
        );
        assert!(state.releases.load(Ordering::SeqCst) > 0);
    }

    struct JsonPolicyTestData;

    struct LifecycleTestData(parking_lot::Mutex<Vec<String>>);

    unsafe extern "C" fn lifecycle_callback(
        request: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        if request.is_null() || result.is_null() || user_data.is_null() {
            return -1;
        }
        let data = &*(user_data as *const LifecycleTestData);
        let request: Value = match CStr::from_ptr(request)
            .to_str()
            .ok()
            .and_then(|text| serde_json::from_str(text).ok())
        {
            Some(value) => value,
            None => return -1,
        };
        data.0
            .lock()
            .push(request["event"].as_str().unwrap_or_default().to_string());
        let mut context = request["context"].clone();
        context["metadata"]["ffi_test"] = json!(true);
        match CString::new(context.to_string()) {
            Ok(context) => {
                *result = context.into_raw();
                0
            }
            Err(_) => -1,
        }
    }

    unsafe extern "C" fn lifecycle_result_free(context: *const c_char, _user_data: *mut c_void) {
        if !context.is_null() {
            drop(CString::from_raw(context as *mut c_char));
        }
    }

    #[tokio::test]
    async fn c_lifecycle_callback_round_trips_mutable_context() {
        let data = LifecycleTestData(parking_lot::Mutex::new(Vec::new()));
        let observer = CJsonLifecycleObserver {
            callback: lifecycle_callback,
            release: lifecycle_result_free,
            user_data: &data as *const _ as usize,
            _keep: None,
        };
        let mut context = crate::interceptors::LifecycleContext::new(
            "trace-ffi",
            crate::interceptors::LifecycleEntity::Model,
            "model",
            Some(json!({"prompt": "hello"})),
        );
        observer
            .dispatch(
                crate::interceptors::LifecycleEvent::BeforeModel,
                &mut context,
                None,
            )
            .await
            .expect("C callback should return a valid context");

        assert_eq!(context.metadata["ffi_test"], true);
        assert_eq!(*data.0.lock(), vec!["before_model"]);
    }

    unsafe extern "C" fn json_decision_callback(
        request: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        if request.is_null() || result.is_null() || user_data.is_null() {
            return -1;
        }
        let request: Value = match CStr::from_ptr(request)
            .to_str()
            .ok()
            .and_then(|s| serde_json::from_str(s).ok())
        {
            Some(value) => value,
            None => return -1,
        };
        let decision = if request["action"] == "sanitize" {
            json!({"allowed": true, "sanitized_payload": "[redacted]"})
        } else {
            json!({"allowed": true})
        };
        let Ok(encoded) = CString::new(decision.to_string()) else {
            return -1;
        };
        *result = encoded.into_raw();
        0
    }

    unsafe extern "C" fn json_decision_release(result: *const c_char, user_data: *mut c_void) {
        if !result.is_null() && !user_data.is_null() {
            drop(CString::from_raw(result as *mut c_char));
        }
    }

    #[test]
    fn json_policy_callback_supports_authorization_and_sanitization_decisions() {
        let data = JsonPolicyTestData;
        let policy = DecisionAccessControl(CJsonDataPlaneAccessControl {
            callback: json_decision_callback,
            release: json_decision_release,
            user_data: &data as *const _ as usize,
            _keep: None,
        });
        assert!(policy.check_access("agent", "vault", "export", 4).unwrap());
        assert_eq!(
            policy
                .sanitize_payload("agent", "vault", "export", "secret")
                .unwrap(),
            Some("[redacted]".to_string())
        );
    }

    #[test]
    fn generic_provider_config_treats_null_gateway_options_as_absent() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut content_length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = value.trim().parse::<usize>().unwrap();
                        }
                    }
                }
                let mut request_body = vec![0; content_length];
                reader.read_exact(&mut request_body).unwrap();
                stream
                    .write_all(super::sse_fixtures::anthropic_reply("Done.", 1, 1).as_bytes())
                    .unwrap();
            }
        });

        for include_null_options in [true, false] {
            let mut model = json!({
                "provider": "anthropic",
                "name": "fixture",
                "base_url": format!("http://{address}"),
                "api_key": "test-key"
            });
            if include_null_options {
                model["extra_headers"] = Value::Null;
                model["extra_body"] = Value::Null;
            }
            let args = json!({
                "model_config": model,
                "instructions": "stable system",
                "user_prompt": "hello"
            });
            let result = run_agent(
                &args,
                global_registry(),
                None,
                None,
                None,
                None,
                None,
                None,
                HostRunExtras::default(),
            )
            .expect("null or absent gateway options must not invalidate the model config");
            assert_eq!(result["content"], "Done.");
        }
        server.join().unwrap();
    }

    #[cfg(not(feature = "wasm"))]
    #[test]
    fn wasm_operation_reports_disabled_feature_at_api_boundary() {
        let response: Value = serde_json::from_str(&ish_invoke_json("sandbox.wasm.execute", "{}"))
            .expect("JSON response");
        assert_eq!(response["ok"], false);
        assert!(response["error"]
            .as_str()
            .unwrap()
            .contains("enable the `wasm` feature"));
    }

    #[test]
    fn ffi_runtime_is_reused_across_calls() {
        let first = shared_ffi_runtime() as *const tokio::runtime::Runtime;
        let second = shared_ffi_runtime() as *const tokio::runtime::Runtime;
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn ffi_sync_entrypoints_reject_nested_runtime_calls() {
        let error = ensure_outside_tokio_runtime().expect_err("runtime context must be rejected");
        assert!(error.contains("call them from a blocking thread"));
    }

    #[test]
    fn generic_checkpoint_fingerprint_ignores_resume_controls_and_rotated_credentials() {
        let first = json!({
            "checkpoint_run_id": "run-1",
            "resume_checkpoint": false,
            "model": {"name": "fixture", "api_key": "old-secret"}
        });
        let resumed = json!({
            "checkpoint_run_id": "run-1",
            "resume_checkpoint": true,
            "model": {"name": "fixture", "api_key": "new-secret"}
        });
        assert_eq!(
            default_checkpoint_execution_fingerprint(&first),
            default_checkpoint_execution_fingerprint(&resumed)
        );
        let gateway_old = json!({
            "model": {"provider":"openai_chat", "model":"fixture", "extra_headers": {
                "Authorization":"Bearer old-secret", "x-tenant":"tenant-a", "x-custom-auth":"old-value"
            }}
        });
        let gateway_rotated = json!({
            "model": {"provider":"openai_chat", "model":"fixture", "extra_headers": {
                "Authorization":"Bearer new-secret", "x-tenant":"tenant-a", "x-custom-auth":"new-value"
            }}
        });
        assert_eq!(
            default_checkpoint_execution_fingerprint(&gateway_old),
            default_checkpoint_execution_fingerprint(&gateway_rotated)
        );
        let changed_request = json!({
            "checkpoint_run_id": "run-1",
            "resume_checkpoint": true,
            "model": {"name": "other-model", "api_key": "new-secret"}
        });
        assert_ne!(
            default_checkpoint_execution_fingerprint(&first),
            default_checkpoint_execution_fingerprint(&changed_request)
        );
    }

    #[test]
    fn normalized_checkpoint_parser_is_shared_and_preserves_resume_identity() {
        let first = json!({
            "checkpoint_run_id": "run-1",
            "resume_checkpoint": false,
            "model": {"name": "fixture", "api_key": "secret"}
        });
        let resumed = json!({
            "checkpoint_run_id": "run-1",
            "resume_checkpoint": true,
            "model": {"name": "fixture", "api_key": "rotated-secret"}
        });
        let created = runner_checkpoint_options(&first).unwrap().unwrap();
        let continuation = runner_checkpoint_options(&resumed).unwrap().unwrap();
        assert_eq!(created.run_id, continuation.run_id);
        assert!(!created.resume);
        assert!(continuation.resume);
        assert_eq!(
            created.execution_fingerprint,
            continuation.execution_fingerprint
        );
        assert!(runner_checkpoint_options(&json!({"resume_checkpoint": true})).is_err());
    }

    #[test]
    fn agent_trace_context_parser_is_shared_with_native_adapters() {
        let request = json!({
            "trace_context": {
                "traceparent": "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                "tracestate": "vendor=value"
            }
        });
        let context = parse_agent_trace_context(&request).unwrap().unwrap();
        assert_eq!(
            context.traceparent.trace_id,
            "4bf92f3577b34da6a3ce929d0e0e4736"
        );
        assert_eq!(context.traceparent.parent_id, "00f067aa0ba902b7");
        assert_eq!(context.tracestate.as_deref(), Some("vendor=value"));
        assert!(parse_agent_trace_context(&json!({"trace_context": {}})).is_err());
    }

    #[test]
    fn generic_abi_runner_checkpoint_controls_use_registered_persistence() {
        let handle = format!("runner_checkpoint_{}", Uuid::new_v4());
        global_registry()
            .persistence
            .insert(handle.clone(), SqliteWalLogger::in_memory().unwrap());
        let get_payload = json!({"handle": handle.clone(), "run_id": "not-created"}).to_string();
        let get: Value =
            serde_json::from_str(&ish_invoke_json("runner.checkpoint.get", &get_payload)).unwrap();
        assert_eq!(get["ok"], true);
        assert!(get["data"]["checkpoint"].is_null());
        let reconcile_payload = json!({
            "handle": handle,
            "run_id": "not-created",
            "expected_revision": 1,
            "sequence": 0,
            "state": {"checkpoint_version": 1}
        })
        .to_string();
        let reconcile: Value = serde_json::from_str(&ish_invoke_json(
            "runner.checkpoint.reconcile",
            &reconcile_payload,
        ))
        .unwrap();
        assert_eq!(reconcile["ok"], false);
        global_registry().persistence.remove(&handle);
    }

    use std::io::{Read, Write};
    use std::net::TcpListener;
    #[test]
    fn c_cancellation_token_contains_panicking_waker() {
        use std::future::Future;
        use std::task::{Context, Poll, Wake, Waker};

        struct PanickingWaker;
        impl Wake for PanickingWaker {
            fn wake(self: Arc<Self>) {
                panic!("test waker panic");
            }

            fn wake_by_ref(self: &Arc<Self>) {
                panic!("test waker panic");
            }
        }

        let token = Arc::new(IshCancellationToken {
            token: CancellationToken::new(),
            failure: Arc::new(ParkingMutex::new(None)),
        });
        let handle = token_handle(&token) as usize as *const IshCancellationToken;
        let mut cancelled = Box::pin(token.token.cancelled());
        let waker = Waker::from(Arc::new(PanickingWaker));
        let mut context = Context::from_waker(&waker);
        assert!(matches!(
            cancelled.as_mut().poll(&mut context),
            Poll::Pending
        ));

        // This crosses the public extern "C" entry point. The implementation
        // must contain the notification panic rather than unwind across FFI.
        let result = catch_unwind(AssertUnwindSafe(|| unsafe {
            ish_ffi_cancellation_token_cancel(handle)
        }));
        assert!(result.is_ok());
        assert!(token.token.is_cancelled());
    }

    #[test]
    fn generic_ffi_agent_run_hydrates_and_appends_native_session_history() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut byte = [0_u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                let headers = String::from_utf8_lossy(&request);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                let body_start = request.len();
                request.resize(body_start + content_length, 0);
                stream.read_exact(&mut request[body_start..]).unwrap();
                let body: Value = serde_json::from_slice(&request[body_start..]).unwrap();
                requests.push(body);

                stream
                    .write_all(super::sse_fixtures::chat_reply("fixture reply", 2, 1).as_bytes())
                    .unwrap();
            }
            requests
        });

        let registry = global_registry();
        let persistence_handle = format!("ffi_session_test_{}", Uuid::new_v4());
        registry.persistence.insert(
            persistence_handle.clone(),
            SqliteWalLogger::in_memory().unwrap(),
        );
        let session_id = format!("ffi-session-{}", Uuid::new_v4());
        let run = |prompt: &str, trace: &str| {
            let payload = json!({
                "name": "ffi-session-test",
                "model_config": {
                    "provider": "openai_chat",
                    "name": "fixture-model",
                    "base_url": format!("http://{address}/v1"),
                    "api_key": "fixture",
                    "retry_attempts": 0
                },
                "persistence_handle": persistence_handle,
                "session_id": session_id,
                "trace_id": trace,
                "user_prompt": prompt
            });
            let response: Value =
                serde_json::from_str(&ish_invoke_json("agent.run", &payload.to_string())).unwrap();
            assert_eq!(response["ok"], true, "{response}");
            response["data"].clone()
        };

        let first = run("first prompt", "ffi-session-trace-1");
        let second = run("second prompt", "ffi-session-trace-2");
        let requests = server.join().unwrap();
        assert_eq!(first["content"], "fixture reply");
        assert_eq!(second["content"], "fixture reply");
        let second_messages = requests[1]["messages"].as_array().unwrap();
        assert!(second_messages
            .iter()
            .any(|message| { message["role"] == "user" && message["content"] == "first prompt" }));
        assert!(second_messages.iter().any(|message| {
            message["role"] == "assistant" && message["content"] == "fixture reply"
        }));
        assert!(second_messages
            .iter()
            .any(|message| { message["role"] == "user" && message["content"] == "second prompt" }));

        registry.persistence.remove(&persistence_handle);
    }

    #[test]
    fn cost_configuration_rejects_invalid_agent_model_and_cascade_rates() {
        for invalid in [
            json!({"prompt_cost_per_million_tokens": -1}),
            json!({"max_cost_usd": -0.01}),
            json!({"model": {"completion_cost_per_million_tokens": "unknown"}}),
            json!({"model": {"providers": [{"prompt_cost_per_million_tokens": -2}]}}),
            json!({"cost_rate_provenance": {"source": "", "revision": "r1", "expires_at_unix": 4102444800.0}}),
            json!({"model": {"providers": [{"cost_rate_provenance": {"source": "card", "revision": "", "expires_at_unix": 4102444800.0}}]}}),
        ] {
            let error = validate_cost_configuration(&invalid).unwrap_err();
            assert!(error.starts_with("CostConfigurationError:"), "{error}");
        }
        assert!(validate_cost_configuration(&json!({
            "prompt_cost_per_million_tokens": 0.0,
            "completion_cost_per_million_tokens": 12.5,
            "max_cost_usd": 0.25,
            "model": {"providers": [{"prompt_cost_per_million_tokens": 1.0}]}
        }))
        .is_ok());
        assert!(validate_cost_configuration(&json!({
            "prompt_cost_per_million_tokens": null,
            "completion_cost_per_million_tokens": null,
            "max_cost_usd": null,
            "model": {"prompt_cost_per_million_tokens": null}
        }))
        .is_ok());
    }

    struct CallbackData {
        policy_requests: ParkingMutex<Vec<String>>,
        stream_events: ParkingMutex<Vec<String>>,
    }

    unsafe extern "C" fn allow_and_record(request: *const c_char, user_data: *mut c_void) -> i32 {
        if request.is_null() || user_data.is_null() {
            return -1;
        }
        let data = &*(user_data as *const CallbackData);
        let request = CStr::from_ptr(request).to_string_lossy().into_owned();
        data.policy_requests.lock().push(request);
        1
    }

    unsafe extern "C" fn record_stream_event(event: *const c_char, user_data: *mut c_void) {
        if event.is_null() || user_data.is_null() {
            return;
        }
        let data = &*(user_data as *const CallbackData);
        let event = CStr::from_ptr(event).to_string_lossy().into_owned();
        data.stream_events.lock().push(event);
    }

    #[test]
    fn c_policy_callback_authorizes_before_native_handle_resolution() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local fixture");
        let address = listener.local_addr().unwrap();
        let request_count = Arc::new(AtomicUsize::new(0));
        let server_count = request_count.clone();
        let server = std::thread::spawn(move || {
            for request_index in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept model request");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 2048];
                let header_end = loop {
                    let read = stream.read(&mut buffer).expect("read model request");
                    assert!(read > 0, "model request closed before headers");
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while request.len() < header_end + content_length {
                    let read = stream.read(&mut buffer).expect("read request body");
                    assert!(read > 0, "model request closed before body");
                    request.extend_from_slice(&buffer[..read]);
                }
                server_count.fetch_add(1, Ordering::SeqCst);
                let stream_chunk = if request_index == 0 {
                    json!({
                        "choices": [{
                            "index": 0,
                            "delta": {"tool_calls": [{
                                "index": 0,
                                "id": "call_1",
                                "type": "function",
                                "function": {
                                    "name": "hash_data",
                                    "arguments": "{\"text\":\"$SOURCE_DATA:restricted\"}"
                                }
                            }]}
                        }]
                    })
                } else {
                    json!({"choices": [{"index": 0, "delta": {"content": "complete"}}]})
                };
                let body = format!("data: {}\n\ndata: [DONE]\n\n", stream_chunk);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .expect("write model response");
            }
        });

        let callback_data = CallbackData {
            policy_requests: ParkingMutex::new(Vec::new()),
            stream_events: ParkingMutex::new(Vec::new()),
        };
        let payload = json!({
            "name": "c_binding_agent",
            "instructions": "Use the tool.",
            "user_prompt": "Hash restricted data.",
            "model_config": {
                "provider": "openai_chat",
                "name": "fixture",
                "base_url": format!("http://{address}/v1"),
                "api_key": "fixture"
            },
            "tools": [{
                "name": "hash_data",
                "operation": "crypto.sha256",
                "parameters": {"type": "object", "properties": {"text": {"type": "string"}}}
            }],
            "inherited_source_data": {"restricted": "sensitive"}
        })
        .to_string();
        let payload = CString::new(payload).unwrap();
        let response = unsafe {
            ish_ffi_agent_stream_with_policy(
                payload.as_ptr(),
                Some(record_stream_event),
                Some(allow_and_record),
                &callback_data as *const _ as *mut c_void,
            )
        };
        let response_text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        server.join().expect("model fixture thread");

        assert!(response_text.contains("\"ok\":true"), "{response_text}");
        assert!(
            response_text.contains("\"content\":\"complete\""),
            "{response_text}"
        );
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        let recorded = callback_data.policy_requests.lock();
        assert_eq!(recorded.len(), 1);
        let request: Value = serde_json::from_str(&recorded[0]).unwrap();
        assert_eq!(request["calling_agent"], "c_binding_agent");
        assert_eq!(request["source_tool"], "restricted");
        assert_eq!(request["target_tool"], "hash_data");
        let events = callback_data.stream_events.lock();
        assert!(events
            .iter()
            .any(|event| event.contains("\"event_type\":\"token\"")));
        assert!(events
            .iter()
            .any(|event| event.contains("\"event_type\":\"tool_start\"")));
        assert!(events
            .iter()
            .any(|event| event.contains("\"event_type\":\"tool_end\"")));
        assert!(events
            .iter()
            .any(|event| event.contains("\"event_type\":\"done\"")));
    }
}

#[cfg(test)]
mod c_host_handler_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// What the host does for each handler call: records names and answers by name.
    struct HostState {
        calls: parking_lot::Mutex<Vec<(String, String)>>,
        releases: AtomicUsize,
    }

    impl HostState {
        fn new() -> Self {
            Self {
                calls: parking_lot::Mutex::new(Vec::new()),
                releases: AtomicUsize::new(0),
            }
        }
        fn names(&self) -> Vec<String> {
            self.calls
                .lock()
                .iter()
                .map(|(name, _)| name.clone())
                .collect()
        }
    }

    unsafe extern "C" fn host_callback(
        name: *const c_char,
        args: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let state = &*(user_data as *const HostState);
        let name = CStr::from_ptr(name).to_str().unwrap().to_owned();
        let args = CStr::from_ptr(args).to_str().unwrap().to_owned();
        state.calls.lock().push((name.clone(), args));
        let (status, text) = match name.as_str() {
            "tool:echo" => (0, r#"{"echoed":true}"#),
            "tool:fails" => (1, "tool exploded"),
            "tool:garbage" => (0, "not json"),
            "tool:nan" | "nan" => (0, r#"{"x":NaN}"#),
            "tool:silent" => return 1,
            "quotes" => (1, "upstream answered ISH_INVALID_ARGUMENT: bad card"),
            "bob" => (0, r#"{"handled":"bob"}"#),
            "__ish_status_lookup" => (0, "null"),
            _ => (0, r#"{"executed":true}"#),
        };
        *result = CString::new(text).unwrap().into_raw();
        status
    }

    unsafe extern "C" fn host_release(result: *const c_char, user_data: *mut c_void) {
        let state = &*(user_data as *const HostState);
        state.releases.fetch_add(1, Ordering::SeqCst);
        drop(CString::from_raw(result as *mut c_char));
    }

    fn call_with(
        request: &Value,
        state: &HostState,
        token: *const IshCancellationToken,
        callbacks: bool,
    ) -> Value {
        let request = CString::new(request.to_string()).unwrap();
        let response = unsafe {
            ish_ffi_call_with_handlers(
                request.as_ptr(),
                callbacks.then_some(host_callback as IshToolCallCallback),
                callbacks.then_some(host_release as IshToolResultFreeCallback),
                state as *const HostState as *mut c_void,
                token,
            )
        };
        let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
        unsafe { ish_ffi_free(response) };
        serde_json::from_str(&text).unwrap()
    }

    fn call(request: &Value, state: &HostState) -> Value {
        call_with(request, state, std::ptr::null(), true)
    }

    fn invoke(op: &str, payload: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
    }

    fn mcp_call_request() -> Value {
        let created: Value =
            serde_json::from_str(&ish_invoke_json("mcp.server.create", "{}")).unwrap();
        let handle = created["data"]["handle"].as_str().unwrap().to_owned();
        for name in ["echo", "fails", "garbage", "silent"] {
            let out = ish_invoke_json(
                "mcp.server.register",
                &json!({"handle": handle, "kind": "tool", "descriptor": {"name": name}, "has_handler": true})
                    .to_string(),
            );
            assert!(out.contains("\"ok\":true"), "{out}");
        }
        json!({"operation": "mcp.server.handle", "payload": {
            "request": {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","arguments":{}}},
            "handle": handle,
        }})
    }

    #[test]
    fn abi_version_is_7_0() {
        assert_eq!(ish_ffi_abi_version(), 0x0007_0000);
        // The standalone ish-server binary reports the same version without linking ish-core.
        assert_eq!(ish_ffi_abi_version(), ish_data_plane::abi::C_ABI_VERSION);
    }

    #[test]
    fn rust_decides_abi_compatibility() {
        let answer = |major, minor| unsafe {
            let raw = ish_ffi_abi_check(major, minor);
            let value: serde_json::Value =
                serde_json::from_str(CStr::from_ptr(raw).to_str().unwrap()).unwrap();
            ish_ffi_free(raw);
            value
        };
        assert_eq!(
            answer(7, 0),
            json!({"ok": true, "data": {"major": 7, "minor": 0}})
        );
        let wrong_major = answer(99, 0);
        assert_eq!(wrong_major["ok"], false);
        assert_eq!(wrong_major["code"], "library_abi_mismatch");
        assert_eq!(
            wrong_major["error"],
            "unsupported ISH ABI version 0x00070000; this SDK needs major 99, minor >= 0"
        );
        assert_eq!(
            wrong_major["details"],
            json!({"found": "0x00070000", "major": 99, "minor": 0})
        );
        assert_eq!(answer(7, 1)["code"], "library_abi_mismatch");
        // This ABI is not the one before it.
        assert_eq!(answer(6, 0)["code"], "library_abi_mismatch");
    }

    #[test]
    fn handler_call_runs_mcp_tool_through_the_c_callback_and_releases_results() {
        let state = HostState::new();
        let out = call(&mcp_call_request(), &state);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(state.names(), ["tool:echo"]);
        assert_eq!(state.releases.load(Ordering::SeqCst), 1);
        let text = out["data"]["response"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("echoed"), "{out}");
        let args: Value = serde_json::from_str(&state.calls.lock()[0].1).unwrap();
        // The tool handler receives the tool arguments (empty here), not Rust's callback action.
        assert_eq!(args, json!({}));
    }

    #[test]
    fn handler_errors_invalid_json_and_missing_results_follow_the_callback_convention() {
        let state = HostState::new();
        for (tool, expected) in [
            ("fails", "Error executing tool: tool exploded"),
            ("garbage", "returned invalid JSON"),
            ("silent", "returned no result"),
        ] {
            let mut request = mcp_call_request();
            request["payload"]["request"]["params"]["name"] = json!(tool);
            let out = call(&request, &state);
            assert_eq!(out["ok"], true, "{out}");
            assert_eq!(out["data"]["response"]["result"]["isError"], true, "{out}");
            let text = out["data"]["response"]["result"]["content"][0]["text"]
                .as_str()
                .unwrap();
            assert!(text.contains(expected), "{tool}: {out}");
        }
    }

    #[test]
    fn handler_call_serves_a2a_through_the_c_callback() {
        let state = HostState::new();
        let log = invoke("a2a.create", json!({}))["data"]["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        invoke(
            "a2a.endpoint.register",
            json!({"handle": log, "name": "bob"}),
        );
        let sent = call(
            &json!({"operation": "a2a.message.send", "payload": {
                "handle": log, "message": {"sender":"ann","recipient":"bob","action":"query","payload":1,"message_id":"m1","correlation_id":null,"timestamp":1.0}, "registered_handlers": ["bob"]}}),
            &state,
        );
        assert_eq!(
            sent["data"],
            json!({"status": "dispatched", "result": {"handled": "bob"}})
        );

        assert_eq!(state.names(), ["bob"]);
    }

    #[test]
    fn handler_call_rejects_bad_requests_and_cancelled_tokens() {
        let state = HostState::new();
        let cases = [
            (json!({"payload": {}}), "operation is required"),
            (
                json!({"operation": "context.get", "payload": {}}),
                "does not take host handlers",
            ),
            (
                json!({"operation": "a2a.message.send", "payload": 3}),
                "payload must be an object",
            ),
        ];
        for (request, expected) in cases {
            let out = call(&request, &state);
            assert_eq!(out["ok"], false);
            assert!(out["error"].as_str().unwrap().contains(expected), "{out}");
        }
        let out = call_with(&mcp_call_request(), &state, std::ptr::null(), false);
        assert!(
            out["error"]
                .as_str()
                .unwrap()
                .contains("callback is required"),
            "{out}"
        );

        let null_request = unsafe {
            ish_ffi_call_with_handlers(
                std::ptr::null(),
                Some(host_callback),
                Some(host_release),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        let text = unsafe { CStr::from_ptr(null_request).to_string_lossy().into_owned() };
        unsafe { ish_ffi_free(null_request) };
        assert!(text.contains("request_json is required"));

        let token = ish_ffi_cancellation_token_new();
        unsafe { ish_ffi_cancellation_token_cancel(token) };
        let cancelled = call_with(&mcp_call_request(), &state, token, true);
        unsafe { ish_ffi_cancellation_token_free(token) };
        assert_eq!(
            cancelled,
            json!({"ok": false, "error": "operation cancelled", "code": "stream_cancelled", "details": {}})
        );
        assert!(state.names().is_empty());
    }

    fn side_effect_request(handle: &str, id: &str, tier: &str, registered: Option<Value>) -> Value {
        let mut request = json!({
            "handle": handle, "intent_id": id, "step_id": "s", "idempotency_key": format!("{id}-k"),
            "tool_name": "charge", "capability_tier": tier, "arguments": {"amount": 1}});
        if let Some(registered) = registered {
            request["registered_handlers"] = registered;
        }
        request
    }

    fn run_side_effect(request: &Value, state: &HostState) -> Value {
        let request = CString::new(request.to_string()).unwrap();
        let response = unsafe {
            ish_ffi_transactional_side_effect_run(
                request.as_ptr(),
                Some(host_callback),
                Some(host_release),
                state as *const HostState as *mut c_void,
            )
        };
        let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
        unsafe { ish_ffi_free(response) };
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn non_finite_snapshot_payload_and_side_effect_results_are_invalid_arguments() {
        let handle = invoke("persistence.create", json!({"mode": "memory"}))["data"]["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        let saved = invoke(
            "persistence.snapshot.save",
            json!({"handle": handle, "snapshot_id": "s", "payload_text": "{\"x\": NaN}"}),
        );
        assert_eq!(saved["ok"], false, "{saved}");
        assert_eq!(saved["code"], "invalid_argument", "{saved}");
        let state = HostState::new();
        let mut request = side_effect_request(&handle, "nan", "neither", None);
        request["tool_name"] = json!("nan");
        let outcome = run_side_effect(&request, &state);
        assert_eq!(outcome["ok"], false, "{outcome}");
        assert_eq!(outcome["code"], "invalid_argument", "{outcome}");
    }

    /// Only a result Rust refused is invalid_argument: the callback's own failure keeps its text and its kind, also when
    /// that text quotes the mark of a refusal.
    #[test]
    fn a_side_effect_failure_that_quotes_the_refusal_mark_stays_a_callback_failure() {
        let handle = invoke("persistence.create", json!({"mode": "memory"}))["data"]["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        let state = HostState::new();
        let mut request = side_effect_request(&handle, "quotes", "neither", None);
        request["tool_name"] = json!("quotes");
        let outcome = run_side_effect(&request, &state);
        assert_eq!(outcome["ok"], false, "{outcome}");
        assert_ne!(outcome["code"], "invalid_argument", "{outcome}");
        assert!(
            outcome["error"]
                .as_str()
                .unwrap()
                .contains("upstream answered ISH_INVALID_ARGUMENT: bad card"),
            "{outcome}"
        );
    }

    #[test]
    fn json_text_fields_are_stored_and_returned_verbatim() {
        let handle = invoke("persistence.create", json!({"mode": "memory"}))["data"]["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        let saved = invoke(
            "persistence.snapshot.save",
            json!({"handle": handle, "snapshot_id": "s", "payload_text": "{bad"}),
        );
        assert_eq!(saved["ok"], true, "{saved}");
        let got = invoke(
            "persistence.snapshot.get",
            json!({"handle": handle, "snapshot_id": "s"}),
        );
        assert_eq!(got["data"]["payload_text"], "{bad");
        assert_eq!(got["data"]["payload"], Value::Null);
        invoke(
            "persistence.session.save_message",
            json!({"handle": handle, "session_id": "x", "tool_calls_text": "[{\"a\": 1}]"}),
        );
        let messages = invoke(
            "persistence.session.get_messages",
            json!({"handle": handle, "session_id": "x"}),
        );
        assert_eq!(
            messages["data"]["messages"][0]["tool_calls_text"],
            "[{\"a\": 1}]"
        );
        assert_eq!(
            messages["data"]["messages"][0]["tool_calls"],
            json!([{"a": 1}])
        );
        let wrong = invoke(
            "persistence.span.log",
            json!({"handle": handle, "span_id": "p", "trace_id": "t", "name": "n", "output_text": {"a": 1}}),
        );
        assert_eq!(wrong["code"], "invalid_type");
        let both = invoke(
            "persistence.snapshot.save",
            json!({"handle": handle, "snapshot_id": "s", "payload": 1, "payload_text": "1"}),
        );
        assert_eq!(both["code"], "invalid_argument");
    }

    /// Every host is handed the same arguments: an object as it is, `{}` for none, and nothing else.
    #[test]
    fn a_function_of_arguments_is_handed_an_object_or_not_called() {
        let handle = invoke("persistence.create", json!({"mode": "memory"}))["data"]["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        for (index, (given, handed)) in [
            (Value::Null, Some(json!({}))),
            (json!(" "), Some(json!({}))),
            (json!({"amount": 1}), Some(json!({"amount": 1}))),
            (json!([1, 2]), None),
            (json!("x"), None),
        ]
        .into_iter()
        .enumerate()
        {
            let state = HostState::new();
            let mut effect =
                side_effect_request(&handle, &format!("args-{index}"), "neither", None);
            effect["arguments"] = given.clone();
            let step = CString::new(
                json!({"handle": handle, "workflow_id": "args", "step_name": "fetch",
                       "step_key": format!("k{index}"), "input": given})
                .to_string(),
            )
            .unwrap();
            let response = unsafe {
                ish_ffi_workflow_callback_step_run(
                    step.as_ptr(),
                    Some(host_callback),
                    Some(host_release),
                    &state as *const HostState as *mut c_void,
                    std::ptr::null(),
                )
            };
            let stepped = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
            unsafe { ish_ffi_free(response) };
            let outcomes = [run_side_effect(&effect, &state).to_string(), stepped];
            let calls: Vec<Value> = state
                .calls
                .lock()
                .iter()
                .map(|(_, args)| serde_json::from_str(args).unwrap())
                .collect();
            match handed {
                Some(object) => assert_eq!(calls, [object.clone(), object], "{given}"),
                None => {
                    assert!(calls.is_empty(), "{given}: {calls:?}");
                    for outcome in outcomes {
                        assert!(
                            outcome.contains("tool arguments must be a JSON object"),
                            "{given}: {outcome}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn side_effect_registered_handlers_are_enforced_by_rust() {
        let state = HostState::new();
        let handle = invoke("persistence.create", json!({"mode": "memory"}))["data"]["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        let missing = run_side_effect(
            &side_effect_request(&handle, "a", "stable_idempotency", Some(json!(["other"]))),
            &state,
        );
        assert_eq!(missing["ok"], false);
        assert_eq!(missing["error"], "no callback registered for tool 'charge'");
        assert!(state.names().is_empty());

        let bad = run_side_effect(
            &side_effect_request(&handle, "b", "stable_idempotency", Some(json!("charge"))),
            &state,
        );
        assert!(bad["error"].as_str().unwrap().contains("array of strings"));

        let listed = run_side_effect(
            &side_effect_request(&handle, "c", "stable_idempotency", Some(json!(["charge"]))),
            &state,
        );
        assert_eq!(listed["data"], json!({"executed": true}), "{listed}");

        // A committed StatusLookup intent needs the lookup. Without it in registered_handlers,
        // Rust refuses instead of calling the host.
        let logger = global_registry().persistence.get(&handle).unwrap().clone();
        let intent = crate::SideEffectIntent::pending(
            "d",
            "s",
            "d-k",
            "charge",
            r#"{"amount":1}"#,
            crate::CapabilityTier::StatusLookup,
        );
        logger.persist_intent(&intent).unwrap();
        logger
            .update_intent_status("d", crate::SideEffectStatus::CommittedIntent, None, None)
            .unwrap();
        let before = state.names().len();
        let no_lookup = run_side_effect(
            &side_effect_request(&handle, "d", "status_lookup", Some(json!(["charge"]))),
            &state,
        );
        assert_eq!(no_lookup["ok"], false, "{no_lookup}");
        let error = no_lookup["error"].as_str().unwrap();
        assert!(
            error.contains("Status lookup required but not provided")
                || error.contains("Manual reconciliation"),
            "{no_lookup}"
        );
        assert_eq!(state.names().len(), before, "the host must not be called");
    }
}

#[cfg(test)]
mod c_fleet_and_server_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Host state of one fleet: the cancelled job ids and how often the close callback ran.
    struct FleetHost {
        cancelled: parking_lot::Mutex<Vec<String>>,
        started: parking_lot::Mutex<Vec<String>>,
        closed: AtomicUsize,
        releases: AtomicUsize,
    }

    impl FleetHost {
        fn new() -> Box<Self> {
            Box::new(Self {
                cancelled: parking_lot::Mutex::new(Vec::new()),
                started: parking_lot::Mutex::new(Vec::new()),
                closed: AtomicUsize::new(0),
                releases: AtomicUsize::new(0),
            })
        }
        fn user_data(&self) -> *mut c_void {
            self as *const Self as *mut c_void
        }
        /// Wait until the "slow" handler of the job was called.
        fn wait_started(&self, job: &str) {
            for _ in 0..2000 {
                if self.started.lock().iter().any(|id| id == job) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("the handler of {job} never started");
        }
    }

    unsafe extern "C" fn subagent(
        name: *const c_char,
        args: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let host = &*(user_data as *const FleetHost);
        let name = CStr::from_ptr(name).to_str().unwrap();
        let args: Value = serde_json::from_str(CStr::from_ptr(args).to_str().unwrap()).unwrap();
        let job = args["job_id"].as_str().unwrap_or("").to_owned();
        let (status, text) = match name {
            "__ish_cancel" => {
                host.cancelled.lock().push(job);
                (0, "null".to_string())
            }
            "worker" => (
                0,
                json!(format!("did {}", args["prompt"].as_str().unwrap())).to_string(),
            ),
            "broken" => (1, "worker exploded".to_string()),
            "slow" => {
                host.started.lock().push(job.clone());
                for _ in 0..2000 {
                    if host.cancelled.lock().contains(&job) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                (1, "context canceled".to_string())
            }
            other => (1, format!("unexpected {other}")),
        };
        *result = CString::new(text).unwrap().into_raw();
        status
    }

    unsafe extern "C" fn release(result: *const c_char, user_data: *mut c_void) {
        let host = &*(user_data as *const FleetHost);
        host.releases.fetch_add(1, Ordering::SeqCst);
        drop(CString::from_raw(result as *mut c_char));
    }

    unsafe extern "C" fn on_close(user_data: *mut c_void) {
        let host = &*(user_data as *const FleetHost);
        host.closed.fetch_add(1, Ordering::SeqCst);
    }

    fn open(options: Option<&str>, host: &FleetHost) -> Value {
        let options = options.map(|text| CString::new(text).unwrap());
        let response = unsafe {
            ish_ffi_async_jobs_open_fleet(
                options
                    .as_ref()
                    .map_or(std::ptr::null(), |text| text.as_ptr()),
                Some(subagent),
                Some(release),
                Some(on_close),
                host.user_data(),
            )
        };
        let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
        unsafe { ish_ffi_free(response) };
        serde_json::from_str(&text).unwrap()
    }

    fn invoke(op: &str, payload: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
    }

    fn wait_idle(handle: &str) {
        let drained = invoke(
            "async_fleet.drain",
            json!({"handle": handle, "timeout_seconds": 10}),
        );
        assert_eq!(drained["data"]["idle"], true, "{drained}");
    }

    #[test]
    fn the_c_entry_point_runs_jobs_through_the_callback_and_closes_once() {
        let host = FleetHost::new();
        let opened = open(Some(r#"{"subagents":["worker","broken","slow"]}"#), &host);
        assert_eq!(opened["ok"], true, "{opened}");
        let handle = opened["data"]["handle"].as_str().unwrap().to_owned();
        let store = opened["data"]["store_handle"].as_str().unwrap().to_owned();

        let launch = |name: &str| {
            let out = invoke(
                "async_fleet.launch",
                json!({"handle": handle, "subagent_name": name, "prompt": "build"}),
            );
            out["data"]["job"]["job_id"].as_str().unwrap().to_owned()
        };
        let ok_id = launch("worker");
        let bad_id = launch("broken");
        let slow_id = launch("slow");
        host.wait_started(&slow_id);
        let cancelled = invoke(
            "async_fleet.cancel",
            json!({"handle": handle, "job_id": slow_id}),
        );
        assert_eq!(cancelled["data"]["cancel_callback"], true, "{cancelled}");
        wait_idle(&handle);

        let get = |id: &str| {
            invoke("async_fleet.get", json!({"handle": handle, "job_id": id}))["data"]["job"]
                .clone()
        };
        assert_eq!(get(&ok_id)["status"], "completed");
        assert_eq!(get(&ok_id)["result"], "did build");
        assert_eq!(get(&bad_id)["status"], "failed");
        assert_eq!(get(&bad_id)["error"], "worker exploded");
        assert_eq!(get(&slow_id)["status"], "cancelled");
        assert_eq!(*host.cancelled.lock(), std::slice::from_ref(&slow_id));
        // The job store is an ordinary async_jobs handle while the fleet is open.
        let listed = invoke("async_jobs.list", json!({"handle": store}));
        assert_eq!(
            listed["data"]["jobs"].as_array().unwrap().len(),
            3,
            "{listed}"
        );
        assert!(host.releases.load(Ordering::SeqCst) >= 3);

        assert_eq!(host.closed.load(Ordering::SeqCst), 0);
        let closed = invoke("handle.close", json!({"handle": handle}));
        assert_eq!(closed["ok"], true, "{closed}");
        assert_eq!(host.closed.load(Ordering::SeqCst), 1);
        assert_eq!(
            invoke("async_fleet.list", json!({"handle": handle}))["ok"],
            false
        );
        assert_eq!(
            invoke("async_jobs.list", json!({"handle": store}))["ok"],
            false
        );
    }

    #[test]
    fn closing_a_fleet_cancels_running_jobs_and_waits_for_their_threads() {
        let host = FleetHost::new();
        let opened = open(Some(r#"{"subagents":["slow"]}"#), &host);
        let handle = opened["data"]["handle"].as_str().unwrap().to_owned();
        let launched = invoke(
            "async_fleet.launch",
            json!({"handle": handle, "subagent_name": "slow", "prompt": "x"}),
        );
        let id = launched["data"]["job"]["job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let store = opened["data"]["store_handle"].as_str().unwrap().to_owned();
        let job_store = global_registry().async_jobs.get(&store).unwrap().clone();
        host.wait_started(&id);
        let closed = invoke("async_fleet.close", json!({"handle": handle}));
        assert_eq!(closed["data"], json!({"closed": true, "cancelled": 1}));
        // close returned only after the handler's thread finished.
        assert_eq!(*host.cancelled.lock(), std::slice::from_ref(&id));
        assert_eq!(host.closed.load(Ordering::SeqCst), 1);
        assert_eq!(job_store.get(&id).unwrap().unwrap()["status"], "cancelled");
    }

    #[test]
    fn tool_definitions_are_agent_run_operation_tools() {
        let host = FleetHost::new();
        let opened = open(Some(r#"{"subagents":["worker"]}"#), &host);
        let handle = opened["data"]["handle"].as_str().unwrap().to_owned();
        let defs = invoke("async_fleet.tool_definitions", json!({"handle": handle}));
        let tools = defs["data"]["tools"].as_array().unwrap().clone();
        assert_eq!(tools.len(), 6);
        // The agent loop runs a descriptor as its operation with the model's arguments at top level.
        let launch = tools
            .iter()
            .find(|tool| tool["name"] == "launch_subagent")
            .unwrap();
        let mut payload = json!({"subagent_name": "worker", "prompt": "from the model"});
        for (key, value) in launch["base_payload"].as_object().unwrap() {
            payload[key] = value.clone();
        }
        let ran = invoke(launch["operation"].as_str().unwrap(), payload);
        assert_eq!(ran["ok"], true, "{ran}");
        assert!(ran["data"][launch["result_text_field"].as_str().unwrap()]
            .as_str()
            .unwrap()
            .contains("worker"));
        wait_idle(&handle);
        invoke("handle.close", json!({"handle": handle}));
        assert_eq!(host.closed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_bad_open_retains_nothing_and_never_calls_on_close() {
        let host = FleetHost::new();
        for options in [
            "not json",
            "[]",
            r#"{"subagents":[""]}"#,
            r#"{"subagents":"worker"}"#,
            r#"{"db_path": 7}"#,
        ] {
            let out = open(Some(options), &host);
            assert_eq!(out["ok"], false, "{options}: {out}");
        }
        let missing_callbacks = [
            (
                None,
                Some(release as IshToolResultFreeCallback),
                Some(on_close as IshStorageCloseCallback),
            ),
            (
                Some(subagent as IshToolCallCallback),
                None,
                Some(on_close as IshStorageCloseCallback),
            ),
            (
                Some(subagent as IshToolCallCallback),
                Some(release as IshToolResultFreeCallback),
                None,
            ),
        ];
        for (callback, release, close) in missing_callbacks {
            let response = unsafe {
                ish_ffi_async_jobs_open_fleet(
                    std::ptr::null(),
                    callback,
                    release,
                    close,
                    host.user_data(),
                )
            };
            let text = unsafe { CStr::from_ptr(response).to_string_lossy().into_owned() };
            unsafe { ish_ffi_free(response) };
            assert!(text.contains("is required"), "{text}");
        }
        assert_eq!(host.closed.load(Ordering::SeqCst), 0);
        // Null options mean no subagents: every launch is refused with the unknown-subagent text.
        let opened = open(None, &host);
        assert_eq!(opened["ok"], true, "{opened}");
        let handle = opened["data"]["handle"].as_str().unwrap().to_owned();
        let refused = invoke(
            "async_fleet.launch",
            json!({"handle": handle, "subagent_name": "worker", "prompt": "x"}),
        );
        assert_eq!(refused["ok"], false);
        invoke("handle.close", json!({"handle": handle}));
        assert_eq!(host.closed.load(Ordering::SeqCst), 1);
    }

    unsafe extern "C" fn no_storage(
        _request: *const c_char,
        _response: *mut *const c_char,
        _user_data: *mut c_void,
    ) -> i32 {
        1
    }

    unsafe extern "C" fn no_storage_free(_response: *const c_char, _user_data: *mut c_void) {}

    unsafe extern "C" fn no_close(_user_data: *mut c_void) {}

    unsafe extern "C" fn no_notice(
        _id: u64,
        _name: *const c_char,
        _arguments: *const c_char,
        _user_data: *mut c_void,
    ) {
    }

    /// The exported functions of the C header that take a request (`payload_json`, `request_json`, `options_json`) are
    /// found in `ish.h`, not listed by hand: each must reach, through the functions its body calls, a function that
    /// folds `extra` (a call into `extra_members`). A new `ish_ffi_*` variant that parses its own request without the
    /// fold fails here.
    #[test]
    fn every_exported_request_function_reaches_the_fold() {
        let header = include_str!("../../../../sdks/c/include/ish.h");
        let mut plain = String::new();
        let mut rest = header;
        while let Some(start) = rest.find("/*") {
            plain.push_str(&rest[..start]);
            rest = &rest[start..];
            let end = rest.find("*/").map_or(rest.len(), |end| end + 2);
            rest = &rest[end..];
        }
        plain.push_str(rest);
        let mut required = Vec::new();
        for declaration in plain.split(';') {
            let Some(open) = declaration.find("ish_ffi_") else {
                continue;
            };
            let name: String = declaration[open..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            let arguments = declaration[open + name.len()..].to_string();
            if arguments.trim_start().starts_with('(')
                && ["payload_json", "request_json", "options_json"]
                    .iter()
                    .any(|member| arguments.contains(member))
            {
                required.push(name);
            }
        }
        assert!(required.len() > 40, "{required:?}");
        // Bodies of every top-level function and constant of the entry sources.
        let sources = [
            include_str!("c_api.rs"),
            include_str!("pump.rs"),
            include_str!("../../src/ffi.rs"),
        ];
        let mut bodies: std::collections::BTreeMap<String, &str> = Default::default();
        for source in sources {
            for marker in ["fn ", "const ", "static "] {
                let mut from = 0;
                while let Some(found) = source[from..].find(marker) {
                    let begin = from + found;
                    from = begin + marker.len();
                    // Top-level items only: nothing but modifiers (`pub`, `pub(crate)`, `unsafe`, `extern "C"`) before
                    // the keyword on a line that starts in column 0 (methods and nested items are indented).
                    let line = source[..begin]
                        .rsplit('\n')
                        .next()
                        .unwrap_or("")
                        .replace("pub(crate) ", "pub ")
                        .replace("pub(super) ", "pub ");
                    if line.starts_with(char::is_whitespace)
                        || line.contains(['(', '=', '{', ';'])
                        || line.ends_with(char::is_alphanumeric)
                    {
                        continue;
                    }
                    let name: String = source[from..]
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    if name.is_empty() {
                        continue;
                    }
                    let end = source[begin..]
                        .find("\n}\n")
                        .or_else(|| source[begin..].find(";\n"))
                        .map_or(source.len(), |end| begin + end);
                    bodies.entry(name).or_insert(&source[begin..end]);
                }
            }
        }
        let folds = |body: &str| body.contains("extra_members::");
        for entry in required {
            let mut seen = std::collections::BTreeSet::new();
            let mut queue = vec![entry.clone()];
            let mut found = false;
            while let Some(name) = queue.pop() {
                if !seen.insert(name.clone()) {
                    continue;
                }
                let Some(body) = bodies.get(&name) else {
                    continue;
                };
                if folds(body) {
                    found = true;
                    break;
                }
                // The spawn entry dispatches by name through the table of its entries.
                if body.contains("SPAWN_ENTRIES") {
                    queue.extend(super::SPAWN_ENTRIES.iter().map(|name| name.to_string()));
                }
                // The functions it calls: an identifier directly followed by `(`.
                for (at, _) in body.match_indices('(') {
                    let word: String = body[..at]
                        .chars()
                        .rev()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    if bodies.contains_key(&word) && !seen.contains(&word) {
                        queue.push(word);
                    }
                }
            }
            assert!(
                found,
                "{entry} takes a request and never reaches the extra fold"
            );
        }
    }

    /// Every request entry of host-callbacks.json (and `ish_invoke_json`) folds `extra` through `fold_entry`. The
    /// table names each entry's way in; the check against the spec makes an entry without a row fail the test, and a
    /// row whose entry never reaches the fold fail too.
    #[test]
    fn every_request_entry_point_folds_extra_members() {
        let spec: Value =
            serde_json::from_str(include_str!("../../schemas/host-callbacks.json")).unwrap();
        let entries: std::collections::BTreeSet<String> = spec["entry_points"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let operation = super::super::host_ops::HOST_OPERATIONS[0];
        let wrapper =
            CString::new(json!({"operation": operation, "payload": {}}).to_string()).unwrap();
        let empty = CString::new("{}").unwrap();
        let none = std::ptr::null_mut::<c_void>();
        type Way<'a> = Box<dyn Fn() -> *mut c_char + 'a>;
        let table: Vec<(&str, &str, Way)> = vec![
            (
                "ish_ffi_workflow_graph_run",
                "ish_ffi_workflow_graph_run",
                Box::new(|| unsafe {
                    ish_ffi_workflow_graph_run(
                        empty.as_ptr(),
                        Some(no_tool),
                        Some(no_tool_free),
                        none,
                    )
                }),
            ),
            (
                "ish_ffi_workflow_callback_step_run",
                "ish_ffi_workflow_callback_step_run",
                Box::new(|| unsafe {
                    ish_ffi_workflow_callback_step_run(
                        empty.as_ptr(),
                        Some(no_tool),
                        Some(no_tool_free),
                        none,
                        std::ptr::null(),
                    )
                }),
            ),
            (
                "ish_ffi_transactional_side_effect_run",
                "ish_ffi_transactional_side_effect_run",
                Box::new(|| unsafe {
                    ish_ffi_transactional_side_effect_run(
                        empty.as_ptr(),
                        Some(no_tool),
                        Some(no_tool_free),
                        none,
                    )
                }),
            ),
            (
                "ish_ffi_persistence_open_connector",
                "ish_ffi_persistence_open_connector",
                Box::new(|| unsafe {
                    ish_ffi_persistence_open_connector(
                        empty.as_ptr(),
                        Some(no_storage),
                        Some(no_storage_free),
                        Some(no_close),
                        none,
                    )
                }),
            ),
            (
                "ish_ffi_async_jobs_open_fleet",
                "ish_ffi_async_jobs_open_fleet",
                Box::new(|| unsafe {
                    ish_ffi_async_jobs_open_fleet(
                        empty.as_ptr(),
                        Some(no_tool),
                        Some(no_tool_free),
                        Some(no_close),
                        none,
                    )
                }),
            ),
            (
                "ish_ffi_sandbox_open_backend",
                "ish_ffi_sandbox_open_backend",
                Box::new(|| unsafe {
                    ish_ffi_sandbox_open_backend(
                        empty.as_ptr(),
                        Some(no_tool),
                        Some(no_tool_free),
                        Some(no_close),
                        none,
                    )
                }),
            ),
            (
                "ish_ffi_http_server_open",
                "ish_ffi_http_server_open",
                Box::new(|| unsafe {
                    ish_ffi_http_server_open(
                        empty.as_ptr(),
                        Some(no_tool),
                        Some(no_tool_free),
                        Some(no_close),
                        none,
                    )
                }),
            ),
            (
                "ish_ffi_host_callback_open",
                "ish_ffi_host_callback_open",
                Box::new(|| unsafe {
                    ish_ffi_host_callback_open(
                        empty.as_ptr(),
                        Some(no_tool),
                        Some(no_tool_free),
                        Some(no_close),
                        none,
                    )
                }),
            ),
            (
                "ish_ffi_agent_host_open_completion",
                "ish_ffi_agent_host_open_completion",
                Box::new(|| unsafe {
                    ish_ffi_agent_host_open_completion(empty.as_ptr(), Some(no_notice), none, 0)
                }),
            ),
            // The wrapper entry folds the payload as the operation it names.
            (
                "ish_ffi_call_with_handlers",
                operation,
                Box::new(|| unsafe {
                    ish_ffi_call_with_handlers(
                        wrapper.as_ptr(),
                        Some(no_tool),
                        Some(no_tool_free),
                        none,
                        std::ptr::null(),
                    )
                }),
            ),
        ];
        let covered: std::collections::BTreeSet<String> =
            table.iter().map(|(entry, ..)| entry.to_string()).collect();
        assert_eq!(
            covered, entries,
            "every entry point of host-callbacks.json needs a row"
        );
        for (entry, folded_as, way) in &table {
            super::super::extra_members::FOLDED.with(|log| log.borrow_mut().clear());
            let raw = way();
            let text = unsafe { CStr::from_ptr(raw).to_str().unwrap().to_owned() };
            unsafe { ish_ffi_free(raw) };
            // An opener that opened something: close it again.
            let answer: Value = serde_json::from_str(&text).unwrap();
            if let Some(handle) = answer["data"]["handle"].as_str() {
                let closed =
                    ish_invoke_json("handle.close", &json!({"handle": handle}).to_string());
                assert!(closed.contains("\"ok\":true"), "{entry}: {closed}");
            }
            let log = super::super::extra_members::FOLDED.with(|log| log.borrow().clone());
            assert!(
                log.iter().any(|name| name == folded_as),
                "{entry} did not fold extra: {log:?}"
            );
        }
        // The agent entries fold as `agent.run`; ish_invoke_json folds as the operation it runs.
        super::super::extra_members::FOLDED.with(|log| log.borrow_mut().clear());
        let (model, requests) = refusing_model();
        let run = CString::new(json!({ "model_config": model }).to_string()).unwrap();
        let raw = unsafe {
            ish_ffi_agent_run_with_tools(run.as_ptr(), Some(no_tool), Some(no_tool_free), none)
        };
        assert_ne!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the run's model call went to the test's own endpoint"
        );
        unsafe { ish_ffi_free(raw) };
        let _ = ish_invoke_json("scratchpad.create", "{}");
        let log = super::super::extra_members::FOLDED.with(|log| log.borrow().clone());
        assert!(log.iter().any(|name| name == "agent.run"), "{log:?}");
        assert!(
            log.iter().any(|name| name == "scratchpad.create"),
            "{log:?}"
        );
    }

    fn host_error(code: &str, details: Option<&str>) -> Value {
        let code = CString::new(code).unwrap();
        let details = details.map(|text| CString::new(text).unwrap());
        let raw = unsafe {
            ish_ffi_host_error(
                code.as_ptr(),
                details
                    .as_ref()
                    .map_or(std::ptr::null(), |text| text.as_ptr()),
            )
        };
        let text = unsafe { CStr::from_ptr(raw).to_str().unwrap().to_owned() };
        unsafe { ish_ffi_free(raw) };
        serde_json::from_str(&text).unwrap()
    }

    /// Every `host_codes` entry of the catalogue renders: its template filled from the details, the code and the
    /// details as given; no `{name}` is left over.
    #[test]
    fn host_error_renders_every_catalogue_code() {
        let catalogue: Value =
            serde_json::from_str(include_str!("../../schemas/error-codes.json")).unwrap();
        let codes = catalogue["host_codes"].as_object().unwrap();
        assert!(codes.len() >= 12);
        for (code, entry) in codes {
            let mut details = serde_json::Map::new();
            for name in entry["required"].as_array().into_iter().flatten() {
                let name = name.as_str().unwrap();
                let kind = entry["details"][name]["type"].as_str().unwrap_or("string");
                details.insert(
                    name.to_string(),
                    if kind == "integer" {
                        json!(7)
                    } else {
                        json!(format!("v-{name}"))
                    },
                );
            }
            if code == "chunk_refused" {
                // Rust names the reason from the status (chunk_refused_tests covers every status).
                details.insert("reason".into(), json!("unknown_status"));
            }
            let out = host_error(code, Some(&Value::Object(details.clone()).to_string()));
            assert_eq!(out["ok"], false, "{code}: {out}");
            assert_eq!(out["code"], json!(code), "{code}: {out}");
            assert_eq!(
                out["details"],
                Value::Object(details.clone()),
                "{code}: {out}"
            );
            let message = out["error"].as_str().unwrap();
            assert!(
                !message.contains('{') && !message.is_empty(),
                "{code}: {out}"
            );
            let mut expected = entry["message"].as_str().unwrap().to_string();
            for (name, value) in &details {
                let text = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                expected = expected.replace(&format!("{{{name}}}"), &text);
            }
            assert_eq!(message, expected, "{code}");
            // No details at all is the empty object, and refused only when the code requires members.
            let bare = host_error(code, None);
            if entry["required"]
                .as_array()
                .is_none_or(|required| required.is_empty())
            {
                assert_eq!(bare["code"], json!(code), "{code}: {bare}");
                assert_eq!(bare["details"], json!({}), "{code}: {bare}");
            } else {
                assert_eq!(bare["code"], "invalid_argument", "{code}: {bare}");
            }
        }
    }

    #[test]
    fn host_error_refuses_what_it_cannot_render() {
        let unknown = host_error("no_such_code", Some("{}"));
        assert_eq!(unknown["code"], "invalid_argument", "{unknown}");
        assert!(
            unknown["error"].as_str().unwrap().contains("no_such_code"),
            "{unknown}"
        );
        // A Rust-side code is not a host code.
        assert_eq!(
            host_error("invalid_argument", None)["code"],
            "invalid_argument"
        );
        assert!(host_error("invalid_argument", None)["error"]
            .as_str()
            .unwrap()
            .contains("does not know"));
        for bad in ["[1]", "3", "\"x\"", "{not json"] {
            let out = host_error("native_null", Some(bad));
            assert_eq!(out["code"], "invalid_argument", "{bad}: {out}");
        }
        assert_eq!(
            host_error("native_null", Some("null"))["code"],
            "native_null"
        );
        // A missing required member is refused, naming it.
        let missing = host_error("spawn_failed", Some("{}"));
        assert_eq!(missing["code"], "invalid_argument");
        assert!(
            missing["error"].as_str().unwrap().contains("status"),
            "{missing}"
        );
        let none = unsafe { ish_ffi_host_error(std::ptr::null(), std::ptr::null()) };
        let text = unsafe { CStr::from_ptr(none).to_str().unwrap().to_owned() };
        unsafe { ish_ffi_free(none) };
        assert!(text.contains("invalid_argument"), "{text}");
    }

    unsafe extern "C" fn no_tool(
        _tool: *const c_char,
        _arguments: *const c_char,
        _result: *mut *const c_char,
        _user_data: *mut c_void,
    ) -> i32 {
        1
    }

    unsafe extern "C" fn no_tool_free(_result: *const c_char, _user_data: *mut c_void) {}

    unsafe extern "C" fn no_events(_event: *const c_char, _user_data: *mut c_void) {}

    /// A model endpoint of this test's own, so that no request of it can leave the machine: it refuses every
    /// request and counts them. Answers the `model_config` that names it, and the count.
    fn refusing_model() -> (Value, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = requests.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.read(&mut [0; 65536]);
                let _ = stream.write_all(
                    b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        let config = json!({"provider": "openai_chat", "name": "fixture", "api_key": "fixture",
            "base_url": format!("http://{address}/v1"), "retry_attempts": 0});
        (config, requests)
    }

    /// The agent request is closed: it has no `extra`, and every agent entry refuses a member nothing declares
    /// before it does anything else.
    #[test]
    fn every_agent_entry_refuses_a_member_nothing_declares() {
        let undeclared = CString::new(r#"{"name":"a","extra":{"vendor":1}}"#).unwrap();
        let answer = |raw: *mut c_char| -> Value {
            let text = unsafe { CStr::from_ptr(raw).to_str().unwrap().to_owned() };
            unsafe { ish_ffi_free(raw) };
            serde_json::from_str(&text).unwrap()
        };
        let runs = [
            ("ish_ffi_agent_run_with_tools", unsafe {
                ish_ffi_agent_run_with_tools(
                    undeclared.as_ptr(),
                    Some(no_tool),
                    Some(no_tool_free),
                    std::ptr::null_mut(),
                )
            }),
            ("ish_ffi_agent_stream", unsafe {
                ish_ffi_agent_stream(undeclared.as_ptr(), Some(no_events), std::ptr::null_mut())
            }),
        ];
        for (entry, raw) in runs {
            let out = answer(raw);
            assert_eq!(out["code"], "invalid_argument", "{entry}: {out}");
            assert!(out["error"] == "unknown option 'extra'", "{entry}: {out}");
        }
        // Without it the run goes on, to the model call.
        let (model, requests) = refusing_model();
        let fine = json!({"name": "a", "model_config": model});
        let fine = CString::new(fine.to_string()).unwrap();
        let out = answer(unsafe {
            ish_ffi_agent_run_with_tools(
                fine.as_ptr(),
                Some(no_tool),
                Some(no_tool_free),
                std::ptr::null_mut(),
            )
        });
        assert_ne!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the run's model call went to the test's own endpoint: {out}"
        );
    }
}

/// The failed host callback an agent run's error envelope names is the one whose failure ended the
/// run, linked structurally (never by message text; see `host_failure`).
#[cfg(test)]
mod c_callback_cause_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    const MARKER_OPEN: char = '\u{27E6}';

    #[derive(Default)]
    struct Run {
        /// The model's second reply fails with this text (no callback id named).
        model_fails_with: Option<&'static str>,
        /// The model's first reply calls `lookup` with these arguments.
        lookup_arguments: Option<Value>,
        model_calls: AtomicUsize,
        model_requests: parking_lot::Mutex<Vec<String>>,
        tool_calls: AtomicUsize,
        tool_failure: AtomicU64,
        policy_failure: AtomicU64,
    }

    unsafe extern "C" fn free_text(result: *const c_char, _user_data: *mut c_void) {
        if !result.is_null() {
            drop(CString::from_raw(result as *mut c_char));
        }
    }

    unsafe extern "C" fn model(
        request: *const c_char,
        response: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let run = &*(user_data as *const Run);
        let request = CStr::from_ptr(request).to_string_lossy().into_owned();
        run.model_requests.lock().push(request);
        let call = run.model_calls.fetch_add(1, Ordering::SeqCst);
        let (status, text) = match (call, run.model_fails_with) {
            (0, _) => (
                0,
                json!({"content": null, "tool_calls": [{"id": "c1", "name": "lookup",
                    "arguments": run.lookup_arguments.clone().unwrap_or(json!({"value": "v"}))}]})
                .to_string(),
            ),
            (_, Some(text)) => (1, text.to_string()),
            _ => (0, json!({"content": "done", "tool_calls": []}).to_string()),
        };
        *response = CString::new(text).unwrap().into_raw();
        status
    }

    unsafe extern "C" fn failing_tool(
        _name: *const c_char,
        _arguments: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let run = &*(user_data as *const Run);
        run.tool_calls.fetch_add(1, Ordering::SeqCst);
        run.tool_failure
            .store(ish_ffi_callback_failure_id(), Ordering::SeqCst);
        *result = CString::new("backend said no").unwrap().into_raw();
        1
    }

    unsafe extern "C" fn failing_policy(
        _request: *const c_char,
        result: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let run = &*(user_data as *const Run);
        run.policy_failure
            .store(ish_ffi_callback_failure_id(), Ordering::SeqCst);
        *result = std::ptr::null();
        -1
    }

    fn payload(extra: Value) -> CString {
        let mut payload = json!({
            "name": "agent",
            "instructions": "s",
            "user_prompt": "p",
            "model_config": {"provider": "openai_chat", "name": "m"},
            "max_turns": 3,
            "tools": [{"name": "lookup", "description": "d",
                       "parameters": {"type": "object", "properties": {"value": {"type": "string"}}}}],
        });
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        CString::new(payload.to_string()).unwrap()
    }

    fn envelope(response: *mut c_char) -> Value {
        let text = unsafe { CStr::from_ptr(response) }
            .to_string_lossy()
            .into_owned();
        unsafe { ish_ffi_free(response) };
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn a_tool_failure_shown_to_the_model_is_not_named_even_when_the_run_error_repeats_it() {
        let run = Run {
            model_fails_with: Some("backend said no"),
            ..Run::default()
        };
        let payload = payload(json!({}));
        let out = envelope(unsafe {
            ish_ffi_agent_run_callbacks_v3(
                payload.as_ptr(),
                None,
                None,
                None,
                Some(failing_tool),
                Some(free_text),
                None,
                None,
                Some(model),
                Some(free_text),
                &run as *const Run as *mut c_void,
            )
        });
        assert_ne!(run.tool_failure.load(Ordering::SeqCst), 0);
        // The model saw the recovered tool failure, without a marker.
        let seen = run.model_requests.lock()[1].clone();
        assert!(seen.contains("backend said no"), "{seen}");
        assert!(!seen.contains(MARKER_OPEN), "{seen}");
        // The run then failed with the same text from a model failure that named no callback: the
        // recovered tool failure is not named.
        assert_eq!(out["ok"], false, "{out}");
        assert!(
            out["error"].as_str().unwrap().contains("backend said no"),
            "{out}"
        );
        assert!(!out.to_string().contains(MARKER_OPEN), "{out}");
        assert!(out["details"]["callback_id"].is_null(), "{out}");
        assert_ne!(out["code"], "host_callback_failed", "{out}");
    }

    #[test]
    fn a_failed_policy_callback_fails_closed_and_the_denial_names_it() {
        let run = Run {
            lookup_arguments: Some(json!({"value": "$SOURCE_DATA:restricted"})),
            ..Run::default()
        };
        let payload = payload(json!({"initial_source_data": {"restricted": "sensitive"}}));
        let out = envelope(unsafe {
            ish_ffi_agent_run_callbacks_v3(
                payload.as_ptr(),
                None,
                Some(failing_policy),
                Some(free_text),
                Some(failing_tool),
                Some(free_text),
                None,
                None,
                Some(model),
                Some(free_text),
                &run as *const Run as *mut c_void,
            )
        });
        let id = run.policy_failure.load(Ordering::SeqCst);
        assert_ne!(id, 0);
        assert_eq!(run.tool_calls.load(Ordering::SeqCst), 0, "{out}");
        assert_eq!(out["ok"], false, "{out}");
        let error = out["error"].as_str().unwrap();
        // The denial's text is Rust's own and does not contain the failed callback's error text,
        // yet the envelope names that callback.
        assert!(error.contains("Access denied"), "{out}");
        assert!(!error.contains("callback failed"), "{out}");
        assert!(!out.to_string().contains(MARKER_OPEN), "{out}");
        assert_eq!(out["details"]["callback_id"], id, "{out}");
        assert_eq!(out["details"]["callback_kind"], "policy", "{out}");
    }
}

#[cfg(test)]
mod c_storage_and_run_host_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Tells a waiting storage callback that a task of the runtime ran.
    struct Told(std::sync::Mutex<mpsc::Receiver<()>>);

    impl Told {
        fn wait(&self) -> bool {
            self.0
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .is_ok()
        }
    }

    unsafe extern "C" fn answer_when_told(
        _request: *const c_char,
        response: *mut *const c_char,
        user_data: *mut c_void,
    ) -> i32 {
        let told = (*(user_data as *const Told)).wait();
        *response = if told {
            c"null".as_ptr()
        } else {
            c"{\"error\":\"no task of the runtime ran\"}".as_ptr()
        };
        i32::from(!told)
    }

    unsafe extern "C" fn release_nothing(_: *const c_char, _: *mut c_void) {}

    unsafe extern "C" fn close_when_told(user_data: *mut c_void) {
        let told = (*(user_data as *const Told)).wait();
        assert!(told, "no task of the runtime ran while the store closed");
    }

    unsafe extern "C" fn close_nothing(_: *mut c_void) {}

    fn connector(told: &'static Told, closing_waits: bool) -> CStorageConnector {
        CStorageConnector {
            callback: answer_when_told,
            release_result: release_nothing,
            on_close: if closing_waits {
                close_when_told
            } else {
                close_nothing
            },
            user_data: told as *const Told as usize,
            scan_mode: false,
        }
    }

    /// A storage request (or the store's close) made on a runtime worker waits for the host off
    /// that worker: a task queued on the worker meanwhile (here, the one the host waits for) runs.
    #[test]
    fn a_storage_callback_made_on_a_runtime_worker_leaves_the_worker_to_other_tasks() {
        for closing in [false, true] {
            let (tell, told) = mpsc::channel();
            let told: &'static Told = Box::leak(Box::new(Told(std::sync::Mutex::new(told))));
            let connector = connector(told, closing);
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .build()
                .unwrap();
            let outcome = runtime.block_on(async move {
                tokio::spawn(async move {
                    // Queued on this worker (its next-task slot), behind the call below.
                    tokio::spawn(async move {
                        let _ = tell.send(());
                    });
                    if closing {
                        drop(connector);
                        Ok(serde_json::Value::Null)
                    } else {
                        connector.call(json!({"op": "get", "collection": "c", "key": "k"}))
                    }
                })
                .await
                .unwrap()
            });
            runtime.shutdown_timeout(Duration::from_secs(5));
            assert_eq!(outcome, Ok(serde_json::Value::Null), "closing: {closing}");
        }
    }

    unsafe extern "C" fn report_id(
        id: u64,
        _: *const c_char,
        _: *const c_char,
        user_data: *mut c_void,
    ) {
        let sender = &*(user_data as *const std::sync::Mutex<mpsc::Sender<u64>>);
        let _ = sender.lock().unwrap().send(id);
    }

    /// A v2 run with host-served events and no caller token: when its own token fires (a failing
    /// event handler), a host request in flight hears `__ish_cancel` at once and ends cancelled.
    #[test]
    fn a_run_host_without_a_caller_token_follows_the_runs_own_token() {
        let (sender, ids) = mpsc::channel();
        let sender: &'static std::sync::Mutex<mpsc::Sender<u64>> =
            Box::leak(Box::new(std::sync::Mutex::new(sender)));
        let run = RunCancellation {
            token: tokio_util::sync::CancellationToken::new(),
            failure: Arc::new(parking_lot::Mutex::new(None)),
        };
        let host = Arc::new(run_completion_host(
            report_id,
            sender as *const _ as *mut c_void,
            None,
            60_000,
            Some(&run),
        ));
        let (done_tx, done_rx) = mpsc::channel();
        let waiting = {
            let host = host.clone();
            std::thread::spawn(move || {
                let _ = done_tx.send(host.request_text("work", &json!({})));
            })
        };
        let id = ids
            .recv_timeout(Duration::from_secs(10))
            .expect("the request never reached the host");
        assert_ne!(id, 0);
        run.token.cancel();
        let outcome = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the request kept waiting after the run's token fired");
        waiting.join().unwrap();
        assert_eq!(
            outcome,
            Err(super::super::completion::CANCELLED.to_string())
        );
        assert_eq!(
            ids.recv_timeout(Duration::from_secs(10)).unwrap(),
            0,
            "the host heard no __ish_cancel"
        );
        host.close();
    }

    /// A storage request with a number no 64-bit float can hold: Rust's own code and message, and the connector is not asked.
    #[test]
    fn a_storage_request_no_float_can_hold_is_decode_failed() {
        static ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        unsafe extern "C" fn asked(id: u64, name: *const c_char, _: *const c_char, _: *mut c_void) {
            if id == 0 {
                return;
            }
            // The close request at the end of the test is answered, and is no storage request.
            if CStr::from_ptr(name).to_bytes() == b"__ish_storage_close" {
                crate::ffi::ish_ffi_callback_complete(id, c"null".as_ptr());
            } else {
                ASKED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let host = Box::new(crate::ffi::completion::CompletionHost {
            notify: asked,
            user_data: 0,
            token: None,
            timeout: None,
            closed: tokio_util::sync::CancellationToken::new(),
            inflight: Default::default(),
            answers_failures: false,
        });
        let connector = super::CStorageConnector {
            callback: crate::ffi::completion::storage_trampoline,
            release_result: crate::ffi::completion::json_result_release,
            on_close: crate::ffi::completion::storage_close,
            user_data: Box::into_raw(host) as usize,
            scan_mode: false,
        };
        let error = connector
            .put("c", "k", serde_json::from_str(r#"{"n": 1e400}"#).unwrap())
            .unwrap_err();
        let envelope = crate::ffi::error_envelope(error);
        assert_eq!(envelope["code"], "decode_failed", "{envelope}");
        assert_eq!(
            envelope["error"], "a JSON value does not have the expected type",
            "{envelope}"
        );
        drop(connector);
        assert_eq!(ASKED.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The options of every retained open refuse a number no 64-bit float can hold, as every operation's request does.
    #[test]
    fn the_options_of_a_retained_open_refuse_a_number_no_float_can_hold() {
        unsafe extern "C" fn notify(_: u64, _: *const c_char, _: *const c_char, _: *mut c_void) {}
        type Open = unsafe fn(*const c_char, IshCompletionCallback) -> *mut c_char;
        macro_rules! opens {
            ($($name:ident),+ $(,)?) => {
                [$((stringify!($name), {
                    unsafe fn open(options: *const c_char, notify: IshCompletionCallback) -> *mut c_char {
                        super::$name(options, Some(notify), std::ptr::null_mut(), 0)
                    }
                    open as Open
                })),+]
            };
        }
        let opens = opens![
            ish_ffi_persistence_open_connector_completion,
            ish_ffi_async_jobs_open_fleet_completion,
            ish_ffi_sandbox_open_backend_completion,
            ish_ffi_host_callback_open_completion,
            ish_ffi_http_server_open_completion,
            ish_ffi_agent_host_open_completion,
        ];
        // A retained open is an export that keeps the function it was given to serve it: it ends in `serving`.
        let retained: std::collections::BTreeSet<&str> = include_str!("c_api.rs")
            .split("\npub unsafe extern \"C\" fn ")
            .skip(1)
            .filter(|export| {
                let body = export.split("\n}\n").next().unwrap_or(export);
                body.contains("\n    serving(")
            })
            .filter_map(|export| export.split('(').next())
            .collect();
        let tried = opens.iter().map(|(name, _)| *name).collect();
        assert_eq!(retained, tried, "every retained open needs a row");
        for (options, message) in [
            (c"{\"capacity\": 1e400}", crate::ffi::OUT_OF_RANGE_NUMBER),
            (c"{\"capacity\"", "Invalid JSON payload: "),
        ] {
            for (name, open) in opens {
                let opened = unsafe { open(options.as_ptr(), notify) };
                let text = unsafe { CStr::from_ptr(opened) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { super::ish_ffi_free(opened) };
                let envelope: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(envelope["code"], "invalid_argument", "{name}: {envelope}");
                assert!(
                    envelope["error"].as_str().unwrap().contains(message),
                    "{name}: {envelope}"
                );
            }
        }
    }
}

#[cfg(test)]
mod wire_codec_tests {
    #[test]
    fn a_child_token_of_no_parent_stands_alone() {
        let answer = unsafe {
            let text = super::ish_ffi_union_variant(c"ChildToken".as_ptr(), c"null".as_ptr());
            let answer: serde_json::Value =
                serde_json::from_str(std::ffi::CStr::from_ptr(text).to_str().unwrap()).unwrap();
            super::ish_ffi_free(text);
            answer
        };
        assert_eq!(answer["ok"], true, "{answer}");
        let id = answer["data"]["id"].as_u64().unwrap();
        let token = super::token_by_id(id).unwrap_or_else(|_| panic!("the token is registered"));
        assert!(!token.token.is_cancelled());
        assert_eq!(super::ish_ffi_cancellation_token_release(id), 0);
    }

    use super::{decode_base64, wire_depth, wire_walk_depth, MAX_DEPTH};

    #[test]
    fn host_walk_depth_counts_containers_and_refuses_cycles() {
        let limit = *MAX_DEPTH;
        assert!(wire_walk_depth(
            &serde_json::json!({"containers": limit, "cycle": false})
        ));
        assert!(!wire_walk_depth(
            &serde_json::json!({"containers": limit + 1, "cycle": false})
        ));
        assert!(!wire_walk_depth(
            &serde_json::json!({"containers": 0, "cycle": true})
        ));
    }

    #[test]
    fn wire_depth_ignores_quoted_brackets_and_counts_containers() {
        let limit = *MAX_DEPTH;
        let nested = |depth| {
            format!(
                "{}{}{}",
                "[".repeat(depth),
                r#""\\\"[[[{}""#,
                "]".repeat(depth)
            )
        };
        assert!(wire_depth(&nested(limit)));
        assert!(!wire_depth(&nested(limit + 1)));
    }

    #[test]
    fn base64_requires_canonical_padding_and_bits() {
        assert_eq!(decode_base64("Zg==").unwrap(), b"f");
        for invalid in ["Zg", "Zh==", "Zg==\n", "!!!!"] {
            assert!(decode_base64(invalid).is_err(), "{invalid:?}");
        }
    }
}

#[cfg(test)]
mod call_envelope_tests {
    use super::{
        cancellation_child, host_value_answer, ish_ffi_cancellation_token_cancel_id,
        ish_ffi_cancellation_token_is_cancelled_id, ish_ffi_cancellation_token_release,
    };
    use serde_json::json;

    #[test]
    fn a_record_that_cannot_be_serialized_is_reported_not_answered_empty() {
        struct Unwritable;
        impl serde::Serialize for Unwritable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("this record cannot be written"))
            }
        }
        let answer = super::record_details(&serde_json::Map::new(), Some(&Unwritable));
        assert!(answer.contains("\"ok\":false"), "{answer}");
        assert!(answer.contains("this record cannot be written"), "{answer}");
    }

    #[test]
    fn selected_callback_ids_are_unsigned_integers() {
        assert_eq!(
            super::wire_selected_id(&json!({"callback_id": 42}), "callback_id"),
            Some(42)
        );
        assert_eq!(
            super::wire_selected_id(&json!({"callback_id": "42"}), "callback_id"),
            None
        );
    }

    #[test]
    fn child_tokens_follow_only_their_parent() {
        let parent = cancellation_child(0).unwrap();
        let child = cancellation_child(parent).unwrap();
        let sibling = cancellation_child(parent).unwrap();
        assert_eq!(ish_ffi_cancellation_token_cancel_id(child), 0);
        assert_eq!(ish_ffi_cancellation_token_is_cancelled_id(parent), 0);
        assert_eq!(ish_ffi_cancellation_token_is_cancelled_id(sibling), 0);
        assert_eq!(ish_ffi_cancellation_token_cancel_id(parent), 0);
        assert_eq!(ish_ffi_cancellation_token_is_cancelled_id(sibling), 1);
        for id in [child, sibling, parent] {
            ish_ffi_cancellation_token_release(id);
        }
        // a released parent is no parent: the child is a token of its own
        let orphan = cancellation_child(parent).unwrap();
        assert_eq!(ish_ffi_cancellation_token_is_cancelled_id(orphan), 0);
        assert_eq!(ish_ffi_cancellation_token_release(orphan), 0);
    }

    #[test]
    fn call_mask_uses_the_core_blocking_bit() {
        let async_mask = host_value_answer("CallMask", "[7,true]").unwrap().unwrap();
        let blocking = host_value_answer("CallMask", "[7,false]").unwrap().unwrap();
        assert_eq!(async_mask["mask"], 7);
        assert_eq!(
            blocking["mask"],
            7 | crate::ffi::completion::SPAWN_BLOCKING_CALL
        );
        assert!(host_value_answer("CallMask", "[7,null]").unwrap().is_err());
    }

    #[test]
    fn call_envelope_preserves_payload_and_quotes_operation() {
        let data = host_value_answer("CallEnvelope", r#"["a\"b", "{\"n\":42}"]"#)
            .unwrap()
            .unwrap();
        let request: serde_json::Value =
            serde_json::from_str(data["text"].as_str().unwrap()).unwrap();
        assert_eq!(request, json!({"operation": "a\"b", "payload": {"n": 42}}));
        assert!(host_value_answer("CallEnvelope", r#"["op", "not JSON"]"#)
            .unwrap()
            .is_err());
    }
}

#[cfg(test)]
mod workflow_pause_tests {
    use serde_json::json;

    /// An empty `action` would be a record no SDK and no resume can read.
    #[test]
    fn a_workflow_pause_without_an_action_has_no_action_member() {
        let data = json!({"status": "pending_approval", "step_name": "ship",
                          "snapshot_id": "s", "state": 1, "approval": {"reason": "r"}});
        let error = super::pending_approval_outcome(data, true, "step_name").unwrap_err();
        assert!(error.contains("snapshot_id"), "{error}");
        assert!(!error.contains("\"action\""), "{error}");
    }

    /// The details are computed, so the table of call sites cannot read them: every member a full pause writes is one
    /// error-codes.json lists, with a value of its kind.
    #[test]
    fn a_paused_steps_details_are_members_of_the_catalogue() {
        let action = json!({"name": "ship", "arguments": {"to": 1}});
        let approvals = json!([{"reason": "r", "snapshot_id": "s", "action": action}]);
        let data = json!({"status": "pending_approval", "node_id": "ship", "snapshot_id": "s",
                          "state": {"n": 0}, "approval": {"reason": "r", "action": action},
                          "approvals": approvals});
        let error = super::pending_approval_outcome(data, true, "node_id").unwrap_err();
        let details = crate::ffi::error_envelope(error)["details"].take();
        let members = details.as_object().unwrap().len();
        assert_eq!(members, 7, "{details}");
        let typed = super::typed_error_details(Some("approval_required"), &details);
        assert_eq!(typed, details);
    }
}
