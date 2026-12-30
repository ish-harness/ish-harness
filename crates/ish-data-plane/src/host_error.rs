//! The one parser of a failed host callback's report, and the classification of a failed host
//! tool.
//!
//! When any host callback fails (a tool, a staged tool stage, a model, lifecycle or policy
//! handler, a host subagent, a workflow step, a side effect, a storage connector, a server
//! handler, a fleet job) the SDK kernel reports it as compact JSON text:
//! `{"type": "HostError", "message": "<host error message>"}`, plus `"code"` and `"details"` when
//! the host error is one of the SDK's typed errors (an ISH error raised again, or a host-constructed
//! typed error such as `ApprovalRequiredError`). The same text reaches Rust through
//! `ish_ffi_callback_fail` and through a classic callback's failure output.
//!
//! [`HostError::parse`] reads that text once, for every SDK. The `type` member only marks the text
//! as a report: it is a host class name, never read for a decision and never shown (not in an error
//! message, an envelope or an ACP answer). Text that is not such a JSON object is the message
//! itself, so Rust-made failure texts (a cancelled request, a missed deadline) and older hosts
//! parse too. Rust never matches host class names or message text.
//!
//! `details` may be any JSON value. An object is the details as given; any other non-null value
//! (an array, a string, a number, a boolean) is carried as `{"value": <that value>}`, because an
//! error envelope's `details` is always an object.
//!
//! [`classify_tool_failure`] decides what a failed host tool does to the run:
//!
//! * a report Rust worded to end the call ([`ends_call_mark`]): the run ends with code `host_callback_failed`;
//! * code `approval_required`: the run ends with that code, the text `Approval required: <reason>`
//!   and the host's details;
//! * a code in [`FATAL_TOOL_CODES`] (or `source_register_*`): the run ends with that code and the
//!   host's message;
//! * `tool_errors: "raise"`: the run ends with code `host_callback_failed`;
//! * otherwise the model sees exactly `Error executing tool '<name>': <message>`.

use serde_json::{Map, Value};

/// Codes of a host tool failure that end the run with that code whatever `tool_errors` says
/// (`approval_required` too, see [`classify_tool_failure`]). Any `source_register_*` code is fatal
/// as well.
pub const FATAL_TOOL_CODES: &[&str] = &[
    "approval_required",
    "data_plane_policy_violation",
    "host_handle_access_denied",
    "security_policy_violation",
    "guardrail_violation",
    "subagent_cycle",
    "subagent_depth_exceeded",
    "missing_handle",
    "ambiguity",
    "budget_exceeded",
    "stream_cancelled",
    ASYNC_HANDLER_IN_SYNC_CALL,
];

/// The code of a run that ended because a host callback failed and no more specific code applies.
pub const HOST_CALLBACK_FAILED: &str = "host_callback_failed";

/// The code of a blocking call that ended because a host handler answered with a pending awaitable
/// (a promise, coroutine or unfinished future): a blocking call serves its handlers synchronously, so
/// such a handler can never complete there (`ish_ffi_callback_reject_async`).
pub const ASYNC_HANDLER_IN_SYNC_CALL: &str = "async_handler_in_sync_call";

/// The failure report of a host handler that answered a blocking call with a pending awaitable.
pub fn async_handler_in_sync_call_report() -> String {
    serde_json::json!({
        "type": "AsyncHandlerInSyncCall",
        "message": "A host handler returned a pending awaitable during a blocking call; use the asynchronous form of the call for asynchronous handlers",
        "code": ASYNC_HANDLER_IN_SYNC_CALL,
    })
    .to_string()
}

/// The code of a cancelled call.
pub const STREAM_CANCELLED: &str = "stream_cancelled";

/// Whether a host tool failure with `code` ends the run.
pub fn is_fatal_tool_code(code: &str) -> bool {
    FATAL_TOOL_CODES.contains(&code) || code.starts_with("source_register_")
}

/// A failed host callback's report (see the module docs).
#[derive(Clone, Debug, PartialEq)]
pub struct HostError {
    /// The host error's message; never empty.
    pub message: String,
    /// The ISH error code the host error carries, if it is one of the SDK's typed errors.
    pub code: Option<String>,
    /// The typed error's details as a JSON object, if any (see the module docs for non-object
    /// details).
    pub details: Option<Map<String, Value>>,
    /// The failure ends the call whatever `tool_errors` says (see [`ends_call_mark`]).
    pub ends_call: bool,
}

/// The `ends_call` member of a report Rust itself words so that it ends the call. It is this process's own, so a host
/// that writes `ends_call` itself gains nothing by it.
pub fn ends_call_mark() -> &'static str {
    static MARK: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    MARK.get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
}

impl HostError {
    /// Parse a host failure text (callback failure markers are ignored).
    pub fn parse(text: &str) -> Self {
        let text = crate::callback_failure::strip(text);
        let trimmed = text.trim();
        if trimmed.starts_with('{') {
            if let Ok(Value::Object(mut object)) = serde_json::from_str::<Value>(trimmed) {
                let has_shape = object.get("message").is_some_and(Value::is_string)
                    || object.get("type").is_some_and(Value::is_string);
                if has_shape {
                    let message = match object.remove("message") {
                        Some(Value::String(message)) => message,
                        _ => String::new(),
                    };
                    let code = match object.remove("code") {
                        Some(Value::String(code)) if !code.is_empty() => Some(code),
                        _ => None,
                    };
                    let details = match object.remove("details") {
                        None | Some(Value::Null) => None,
                        Some(Value::Object(details)) => Some(details),
                        Some(other) => Some(Map::from_iter([("value".to_string(), other)])),
                    };
                    let message = if message.is_empty() {
                        "host callback failed".to_string()
                    } else {
                        message
                    };
                    let ends_call = code.as_deref() == Some(HOST_CALLBACK_FAILED)
                        && object.get("ends_call").and_then(Value::as_str)
                            == Some(ends_call_mark());
                    return Self {
                        message,
                        code,
                        details,
                        ends_call,
                    };
                }
            }
        }
        let message = if text.is_empty() {
            "host callback failed".to_string()
        } else {
            text.into_owned()
        };
        Self {
            message,
            code: None,
            details: None,
            ends_call: false,
        }
    }

    /// The approval text of an `approval_required` report: `Approval required: <reason>`
    /// (`details.reason`, else the message).
    pub fn approval_text(&self) -> String {
        let reason = self
            .details
            .as_ref()
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or(&self.message);
        approval_required_text(reason)
    }
}

/// The error text of a run or call that needs approval.
pub fn approval_required_text(reason: &str) -> String {
    format!("Approval required: {reason}")
}

/// What a failed host tool does to the run.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolFailure {
    /// The model sees this observation (already `Error executing tool '<name>': <message>`).
    Recoverable(String),
    /// The run ends with `code`, the error text `error` and `details` (a JSON object).
    Fatal {
        code: String,
        error: String,
        details: Map<String, Value>,
    },
}

/// The text the model sees for a failed tool (also the error of a run that raises it).
pub fn tool_failure_text(tool: &str, message: &str) -> String {
    format!("Error executing tool '{tool}': {message}")
}

/// Classify the failure `error` of host tool `tool` (see the module docs). `raise` is the run's
/// `tool_errors: "raise"`.
pub fn classify_tool_failure(tool: &str, error: &HostError, raise: bool) -> ToolFailure {
    // details are a typed error's: a report without a code has none to hand on
    let mut details = error
        .code
        .as_ref()
        .and(error.details.clone())
        .unwrap_or_default();
    match error.code.as_deref() {
        _ if error.ends_call => {
            details
                .entry("message")
                .or_insert_with(|| Value::String(error.message.clone()));
            ToolFailure::Fatal {
                code: HOST_CALLBACK_FAILED.into(),
                error: error.message.clone(),
                details,
            }
        }
        Some("approval_required") => {
            details
                .entry("kind")
                .or_insert_with(|| Value::String("approval_required".into()));
            ToolFailure::Fatal {
                code: "approval_required".into(),
                error: error.approval_text(),
                details,
            }
        }
        Some(code) if is_fatal_tool_code(code) => {
            details
                .entry("message")
                .or_insert_with(|| Value::String(error.message.clone()));
            ToolFailure::Fatal {
                code: code.to_string(),
                error: error.message.clone(),
                details,
            }
        }
        _ if raise => {
            let text = tool_failure_text(tool, &error.message);
            details
                .entry("message")
                .or_insert_with(|| Value::String(error.message.clone()));
            ToolFailure::Fatal {
                code: HOST_CALLBACK_FAILED.into(),
                error: text,
                details,
            }
        }
        _ => ToolFailure::Recoverable(tool_failure_text(tool, &error.message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_empty_or_missing_code_is_the_same_absent_code() {
        let missing = HostError::parse(r#"{"type":"E","message":"m"}"#);
        for report in [
            r#"{"type":"E","message":"m","code":""}"#,
            r#"{"type":"E","message":"m","code":null}"#,
            r#"{"type":"E","message":"m","code":7}"#,
        ] {
            assert_eq!(HostError::parse(report), missing, "{report}");
        }
        assert_eq!(missing.code, None);
        // The details of a code-less report are not read as a typed error's.
        let empty_with_details =
            HostError::parse(r#"{"type":"E","message":"m","code":"","details":{"a":1}}"#);
        assert_eq!(empty_with_details.code, None);
        let ToolFailure::Fatal { details, .. } =
            classify_tool_failure("t", &empty_with_details, true)
        else {
            panic!("a raised failure ends the run");
        };
        assert_eq!(Value::Object(details), json!({"message": "m"}));
    }

    #[test]
    fn parses_the_structured_report_and_plain_text() {
        let parsed = HostError::parse(
            r#"{"type":"ApprovalRequiredError","message":"m","code":"approval_required","details":{"reason":"needs sign-off"}}"#,
        );
        assert_eq!(parsed.message, "m");
        assert_eq!(parsed.code.as_deref(), Some("approval_required"));
        assert_eq!(parsed.approval_text(), "Approval required: needs sign-off");
        let plain = HostError::parse("ValueError: boom");
        assert_eq!(
            plain,
            HostError {
                message: "ValueError: boom".into(),
                code: None,
                details: None,
                ends_call: false,
            }
        );
        // JSON that is not a failure report is plain text.
        assert_eq!(HostError::parse(r#"{"a":1}"#).message, r#"{"a":1}"#);
        assert_eq!(HostError::parse("").message, "host callback failed");
        // A report without a message does not surface its class name.
        assert_eq!(
            HostError::parse(r#"{"type":"KeyError"}"#).message,
            "host callback failed"
        );
        assert_eq!(
            HostError::parse(r#"{"type":"KeyError","message":""}"#).message,
            "host callback failed"
        );
        // Callback failure markers never reach the message.
        let tagged = crate::callback_failure::tag(7, r#"{"type":"E","message":"x"}"#);
        assert_eq!(HostError::parse(&tagged).message, "x");
    }

    #[test]
    fn details_may_be_any_json_and_reach_the_envelope_as_an_object() {
        let report = |details: Value| {
            HostError::parse(
                &json!({"type": "HostError", "message": "m", "code": "approval_required",
                        "details": details})
                .to_string(),
            )
        };
        assert_eq!(
            report(json!({"reason": "r"})).details,
            Some(Map::from_iter([("reason".to_string(), json!("r"))]))
        );
        for value in [
            json!([1, 2]),
            json!("text"),
            json!(7),
            json!(true),
            json!(0),
        ] {
            assert_eq!(
                report(value.clone()).details,
                Some(Map::from_iter([("value".to_string(), value)]))
            );
        }
        // Absent and null details are none; the code is kept either way.
        assert_eq!(report(Value::Null).details, None);
        assert_eq!(
            report(Value::Null).code.as_deref(),
            Some("approval_required")
        );
        let bare = HostError::parse(r#"{"type":"HostError","message":"m","code":"x_y"}"#);
        assert_eq!(bare.details, None);
        // A non-string code is ignored.
        assert_eq!(
            HostError::parse(r#"{"type":"HostError","message":"m","code":7}"#).code,
            None
        );
        // The class name is not read: any `type` gives the same parse.
        assert_eq!(
            HostError::parse(r#"{"type":"ValueError","message":"m"}"#),
            HostError::parse(r#"{"type":"HostError","message":"m"}"#)
        );
        // A tool failure with array details carries them wrapped.
        let ToolFailure::Fatal { details, .. } =
            classify_tool_failure("t", &report(json!([1])), false)
        else {
            panic!("approval is fatal");
        };
        assert_eq!(details["value"], json!([1]));
    }

    #[test]
    fn classifies_tool_failures() {
        let plain =
            HostError::parse(r#"{"type":"ValueError","message":"conformance tool failure"}"#);
        assert_eq!(
            classify_tool_failure("failing_lookup", &plain, false),
            ToolFailure::Recoverable(
                "Error executing tool 'failing_lookup': conformance tool failure".into()
            )
        );
        // Python class names are not markers.
        let named = HostError::parse("PermissionError: FatalPythonError ApprovalRequired");
        assert!(matches!(
            classify_tool_failure("t", &named, false),
            ToolFailure::Recoverable(_)
        ));
        let ToolFailure::Fatal { code, error, .. } = classify_tool_failure("t", &plain, true)
        else {
            panic!("raise is fatal");
        };
        assert_eq!(code, HOST_CALLBACK_FAILED);
        assert_eq!(error, "Error executing tool 't': conformance tool failure");
        let approval = HostError::parse(
            &json!({"type": "ApprovalRequiredError", "message": "x", "code": "approval_required",
                    "details": {"reason": "needs sign-off"}})
            .to_string(),
        );
        for raise in [false, true] {
            let ToolFailure::Fatal {
                code,
                error,
                details,
            } = classify_tool_failure("t", &approval, raise)
            else {
                panic!("approval is fatal");
            };
            assert_eq!(code, "approval_required");
            assert_eq!(error, "Approval required: needs sign-off");
            assert_eq!(
                Value::Object(details),
                json!({"reason": "needs sign-off", "kind": "approval_required"})
            );
        }
        for code in FATAL_TOOL_CODES
            .iter()
            .copied()
            .chain(["source_register_missing"])
        {
            let error = HostError::parse(
                &json!({"type": "E", "message": "stop", "code": code}).to_string(),
            );
            let ToolFailure::Fatal { code: got, .. } = classify_tool_failure("t", &error, false)
            else {
                panic!("{code} is fatal");
            };
            assert_eq!(got, code);
        }
        // A typed error outside the fatal set is shown to the model.
        let blob = HostError::parse(
            r#"{"type":"BlobNotFoundError","message":"gone","code":"blob_not_found"}"#,
        );
        assert_eq!(
            classify_tool_failure("t", &blob, false),
            ToolFailure::Recoverable("Error executing tool 't': gone".into())
        );
    }
}
