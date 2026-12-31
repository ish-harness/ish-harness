//! Identity of a failed host callback.
//!
//! Every host callback failure Rust receives gets a process-unique callback id: the request id of a
//! completion-mode callback (`ish_ffi_callback_fail(id, ...)`), or the id a classic callback took
//! from `ish_ffi_callback_failure_id()` on its own thread just before returning its failure status.
//! Rust notes each failure (id, callback kind and callback name). When a native call fails because a
//! host callback failed, its error envelope names that failure: `details.callback_id`,
//! `details.callback_kind` and `details.callback_name`, and the code `host_callback_failed` when no
//! more specific code applies. A host keeps its own error object per callback id and attaches
//! exactly the one the envelope names; it never matches message text.
//!
//! # How the id reaches the envelope
//!
//! The id travels with the failure itself, never by comparing message text. Rust's errors are
//! mostly `String`s that cross several crates (the agent engine, workflows, storage), so the error a
//! failed callback produces carries the id in-band: [`ish_data_plane::callback_failure::tag`]
//! appends a marker to the message. The marker goes wherever Rust propagates or wraps that error
//! (`Step 'a' failed: <text>`, a saga's compensation summary, a typed run error's JSON), and
//! [`super::error_envelope`] decodes it: the first marker in the error names the failure, and every
//! marker is removed from the envelope's text ([`split_envelope_error`]).
//!
//! A failure Rust recovers from is never named, because its marker never reaches the envelope:
//!
//! * A failure is tagged only where it can end the call. A host tool's failure is tagged only when
//!   Rust classifies it fatal (it ends the run); one the model sees is not. A transactional side
//!   effect tags the call's error itself once its persisted intent recorded the untagged text.
//! * Where Rust keeps or shows a failure's text it strips the marker
//!   ([`ish_data_plane::callback_failure::strip`]): a recoverable tool failure shown to the model
//!   (`ToolCallError::from_legacy` / `strip_recoverable`), a lifecycle context's error, a persisted
//!   workflow step, a recorded async job result, and the handler failures a server, MCP or ACP
//!   endpoint answers as a response.
//! * A failed step Rust retries is replaced by the next attempt's result, so only the attempt that
//!   ended the workflow can name its callback; an error whose text merely equals a recovered
//!   failure's text carries no marker.
//!
//! A failed policy callback fails closed: Rust denies the access, and the denial carries the failed
//! callback's id ([`ish_data_plane::callback_failure::carry`]), so the access-denied error names
//! that policy callback.

use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::cell::Cell;
use std::collections::VecDeque;

pub(crate) use ish_data_plane::callback_failure::tag_optional as tag;
use ish_data_plane::host_error::HostError;

/// The error code of a native call that failed because a host callback failed (when no more specific
/// code applies).
pub(crate) const HOST_CALLBACK_FAILED: &str = "host_callback_failed";

/// Noted failures kept for naming; older ones are dropped first.
const CAPACITY: usize = 4096;

/// What a host failure that ends the call makes of its envelope: the code the host reported (or
/// Rust classified), optionally the whole error text, and details merged into the envelope's.
#[derive(Clone, Debug)]
pub(crate) struct Outcome {
    pub(crate) code: String,
    pub(crate) error: Option<String>,
    pub(crate) details: Map<String, Value>,
}

struct Noted {
    id: u64,
    kind: &'static str,
    name: Option<String>,
    /// The host named this failure (its id is the host's callback id); otherwise Rust allocated the
    /// id only to carry the outcome, and the envelope names no callback.
    named: bool,
    outcome: Option<Outcome>,
}

static NOTED: Mutex<VecDeque<Noted>> = Mutex::new(VecDeque::new());

std::thread_local! {
    /// The callback id of the failure the callback running on this thread is about to report.
    static PENDING: Cell<Option<u64>> = const { Cell::new(None) };
}

/// A fresh callback id for a classic callback that is about to fail; it names the failure this thread
/// reports next (`ish_ffi_callback_failure_id`).
pub(crate) fn new_failure_id() -> u64 {
    let id = super::completion::allocate_id();
    PENDING.with(|pending| pending.set(Some(id)));
    id
}

/// The completion request `id` failed in the host: the callback this thread reports next is that one.
pub(crate) fn mark_pending(id: u64) {
    PENDING.with(|pending| pending.set(Some(id)));
}

/// Take the callback id of the failure this thread is reporting, if the host named one.
pub(crate) fn take_pending() -> Option<u64> {
    PENDING.with(Cell::take)
}

fn push(noted: Noted) {
    let mut list = NOTED.lock();
    if list.len() >= CAPACITY {
        list.pop_front();
    }
    list.push_back(noted);
}

/// Note a host callback failure: callback `id` of `kind` (`name`, when the callback has one) failed.
pub(crate) fn note(id: u64, kind: &'static str, name: Option<&str>) {
    push(Noted {
        id,
        kind,
        name: name.map(str::to_owned),
        named: true,
        outcome: None,
    });
}

/// Attach `outcome` to failure `failure` (noted already when the host named it); a failure the host
/// did not name gets a Rust id that carries the outcome only. Returns the id to tag the error with.
pub(crate) fn note_outcome(
    failure: Option<u64>,
    kind: &'static str,
    name: Option<&str>,
    outcome: Outcome,
) -> u64 {
    if let Some(id) = failure {
        let mut list = NOTED.lock();
        if let Some(entry) = list.iter_mut().rev().find(|noted| noted.id == id) {
            entry.outcome = Some(outcome);
            return id;
        }
        drop(list);
        push(Noted {
            id,
            kind,
            name: name.map(str::to_owned),
            named: true,
            outcome: Some(outcome),
        });
        return id;
    }
    let id = super::completion::allocate_id();
    push(Noted {
        id,
        kind,
        name: name.map(str::to_owned),
        named: false,
        outcome: Some(outcome),
    });
    id
}

/// Note `failure` (taken on the callback's thread with [`take_pending`]) and return it.
pub(crate) fn noted(failure: Option<u64>, kind: &'static str, name: Option<&str>) -> Option<u64> {
    if let Some(id) = failure {
        note(id, kind, name);
    }
    failure
}

/// Note the failure this thread is reporting (when its host named the callback) and return its id;
/// the caller tags the error with it ([`tag`]) only where the failure can end the call.
pub(crate) fn take_noted(kind: &'static str, name: Option<&str>) -> Option<u64> {
    noted(take_pending(), kind, name)
}

/// The error of a failed host callback from its report `raw` (see
/// [`ish_data_plane::host_error`]): the host's message, tagged with the callback id; a code the host
/// reported is kept for the envelope.
fn reported(id: Option<u64>, kind: &'static str, name: Option<&str>, raw: String) -> String {
    let (id, message) = parse_reported(id, kind, name, &raw);
    tag(id, message)
}

/// The text of the failure of a callback that raised `code` with a pause that cannot be read: `approval_required`
/// with a record that does not fit, or with details its host could not write. `None`: the report stands.
pub(crate) fn no_pause(
    code: &str,
    details: &Value,
    unwritable: bool,
    message: &str,
) -> Option<String> {
    let what = match super::envelope::unreadable_pause(code, details) {
        _ if code == "approval_required" && unwritable => "details that cannot be written".into(),
        Some((member, why)) => format!("a `{member}` that cannot be read ({why})"),
        None => return None,
    };
    Some(format!(
        "A host callback raised approval_required with {what}, so no pause was taken. Its message was: {message}"
    ))
}

/// The report `raw` of a failed callback, judged: a host may write it itself, without `HostFailureReport`.
pub(crate) fn host_error(raw: &str) -> HostError {
    let mut error = HostError::parse(raw);
    let details = error.details.clone().map_or(Value::Null, Value::Object);
    let code = error.code.as_deref().unwrap_or_default();
    if let Some(why) = no_pause(code, &details, false, &error.message) {
        error.code = Some(ish_data_plane::host_error::HOST_CALLBACK_FAILED.into());
        error.details = Some(Map::from_iter([("message".into(), json!(why))]));
        error.message = why;
        error.ends_call = true;
    } else if let Some(details) = error.details.as_mut() {
        // (read just above: nothing is left to refuse)
        let code = error.code.as_deref().unwrap_or_default();
        let _ = super::envelope::read_pause(code, details);
    }
    error
}

/// The host's message in report `raw` of failure `id` (noted already, when the host named it), and
/// the id that names the failure: a code the host reported is kept for the envelope with its details
/// (any JSON; see [`ish_data_plane::host_error`]), and a failure the host did not name gets a Rust id
/// for it. The host's class name (`type`) is never read. The caller tags the error where it can end
/// the call.
pub(crate) fn parse_reported(
    id: Option<u64>,
    kind: &'static str,
    name: Option<&str>,
    raw: &str,
) -> (Option<u64>, String) {
    let parsed = host_error(raw);
    let id = match parsed.code {
        Some(code) => Some(note_outcome(
            id,
            kind,
            name,
            Outcome {
                code,
                error: None,
                details: parsed.details.unwrap_or_default(),
            },
        )),
        None => id,
    };
    (id, parsed.message)
}

/// The failure report of the host failure the error `text` carries: its message (`text` without
/// markers) and its code, as a host reports it to `ish_ffi_callback_fail`. The report has no class
/// name: Rust never surfaces the host's.
#[cfg(test)]
pub(crate) fn report_of(text: &str) -> String {
    let code = ish_data_plane::callback_failure::first_id(text).and_then(|id| {
        NOTED
            .lock()
            .iter()
            .rev()
            .find(|noted| noted.id == id)
            .and_then(|noted| noted.outcome.as_ref().map(|outcome| outcome.code.clone()))
    });
    json!({
        "message": ish_data_plane::callback_failure::strip(text),
        "code": code,
    })
    .to_string()
}

/// Note the failure this thread is reporting and return its report `raw` as the error: the host's
/// message, tagged with the callback id when the host named the callback or reported a code (see
/// the module docs).
pub(crate) fn record(kind: &'static str, name: Option<&str>, raw: String) -> String {
    reported(take_noted(kind, name), kind, name, raw)
}

/// Note failure `id` (taken on the callback's thread with [`take_pending`]) and return its report
/// `raw` as the error, as [`record`].
pub(crate) fn record_taken(
    id: Option<u64>,
    kind: &'static str,
    name: Option<&str>,
    raw: String,
) -> String {
    reported(noted(id, kind, name), kind, name, raw)
}

/// The error of a host failure Rust classified fatal with `code`: `error` tagged with an id that
/// carries the code, the whole error text and `details` to the envelope.
pub(crate) fn fatal(
    failure: Option<u64>,
    kind: &'static str,
    name: Option<&str>,
    code: String,
    error: String,
    details: Map<String, Value>,
) -> String {
    let id = note_outcome(
        failure,
        kind,
        name,
        Outcome {
            code,
            error: Some(error.clone()),
            details,
        },
    );
    tag(Some(id), error)
}

/// The outcome (reported code and details) of the failure the error `text` carries, if any.
pub(crate) fn outcome_of(text: &str) -> Option<Outcome> {
    let id = ish_data_plane::callback_failure::first_id(text)?;
    NOTED
        .lock()
        .iter()
        .rev()
        .find(|noted| noted.id == id)
        .and_then(|noted| noted.outcome.clone())
}

/// A native call's error text without callback failure markers, and the failure it names.
pub(crate) fn split_envelope_error(error: String) -> (String, Option<u64>) {
    ish_data_plane::callback_failure::split(error)
}

/// Name failed host callback `failure` (the one the call's error carried) in its error envelope,
/// and apply the code, text and details the failure reported.
pub(crate) fn annotate(envelope: &mut Value, failure: Option<u64>) {
    let Some(failure) = failure else {
        return;
    };
    let lookup = |failure: u64| {
        NOTED
            .lock()
            .iter()
            .rev()
            .find(|noted| noted.id == failure)
            .map(|noted| {
                (
                    noted.id,
                    noted.kind,
                    noted.name.clone(),
                    noted.named,
                    noted.outcome.clone(),
                )
            })
    };
    let Some(mut described) = lookup(failure) else {
        return;
    };
    // A host callback that failed with the error of a native call it made (the policy decision a
    // data policy's kept engine answers), which itself named a failed host callback, failed as that
    // callback did: the envelope names the root callback with its outcome, as if it had failed here.
    let cause = described
        .4
        .as_ref()
        .and_then(|outcome| outcome.details.get("callback_id").and_then(Value::as_u64))
        .filter(|cause| *cause != described.0)
        .and_then(lookup);
    // Taken whole: the id, kind, name and outcome all describe the one callback.
    if let Some(cause @ (_, _, _, true, _)) = cause {
        described = cause;
    }
    let (id, kind, name, named, outcome) = described;
    if let Some(outcome) = outcome {
        envelope["code"] = json!(outcome.code);
        if let Some(error) = outcome.error {
            envelope["error"] = json!(error);
            envelope["details"] = Value::Object(outcome.details);
        } else {
            if !envelope["details"].is_object() {
                envelope["details"] = json!({});
            }
            let details = envelope["details"]
                .as_object_mut()
                .expect("details is an object");
            details.extend(outcome.details);
        }
    }
    if !named {
        return;
    }
    if envelope.get("code").is_none_or(Value::is_null) {
        envelope["code"] = json!(HOST_CALLBACK_FAILED);
    }
    if !envelope["details"].is_object() {
        let error = envelope["error"].clone();
        envelope["details"] = json!({"message": error});
    }
    let details = envelope["details"]
        .as_object_mut()
        .expect("details is an object");
    details.insert("callback_id".into(), json!(id));
    details.insert("callback_kind".into(), json!(kind));
    details.insert("callback_name".into(), json!(name));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ish_data_plane::callback_failure::tag as tagged;

    fn envelope(error: String) -> Value {
        super::super::error_envelope(error)
    }

    /// A callback that failed with the error of a call naming another failed callback: the envelope
    /// describes that one callback, not a mix of the two.
    #[test]
    fn a_failure_caused_by_another_callback_is_described_as_that_callback() {
        note(9_000_101, "lifecycle", Some("inner"));
        note_outcome(
            Some(9_000_102),
            "policy",
            Some("outer"),
            Outcome {
                code: "inner".into(),
                error: None,
                details: Map::from_iter([("callback_id".to_string(), json!(9_000_101))]),
            },
        );
        let built = envelope(tagged(9_000_102, "it failed"));
        assert_eq!(built["details"]["callback_id"], 9_000_101);
        assert_eq!(built["details"]["callback_kind"], "lifecycle");
        assert_eq!(built["details"]["callback_name"], "inner");
    }

    #[test]
    fn an_envelope_names_the_failure_its_error_carries() {
        note(9_000_001, "step", Some("a"));
        note(9_000_002, "step", Some("b"));
        // The error wraps the first failure; the second one's text is not what decides.
        let error = format!("Step 'a' failed: {}", tagged(9_000_001, "first failure"));
        let built = envelope(error);
        assert_eq!(built["code"], HOST_CALLBACK_FAILED);
        assert_eq!(built["error"], "Step 'a' failed: first failure");
        assert_eq!(
            built["details"],
            json!({"message": "Step 'a' failed: first failure", "callback_id": 9_000_001,
                   "callback_kind": "step", "callback_name": "a"})
        );
        // A more specific code is kept; the details gain the callback.
        let coded = envelope(super::super::coded_error(
            "lifecycle_hook_failed",
            tagged(9_000_002, "second failure"),
        ));
        assert_eq!(coded["code"], "lifecycle_hook_failed");
        assert_eq!(coded["error"], "second failure");
        assert_eq!(coded["details"]["callback_id"], 9_000_002);
        assert_eq!(coded["details"]["message"], "second failure");
    }

    #[test]
    fn the_failure_is_named_even_when_the_error_text_does_not_contain_its_text() {
        note(9_050_001, "model", None);
        let built = envelope(tagged(9_050_001, "the run could not continue"));
        assert_eq!(built["details"]["callback_id"], 9_050_001);
        assert_eq!(built["details"]["callback_kind"], "model");
        assert_eq!(built["error"], "the run could not continue");
    }

    #[test]
    fn an_error_without_a_marker_names_no_callback_even_with_a_failed_callbacks_text() {
        note(9_100_001, "tool", Some("t"));
        // A recovered failure with this very text: the error carries no marker, so nothing is named.
        let built = envelope("Tool failed: stale failure".to_string());
        assert_eq!(built["code"], "unclassified_error", "{built}");
        assert_eq!(built["details"], json!({}), "{built}");
        // A marker naming a failure Rust never noted names nothing, and is still removed.
        let built = envelope(tagged(9_100_999, "unknown"));
        assert_eq!(
            built,
            json!({"ok": false, "error": "unknown", "code": "unclassified_error", "details": {}})
        );
    }

    #[test]
    fn the_host_class_name_never_surfaces_and_details_may_be_any_json() {
        // A typed report names no callback just because it has a class name.
        let (id, message) = parse_reported(
            None,
            "tool",
            Some("t"),
            r#"{"type":"ValueError","message":"bad"}"#,
        );
        assert_eq!((id, message.as_str()), (None, "bad"));
        // A coded report with non-object details: the envelope carries them as {"value": ...}.
        for (details, expected) in [
            (json!([1, 2]), json!({"value": [1, 2]})),
            (json!("why"), json!({"value": "why"})),
            (json!({"reason": "r"}), json!({"reason": "r"})),
        ] {
            let raw = json!({"type": "HostError", "message": "m", "code": "approval_required",
                             "details": details})
            .to_string();
            let failure = new_failure_id();
            let text = record("tool", Some("t"), raw);
            let built = envelope(text);
            assert_eq!(built["code"], "approval_required", "{built}");
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(&built["details"][key], value, "{built}");
            }
            assert_eq!(built["details"]["callback_id"], json!(failure), "{built}");
            assert!(built["details"].is_object());
        }
        // The report Rust hands back (a failed host handler) has a message and a code and no class name.
        note(9_400_001, "handler", Some("policy_engine"));
        let report = report_of(&tagged(9_400_001, "turn failed"));
        let report: Value = serde_json::from_str(&report).unwrap();
        assert_eq!(report, json!({"message": "turn failed", "code": null}));
    }

    #[test]
    fn record_tags_only_a_failure_the_host_named() {
        assert_eq!(
            record("model", None, "anonymous failure".into()),
            "anonymous failure"
        );
        let id = new_failure_id();
        let identified = record("model", None, "identified failure".into());
        assert_eq!(take_pending(), None);
        assert_eq!(
            ish_data_plane::callback_failure::first_id(&identified),
            Some(id)
        );
        let built = envelope(identified);
        assert_eq!(built["details"]["callback_id"], json!(id));
        assert_eq!(built["error"], "identified failure");
    }
}

/// A catalogue entry with a message template that a host may request. Some such codes are also
/// emitted by Rust and therefore live in `codes` rather than `host_codes`.
fn message_entry<'a>(catalogue: &'a Value, code: &str) -> Option<&'a Value> {
    catalogue["host_codes"].get(code).or_else(|| {
        catalogue["codes"]
            .get(code)
            .filter(|entry| entry["message"].is_string())
    })
}

/// The error envelope of a failure the catalogue's `host_codes` define (the ones an SDK raises itself, and
/// `library_abi_mismatch`, which Rust answers): the entry's `message` template with every `{name}` replaced by the
/// `details` member of that name, the entry's code and the details.
pub(crate) fn host_code_envelope(code: &str, details: Value) -> Value {
    let catalogue = super::envelope::catalogue();
    let template = message_entry(catalogue, code)
        .and_then(|entry| entry["message"].as_str())
        .unwrap_or_else(|| panic!("error-codes.json has no message template for {code}"));
    let mut message = template.to_owned();
    for (name, value) in details.as_object().into_iter().flatten() {
        let text = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        message = message.replace(&format!("{{{name}}}"), &text);
    }
    json!({"ok": false, "error": message, "code": code, "details": details})
}

/// [`host_code_envelope`] for a code a host names: refused as `invalid_argument` when the catalogue's `host_codes` do
/// and templated Rust codes do not list it, or when the details lack a member the code requires.
pub(crate) fn checked_host_code_envelope(code: &str, details: Value) -> Result<Value, String> {
    let catalogue = super::envelope::catalogue();
    let Some(entry) = message_entry(catalogue, code) else {
        return Err(super::invalid_argument(format!(
            "ish_ffi_host_error does not know the host error code '{code}'"
        )));
    };
    let mut details = details;
    // `chunk_refused`: the host passes the status ish_ffi_callback_chunk returned; Rust names the reason.
    if code == "chunk_refused" {
        if let (Some(status), Some(object)) = (
            details.get("status").and_then(Value::as_i64),
            details.as_object_mut(),
        ) {
            object.insert(
                "reason".into(),
                Value::from(super::completion::chunk_refusal_reason(status)),
            );
        }
    }
    for name in entry["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if details.get(name).is_none_or(Value::is_null) {
            return Err(super::invalid_argument(format!(
                "ish_ffi_host_error {code} requires the details member {name}"
            )));
        }
    }
    Ok(host_code_envelope(code, details))
}

/// The error-code catalogue (`schemas/error-codes.json`) lists every code Rust emits.
#[cfg(test)]
mod catalogue_tests {
    use serde_json::{json, Value};

    const CATALOGUE: &str = include_str!("../../schemas/error-codes.json");
    /// Sources whose code literals reach an error envelope.
    const SOURCES: &[&str] = &[
        include_str!("../ffi.rs"),
        include_str!("c_api.rs"),
        include_str!("control_plane.rs"),
        include_str!("host_failure.rs"),
        include_str!("../../../ish-engine/src/errors.rs"),
        include_str!("../../../ish-engine/src/subagents.rs"),
    ];

    fn catalogue() -> Value {
        serde_json::from_str(CATALOGUE).expect("error-codes.json is JSON")
    }

    /// Code literals in the patterns that set an envelope's `code`.
    fn emitted() -> std::collections::BTreeSet<String> {
        let mut codes = std::collections::BTreeSet::new();
        for source in SOURCES {
            // `coded_error(\n    "code"` reads as `coded_error("code"`.
            let mut source_text = String::with_capacity(source.len());
            let mut after_paren = false;
            for c in source.chars() {
                if after_paren && c.is_whitespace() {
                    continue;
                }
                after_paren = c == '(';
                source_text.push(c);
            }
            let source = source_text.as_str();
            for (pattern, quote_after) in [
                ("coded_error(\"", true),
                ("coded_error_with_details(\"", true),
                ("        Some(\"", true),
                ("            Some(\"", true),
                ("                Some(\"", true),
                ("pub const SUBAGENT_", false),
                ("pub(crate) const HOST_CALLBACK_FAILED: &str = \"", true),
                ("code: \"", true),
                ("\"code\": \"", true),
                ("\"code\":\"", true),
            ] {
                for (index, _) in source.match_indices(pattern) {
                    let rest = &source[index + pattern.len()..];
                    let rest = if quote_after {
                        rest
                    } else {
                        match rest.split_once("&str = \"") {
                            Some((_, after)) => after,
                            None => continue,
                        }
                    };
                    let code: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_lowercase() || *c == '_')
                        .collect();
                    if rest[code.len()..].starts_with('"') && code.contains('_') {
                        codes.insert(code);
                    }
                }
            }
        }
        codes
    }

    #[test]
    fn every_emitted_code_is_catalogued() {
        let catalogue = catalogue();
        let codes = catalogue["codes"].as_object().unwrap();
        // Literals in those patterns that are not envelope codes.
        const NOT_CODES: &[&str] = &[
            "source_register_resolution",
            "host_handle_access",
            "tool_dispatch",
            "model_usage",
            "policy_error",
            "ambiguous_local",
            "ambiguous_inherited",
            "cartesian_product",
            "fan_out_limit_exceeded",
            "invalid_arguments",
            "invalid_unfold_strategy",
            "empty_unfold_array",
            "unknown_tool",
            "unpriced_cached_tokens",
            "invalid_estimated_cost",
            "missing_cost_provenance",
            "invalid_cost_provenance",
            "non_finite_aggregate_cost",
            "invalid_options",
            "missing_logger",
            "max_turns",
            "pending_approval",
            "put_if",
        ];
        let missing: Vec<String> = emitted()
            .into_iter()
            .filter(|code| !codes.contains_key(code) && !NOT_CODES.contains(&code.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "codes emitted by Rust but missing from schemas/error-codes.json: {missing:?}"
        );
    }

    #[test]
    fn every_entry_names_a_type_a_description_and_typed_details() {
        let catalogue = catalogue();
        assert_eq!(catalogue["error_codes_spec_version"], 1);
        let kinds = [
            "string", "integer", "number", "boolean", "object", "array", "null",
        ];
        let typed = |schema: &Value| match &schema["type"] {
            Value::String(kind) => kinds.contains(&kind.as_str()),
            Value::Array(list) => list
                .iter()
                .all(|kind| kind.as_str().is_some_and(|kind| kinds.contains(&kind))),
            _ => false,
        };
        for (name, field) in catalogue["callback_details"].as_object().unwrap() {
            assert!(typed(field), "callback_details.{name}");
        }
        for (code, entry) in catalogue["codes"].as_object().unwrap() {
            let ty = entry["type"].as_str().unwrap_or_default();
            assert!(
                ty.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                    && ty.chars().all(|c| c.is_ascii_alphanumeric()),
                "{code}: type must be a PascalCase identifier"
            );
            assert!(
                entry["description"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()),
                "{code}: description"
            );
            for (name, field) in entry["details"].as_object().unwrap() {
                assert!(typed(field), "{code}.details.{name}");
            }
        }
    }

    /// An entry has only the members the catalogue's description names: none is for one language.
    #[test]
    fn an_entry_has_no_member_the_description_does_not_name() {
        const MEMBERS: [&str; 5] = ["type", "description", "details", "message", "required"];
        let catalogue = catalogue();
        let described = catalogue["description"].as_str().unwrap();
        for member in MEMBERS {
            assert!(described.contains(&format!("`{member}`")), "{member}");
        }
        for section in ["codes", "host_codes"] {
            for (code, entry) in catalogue[section].as_object().unwrap() {
                for member in entry.as_object().unwrap().keys() {
                    assert!(
                        MEMBERS.contains(&member.as_str()),
                        "{section}.{code}.{member}"
                    );
                }
            }
        }
    }

    /// Every member a code lists in `required` is present, with a non-null value, in the details of
    /// every envelope Rust raises with that code (the SDKs type these members non-optional).
    #[test]
    fn required_members_are_always_sent() {
        use crate::engine::errors::{
            ApprovalRequiredDetails, BudgetExceededDetails, CoreRunnerError,
            GuardrailViolationDetails, HostHandleAccessError, ModelUsageError,
            RunnerCheckpointError, SecurityPolicyViolationDetails, SourceRegisterResolutionError,
            ToolDispatchError,
        };
        use serde_json::json;
        let text = |value: &str| value.to_string();
        let errors = vec![
            CoreRunnerError::ApprovalRequired(Box::new(ApprovalRequiredDetails {
                reason: text("r"),
                snapshot_id: text("s"),
                action: json!({"name": "t", "arguments": {}}),
                paused_state: json!({}),
            })),
            CoreRunnerError::SourceRegisterResolution(SourceRegisterResolutionError::Missing {
                reference: text("r"),
                target_tool: text("t"),
            }),
            CoreRunnerError::SourceRegisterResolution(
                SourceRegisterResolutionError::AmbiguousLocal {
                    reference: text("r"),
                    sources: vec![text("a")],
                },
            ),
            CoreRunnerError::SourceRegisterResolution(
                SourceRegisterResolutionError::AmbiguousInherited {
                    reference: text("r"),
                    sources: vec![text("a")],
                },
            ),
            CoreRunnerError::SourceRegisterResolution(SourceRegisterResolutionError::PolicyError {
                message: text("m"),
            }),
            CoreRunnerError::ToolDispatch(ToolDispatchError::InvalidArguments {
                tool_name: text("t"),
            }),
            CoreRunnerError::ToolDispatch(ToolDispatchError::InvalidUnfoldStrategy {
                tool_name: text("t"),
            }),
            CoreRunnerError::ToolDispatch(ToolDispatchError::EmptyUnfoldArray {
                parameter_name: text("p"),
                tool_name: text("t"),
            }),
            CoreRunnerError::ToolDispatch(ToolDispatchError::FanOutLimitExceeded {
                call_count: 3,
                limit: 2,
            }),
            CoreRunnerError::ToolDispatch(ToolDispatchError::UnknownTool {
                tool_name: text("t"),
            }),
            CoreRunnerError::BudgetExceeded(BudgetExceededDetails {
                reason: text("tokens"),
                total_tokens: 1,
                total_cost_usd: 0.5,
            }),
            CoreRunnerError::ModelUsage(ModelUsageError::UnpricedCachedTokens),
            CoreRunnerError::ModelUsage(ModelUsageError::InvalidEstimatedCost),
            CoreRunnerError::ModelUsage(ModelUsageError::MissingCostProvenance),
            CoreRunnerError::ModelUsage(ModelUsageError::InvalidCostProvenance(text("m"))),
            CoreRunnerError::ModelUsage(ModelUsageError::NonFiniteAggregateCost),
            CoreRunnerError::ModelFailure(crate::models::ModelError::Other(text("m"))),
            CoreRunnerError::ModelFailure(crate::models::ModelError::MissingCredential {
                message: text("m"),
                variables: vec![text("KEY")],
            }),
            CoreRunnerError::HostHandleAccess(HostHandleAccessError::Denied {
                calling_agent: text("a"),
                target_tool: text("t"),
                resource: text("r"),
                handle: text("h"),
                callback_failure: None,
            }),
            CoreRunnerError::SecurityPolicyViolation(Box::new(SecurityPolicyViolationDetails {
                target_tool: text("t"),
                argument_path: text("p"),
                marker: None,
                error: crate::data_plane::masking::SecurityPolicyError::UnissuedToken(text("x")),
            })),
            CoreRunnerError::GuardrailViolation(GuardrailViolationDetails {
                stage: text("input"),
                violation_type: text("content_policy"),
                message: text("m"),
            }),
            CoreRunnerError::CostConfiguration(text("m")),
            CoreRunnerError::StructuredOutputConfiguration(text("m")),
            CoreRunnerError::StructuredOutput(text("m")),
            CoreRunnerError::LifecycleHook(text("m")),
            CoreRunnerError::Checkpoint(RunnerCheckpointError::InvalidOptions),
            CoreRunnerError::Checkpoint(RunnerCheckpointError::MissingLogger),
            CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(text("m"))),
            CoreRunnerError::SessionHistory(text("m")),
            CoreRunnerError::Trace(text("m")),
            CoreRunnerError::ToolExecution(text("m")),
            CoreRunnerError::ContextOverflow(text("m")),
            CoreRunnerError::DataPlane(text("DataPlanePolicyViolationError: m")),
            CoreRunnerError::DataPlane(text("MissingHandleError: m")),
            CoreRunnerError::DataPlane(text("AmbiguityError: m")),
            CoreRunnerError::DataPlane(text("m")),
        ];
        let catalogue = catalogue();
        let mut checked = std::collections::BTreeSet::new();
        let of_runs = errors.iter().map(|error| {
            let (code, details) = error.abi_error_details();
            let code = code.expect("a typed error has a code");
            (code.to_string(), details)
        });
        use super::super::sessions_tests;
        let mut of_sessions = sessions_tests::answers_for_missing_items();
        of_sessions.push(sessions_tests::answer_to_a_client_that_may_not());
        let of_sessions = of_sessions.iter().map(|answer| {
            let code = answer["code"].as_str().unwrap().to_string();
            (code, answer["details"].clone())
        });
        // A state an open entry reports: Rust raises `state_unexpected` for it.
        let of_state = super::super::host_argument_checks::require_state(&json!(
            {"subject": "open_entry", "state": "unknown"}
        ));
        let of_state = super::super::error_envelope(of_state.expect_err("always fails"));
        let of_state = std::iter::once((
            of_state["code"].as_str().unwrap().to_string(),
            of_state["details"].clone(),
        ));
        for (code, details) in of_runs.chain(of_sessions).chain(of_state) {
            let required = catalogue["codes"][&code]["required"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for member in required {
                let member = member.as_str().unwrap();
                assert!(
                    !details[member].is_null(),
                    "{code}: required member {member} is missing from {details}"
                );
            }
            checked.insert(code);
        }
        // Every code with required members is covered by a Rust-raised error above, except those
        // Rust raises outside the typed run error (checked by the conformance suite).
        for (code, entry) in catalogue["codes"].as_object().unwrap() {
            if entry.get("required").is_some() {
                let covered = checked.contains(code)
                    || [
                        "subagent_depth_exceeded",
                        "subagent_cycle",
                        "invalid_delegation",
                        "job_not_found",
                        // raised by a session's job host when it cannot end a job (session::jobs and
                        // session::supervised_jobs tests check its details)
                        "job_not_ended",
                        // raised by the session operations (sessions_tests.rs), not by a run
                        "unknown_option",
                        "invalid_option_value",
                        "unknown_permission_option",
                        "auth_required",
                        "interrupted",
                    ]
                    .contains(&code.as_str());
                assert!(
                    covered,
                    "{code} lists required members but no test raises it"
                );
            }
        }
    }

    #[test]
    fn a_rust_code_with_a_template_can_be_requested_by_the_host() {
        let envelope = super::checked_host_code_envelope(
            "state_unexpected",
            json!({"subject": "open_entry", "state": "unknown"}),
        )
        .unwrap();
        assert_eq!(envelope["code"], "state_unexpected");
        assert_eq!(envelope["error"], "open_entry is unknown");
        assert!(super::checked_host_code_envelope(
            "state_unexpected",
            json!({"subject": "open_entry"}),
        )
        .is_err());
    }

    #[test]
    fn host_codes_render_from_their_required_details() {
        let catalogue = catalogue();
        let host = catalogue["host_codes"].as_object().unwrap();
        assert!(host.len() >= 12);
        for (code, entry) in host {
            assert!(
                entry["type"]
                    .as_str()
                    .is_some_and(|ty| ty.chars().next().is_some_and(|c| c.is_ascii_uppercase())),
                "{code}: type"
            );
            assert!(!catalogue["codes"].as_object().unwrap().contains_key(code));
            let mut details = serde_json::Map::new();
            for name in entry["required"].as_array().unwrap() {
                let name = name.as_str().unwrap();
                let kind = entry["details"][name]["type"].as_str().unwrap();
                details.insert(
                    name.to_owned(),
                    if kind == "integer" {
                        Value::from(7)
                    } else {
                        Value::from("x")
                    },
                );
            }
            let envelope = super::host_code_envelope(code, Value::Object(details));
            let message = envelope["error"].as_str().unwrap();
            assert!(
                !message.contains('{'),
                "{code}: unfilled placeholder in {message}"
            );
            assert_eq!(envelope["code"], *code);
        }
    }
}

#[cfg(test)]
mod panic_message_tests {
    use super::super::c_api::panic_message;

    #[test]
    fn host_panic_payloads_are_reported() {
        assert_eq!(panic_message(&"message"), "message");
        assert_eq!(panic_message(&String::from("owned")), "owned");
        assert_eq!(panic_message(&42_u32), "unknown panic");
    }
}

#[cfg(test)]
mod host_report_tests {
    use super::super::c_api::host_failure_report;
    use serde_json::json;

    #[test]
    fn host_reports_use_the_same_fallback_and_coded_details() {
        assert_eq!(
            host_failure_report(&json!({"fallback":"Unreadable"})),
            json!({"type":"HostError","message":"Unreadable"})
        );
        assert_eq!(
            host_failure_report(&json!({"message":"m","code":"x","details":{"a":1}})),
            json!({"type":"HostError","message":"m","code":"x","details":{"a":1}})
        );
        assert_eq!(
            host_failure_report(&json!({"message":"m","details":{"a":1}})),
            json!({"type":"HostError","message":"m"})
        );
    }

    #[test]
    fn a_report_keeps_the_members_of_the_codes_class_and_those_naming_a_callback() {
        let report = host_failure_report(&json!({"message":"m","code":"interrupted",
            "details":{"stop_reason":7,"ext":[{"k":1}],"extra":"x","callback_id":3,
                       "callback_kind":"tool","callback_name":"look"}}));
        assert_eq!(
            report["details"],
            json!({"ext":[{"k":1}],"callback_id":3,"callback_kind":"tool","callback_name":"look"})
        );
    }

    #[test]
    fn an_empty_or_unread_message_is_the_class_name_and_keeps_the_details() {
        for body in [
            json!({"message":"","fallback":"Named","code":"job_not_found","details":{"job_id":"j"}}),
            json!({"message":null,"fallback":"Named","code":"job_not_found","details":{"job_id":"j"}}),
            json!({"fallback":"Named","code":"job_not_found","details":{"job_id":"j"}}),
        ] {
            assert_eq!(
                host_failure_report(&body),
                json!({"type":"HostError","message":"Named","code":"job_not_found",
                       "details":{"job_id":"j"}}),
                "{body}"
            );
        }
        assert_eq!(
            host_failure_report(&json!({"message":"","fallback":""}))["message"],
            "host callback failed"
        );
    }
}

#[cfg(test)]
mod unreadable_pause_tests {
    use super::{host_error, outcome_of, record};
    use crate::ffi::c_api::host_failure_report;
    use ish_data_plane::host_error::HOST_CALLBACK_FAILED;
    use serde_json::{json, Value};

    fn spent() -> Value {
        json!({"turns": 1, "tool_calls": 1, "prompt_tokens": 0, "completion_tokens": 0,
               "reasoning_tokens": 0, "cost_usd": 0.0, "cost_estimate_complete": true,
               "duration_ms": 0.0})
    }

    /// Of each record: another type, a required member missing and, for `spent`, a negative amount.
    fn misfits() -> Vec<(&'static str, Value)> {
        let mut negative = spent();
        negative["cost_usd"] = json!(-1.0);
        let mut capped = spent();
        capped["max_cost_usd"] = json!(-1.0);
        let step = json!({"reason": "r", "snapshot_id": "s"});
        vec![
            ("spent", json!("much")),
            ("spent", json!({"turns": 1})),
            ("spent", negative),
            ("spent", capped),
            ("action", json!("ship")),
            ("action", json!({"name": "ship", "arguments": "x"})),
            ("action", json!({})),
            ("history", json!("so far")),
            ("history", json!([{"content": []}])),
            ("approvals", json!("all")),
            ("approvals", json!([step])),
        ]
    }

    fn input(details: Value) -> Value {
        json!({"message": "sign off", "code": "approval_required", "details": details})
    }

    fn assert_refused(raw: &str, member: &str) {
        let error = host_error(raw);
        assert_eq!(error.code.as_deref(), Some(HOST_CALLBACK_FAILED), "{raw}");
        assert!(error.ends_call, "{raw}");
        assert!(error.message.contains(member), "{}", error.message);
        assert!(error.message.ends_with("Its message was: sign off"));
    }

    #[test]
    fn a_pause_with_a_record_that_cannot_be_read_ends_the_call() {
        for (name, value) in misfits() {
            let details = json!({"reason": "r", name: value});
            let member = format!("`{name}`");
            // As an SDK reports it, and as a host that writes its own report does.
            assert_refused(
                &host_failure_report(&input(details.clone())).to_string(),
                &member,
            );
            assert_refused(&input(details).to_string(), &member);
        }
        let mut unwritable = input(Value::Null);
        unwritable["details_unwritable"] = json!(true);
        assert_refused(
            &host_failure_report(&unwritable).to_string(),
            "cannot be written",
        );
    }

    #[test]
    fn an_absent_record_or_one_with_an_unknown_member_still_pauses() {
        let mut more = spent();
        more["more"] = json!(1);
        for details in [
            json!({"reason": "r"}),
            json!({"reason": "r", "spent": null, "action": null, "history": null}),
            json!({"reason": "r", "spent": more}),
        ] {
            let report = host_failure_report(&input(details)).to_string();
            let error = host_error(&report);
            assert_eq!(error.code.as_deref(), Some("approval_required"), "{report}");
            assert!(!error.ends_call);
        }
    }

    #[test]
    fn an_action_without_arguments_pauses_with_none() {
        for action in [
            json!({"name": "ship"}),
            json!({"name": "ship", "arguments": null}),
        ] {
            let report = host_failure_report(&input(json!({"reason": "r", "action": action})));
            let error = host_error(&report.to_string());
            assert_eq!(error.code.as_deref(), Some("approval_required"), "{report}");
            assert_eq!(
                report["details"]["action"],
                json!({"name": "ship", "arguments": {}})
            );
        }
    }

    #[test]
    fn a_report_a_host_writes_itself_carries_the_records_as_they_are_read() {
        let mut more = spent();
        more["turns"] = json!(1.0);
        more["more"] = json!(1);
        let raw = input(json!({"reason": "r", "spent": more, "action": {"name": "ship"}}));
        let details = Value::Object(host_error(&raw.to_string()).details.unwrap());
        assert_eq!(details["action"], json!({"name": "ship", "arguments": {}}));
        assert_eq!(details["spent"], spent());
        assert_eq!(details["reason"], "r");
    }

    #[test]
    fn a_host_gains_nothing_by_writing_ends_call() {
        for ends_call in [json!(true), json!("yes")] {
            let raw = json!({"message": "m", "code": HOST_CALLBACK_FAILED, "ends_call": ends_call});
            assert!(!host_error(&raw.to_string()).ends_call);
        }
    }

    #[test]
    fn every_callback_that_is_not_a_tool_reports_the_same_failure() {
        for kind in [
            "handler",
            "model",
            "step",
            "lifecycle",
            "policy",
            "storage",
            "side_effect",
            "host_subagent",
        ] {
            let raw = input(json!({"spent": "much"})).to_string();
            let error = record(kind, Some("f"), raw);
            let outcome = outcome_of(&error).expect("a coded failure");
            assert_eq!(outcome.code, HOST_CALLBACK_FAILED, "{kind}");
            assert!(error.contains("`spent`"), "{error}");
        }
    }
}
