use serde_json::Value;

/// The SSE and JSON body formatters live in `ish-data-plane` so the `ish-server` control plane
/// shares them without depending on ish-core.
pub use ish_data_plane::http_wire::{format_json_response_body, format_sse_frame};

/// Build the canonical JSON response for the shared Agent HTTP adapter.
/// Host SDKs only apply the resulting status and bytes to their native server.
pub fn response_plan(outcome: &str, args: &Value) -> Result<Value, String> {
    let error = || {
        args.get("error")
            .and_then(Value::as_str)
            .unwrap_or("Request failed")
            .to_string()
    };
    let (status, data) = match outcome {
        "ok" => (200, args.get("data").cloned().unwrap_or(Value::Null)),
        "health" => (200, serde_json::json!({"status":"ok"})),
        "approval_required" => {
            let mut body = serde_json::Map::new();
            body.insert("status".into(), Value::String("approval_required".into()));
            for key in ["snapshot_id", "reason", "action"] {
                if let Some(value) = args.get(key) {
                    body.insert(key.into(), value.clone());
                }
            }
            if let Some(url) = approval_resume_url(args) {
                body.insert("resume_url".into(), Value::String(url));
            }
            (202, Value::Object(body))
        }
        "unauthorized" => (401, serde_json::json!({"error":"Unauthorized"})),
        "bad_request" => (400, serde_json::json!({"error":error()})),
        "timeout" => (408, serde_json::json!({"error":"Request timed out"})),
        "request_too_large" => (413, serde_json::json!({"error":"Request body too large"})),
        "not_found" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("/");
            (
                404,
                serde_json::json!({"error":format!("Path '{path}' not found")}),
            )
        }
        "method_not_allowed" => (405, serde_json::json!({"error":"Method not allowed"})),
        "lookup_error" => (404, serde_json::json!({"error":error()})),
        "not_configured" => (501, serde_json::json!({"error":error()})),
        "server_error" | "resume_error" => (500, serde_json::json!({"error":error()})),
        // A failure of the host itself (an exception in its handler or I/O). The body is fixed:
        // no host exception text reaches the client.
        "internal_error" => (500, serde_json::json!({"error":"internal server error"})),
        // The request was cancelled before it completed.
        "cancelled" => (503, serde_json::json!({"error":"Request cancelled"})),
        // The per-request handler deadline (`handler_timeout_ms`) expired.
        "handler_timeout" => (
            504,
            serde_json::json!({"error":"Request handler timed out"}),
        ),
        _ => return Err(format!("Unknown HTTP response outcome '{outcome}'")),
    };
    let reason_phrase = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    let body = format_json_response_body(&data)?;
    let mut plan = serde_json::json!({
        "status": status,
        "reason_phrase": reason_phrase,
        "data": data,
        "body": body,
        "content_type": "application/json; charset=utf-8",
        "connection": "close"
    });
    if let Some(allow) = args.get("allow").filter(|_| status == 405) {
        plan["allow"] = allow.clone();
    }
    Ok(plan)
}

/// Convert an HTTP status and payload into the shared response plan.
/// This is for host adapters that already received the status from a Rust
/// policy operation; it centralizes the status-specific response contract.
pub fn response_plan_for_status(status: i64, data: &Value) -> Result<Value, String> {
    let mut args = serde_json::Map::new();
    match status {
        200 => {
            args.insert("data".into(), data.clone());
            response_plan("ok", &Value::Object(args))
        }
        202 => {
            for key in [
                "snapshot_id",
                "reason",
                "action",
                "resume_url",
                "public_base_url",
            ] {
                if let Some(value) = data.get(key) {
                    args.insert(key.into(), value.clone());
                }
            }
            response_plan("approval_required", &Value::Object(args))
        }
        400 => {
            args.insert(
                "error".into(),
                data.get("error").cloned().unwrap_or(Value::Null),
            );
            response_plan("bad_request", &Value::Object(args))
        }
        401 => response_plan("unauthorized", &Value::Object(args)),
        404 => {
            if let Some(path) = data.get("path").and_then(Value::as_str) {
                args.insert("path".into(), Value::String(path.to_string()));
                return response_plan("not_found", &Value::Object(args));
            }
            args.insert(
                "error".into(),
                data.get("error").cloned().unwrap_or(Value::Null),
            );
            response_plan("lookup_error", &Value::Object(args))
        }
        408 => response_plan("timeout", &Value::Object(args)),
        413 => response_plan("request_too_large", &Value::Object(args)),
        500 => {
            args.insert(
                "error".into(),
                data.get("error").cloned().unwrap_or(Value::Null),
            );
            response_plan("server_error", &Value::Object(args))
        }
        501 => {
            args.insert(
                "error".into(),
                data.get("error").cloned().unwrap_or(Value::Null),
            );
            response_plan("not_configured", &Value::Object(args))
        }
        _ => Err(format!("Unsupported HTTP response status {status}")),
    }
}

/// Return the shared headers and status for a streaming Agent HTTP response.
/// Native HTTP runtimes remain responsible for protocol framing such as
/// Content-Length or chunked transfer encoding.
pub fn stream_plan(format: &str) -> Result<Value, String> {
    // An SSE body has no length and no chunked framing: it ends when the connection closes, so
    // the head says so. NDJSON is chunked and the connection stays open.
    let (content_type, connection) = match format {
        "sse" => ("text/event-stream", "close"),
        "ndjson" => ("application/x-ndjson", "keep-alive"),
        _ => return Err(format!("Unsupported stream format '{format}'")),
    };
    Ok(serde_json::json!({
        "status": 200,
        "reason_phrase": "OK",
        "content_type": content_type,
        "cache_control": "no-cache",
        "connection": connection
    }))
}

/// Serialize one stream item consistently as SSE or newline-delimited JSON.
pub fn format_stream_record(
    format: &str,
    event_type: Option<&str>,
    event_source: Option<&str>,
    data: &Value,
    comment: Option<&str>,
) -> Result<String, String> {
    match format {
        "sse" => match comment {
            Some(comment) if event_type.is_none() && event_source.is_none() => {
                Ok(format_sse_comment(comment))
            }
            Some(_) => Err("SSE keepalive comment cannot include an event type".into()),
            None if event_source == Some("stream_event") => {
                let (name, payload) = stream_event_sse(data)?;
                format_sse_frame(event_type.or(Some(name.as_str())), &payload)
            }
            None => {
                let inferred_type = match event_source {
                    Some("agent") => data.get("event_type").and_then(Value::as_str),
                    Some("error") => Some("error"),
                    Some("bus") => Some(
                        data.get("topic")
                            .and_then(Value::as_str)
                            .filter(|topic| !topic.is_empty())
                            .unwrap_or("event"),
                    ),
                    Some(other) => return Err(format!("Unsupported SSE event source '{other}'")),
                    None => None,
                };
                format_sse_frame(event_type.or(inferred_type), data)
            }
        },
        "ndjson" => {
            if comment.is_some()
                || event_type.is_some()
                || event_source.is_some_and(|source| source != "error")
            {
                return Err("NDJSON records do not support event types or comments".into());
            }
            let record_data = if event_source == Some("error") {
                let error = data
                    .get("error")
                    .and_then(Value::as_str)
                    .ok_or("Stream error data requires a string 'error'")?;
                serde_json::json!({"event":"error", "error":error})
            } else {
                data.clone()
            };
            let mut record = format_json_response_body(&record_data)?;
            record.push('\n');
            Ok(record)
        }
        _ => Err(format!("Unsupported stream format '{format}'")),
    }
}

/// The SSE shape of an agent `StreamEvent` (the 0.1.2 `StreamEvent.to_sse`): the event name is
/// its `event_type` and the data is `{"event", "data"}` plus each of `event_id`, `trace_id`,
/// `session_id`, `sequence` and `tool_call_id` that is set.
pub fn stream_event_sse(event: &Value) -> Result<(String, Value), String> {
    let event_type = event
        .get("event_type")
        .and_then(Value::as_str)
        .ok_or("A stream event requires a string event_type")?;
    let mut payload = serde_json::Map::new();
    payload.insert("event".into(), Value::String(event_type.to_owned()));
    payload.insert(
        "data".into(),
        event.get("data").cloned().unwrap_or(Value::Null),
    );
    for field in [
        "event_id",
        "trace_id",
        "session_id",
        "sequence",
        "tool_call_id",
        "attempt",
    ] {
        if let Some(value) = event.get(field).filter(|value| !value.is_null()) {
            payload.insert(field.into(), value.clone());
        }
    }
    Ok((event_type.to_owned(), Value::Object(payload)))
}

/// Encode an SSE comment record, used as a connection keepalive.
pub fn format_sse_comment(comment: &str) -> String {
    let mut frame = String::new();
    // A client ends a line at CRLF, CR and LF alike, so each of them starts a comment line of its own.
    let comment = comment.replace("\r\n", "\n");
    for line in comment.split_terminator(['\r', '\n']) {
        frame.push_str(": ");
        frame.push_str(line);
        frame.push('\n');
    }
    if comment.is_empty() {
        frame.push_str(":\n");
    }
    frame.push('\n');
    frame
}

/// The full HTTP/1.1 response text of a response plan (status line, headers, JSON body).
pub fn response_text(plan: &Value) -> String {
    let body = plan["body"].as_str().unwrap_or("");
    format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n{body}",
        plan["status"],
        plan["reason_phrase"].as_str().unwrap_or(""),
        plan["content_type"].as_str().unwrap_or(""),
        body.len(),
        plan["connection"].as_str().unwrap_or(""),
    )
}

/// The response head of a stream (its `stream_plan`), with chunked transfer coding when `chunked`.
pub(crate) fn stream_head(plan: &Value, chunked: bool) -> String {
    format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nCache-Control: {}\r\nConnection: {}\r\n{}\r\n",
        plan["status"],
        plan["reason_phrase"].as_str().unwrap_or(""),
        plan["content_type"].as_str().unwrap_or(""),
        plan["cache_control"].as_str().unwrap_or(""),
        plan["connection"].as_str().unwrap_or(""),
        if chunked {
            "Transfer-Encoding: chunked\r\n"
        } else {
            ""
        },
    )
}

/// One HTTP/1.1 chunk of transfer-coded data.
pub fn http_chunk(data: &str) -> String {
    format!("{:x}\r\n{data}\r\n", data.len())
}

pub(crate) fn webhook_approval_base(args: &Value) -> String {
    let base = args
        .get("public_base_url")
        .and_then(Value::as_str)
        .map(|value| value.trim_end_matches('/'))
        .filter(|value| !value.is_empty());
    if let Some(base) = base {
        return base.to_string();
    }
    let host = args
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("127.0.0.1");
    let port = args.get("port").and_then(Value::as_u64).unwrap_or(8000);
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

fn approval_resume_url(args: &Value) -> Option<String> {
    if let Some(url) = args.get("resume_url").and_then(Value::as_str) {
        return Some(url.to_string());
    }
    let snapshot_id = args.get("snapshot_id").and_then(Value::as_str)?;
    let base = args
        .get("public_base_url")
        .and_then(Value::as_str)
        .map(|value| value.trim_end_matches('/'))
        .filter(|value| !value.is_empty())
        .unwrap_or("");
    Some(format!(
        "{base}/v1/approvals/{}",
        encode_path_segment(snapshot_id)
    ))
}

pub(crate) fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::{
        format_sse_comment, format_stream_record, response_plan, response_plan_for_status,
        stream_plan, webhook_approval_base,
    };
    use serde_json::json;

    #[test]
    fn response_plan_maps_shared_outcomes() {
        let success = response_plan("ok", &json!({"data":{"answer":42}})).unwrap();
        assert_eq!(success["status"], 200);
        assert_eq!(success["reason_phrase"], "OK");
        assert_eq!(success["connection"], "close");
        assert_eq!(success["body"], r#"{"answer":42}"#);

        let approval = response_plan(
            "approval_required",
            &json!({"snapshot_id":"s1", "reason":"review", "action":{"tool":"write"}}),
        )
        .unwrap();
        assert_eq!(approval["status"], 202);
        assert_eq!(approval["data"]["status"], "approval_required");
        assert_eq!(approval["data"]["snapshot_id"], "s1");

        for (outcome, status) in [
            ("unauthorized", 401),
            ("bad_request", 400),
            ("timeout", 408),
            ("request_too_large", 413),
            ("not_found", 404),
            ("lookup_error", 404),
            ("not_configured", 501),
            ("server_error", 500),
            ("resume_error", 500),
            ("internal_error", 500),
            ("cancelled", 503),
            ("handler_timeout", 504),
        ] {
            assert_eq!(
                response_plan(outcome, &json!({"error":"no", "path":"/x"})).unwrap()["status"],
                status
            );
        }
        // The host-failure outcomes never echo caller-supplied error text.
        for outcome in ["internal_error", "cancelled", "handler_timeout"] {
            let plan = response_plan(outcome, &json!({"error":"secret stack trace"})).unwrap();
            assert!(!plan["body"].as_str().unwrap().contains("secret"), "{plan}");
        }
        assert!(response_plan("unknown", &json!({})).is_err());
        assert_eq!(
            response_plan("health", &json!({})).unwrap()["body"],
            r#"{"status":"ok"}"#
        );

        let status_approval = response_plan_for_status(
            202,
            &json!({"snapshot_id":"s2","reason":"confirm","action":{"tool":"send"},"resume_url":"/resume/s2"}),
        )
        .unwrap();
        assert_eq!(status_approval["status"], 202);
        assert_eq!(status_approval["data"]["snapshot_id"], "s2");
        let default_approval = response_plan(
            "approval_required",
            &json!({"snapshot_id":"s a/x","public_base_url":"https://example.test/"}),
        )
        .unwrap();
        assert_eq!(
            default_approval["body"],
            r#"{"status":"approval_required","snapshot_id":"s a/x","resume_url":"https://example.test/v1/approvals/s%20a%2Fx"}"#
        );
        let unauthorized = response_plan_for_status(401, &json!({"error":"ignored"})).unwrap();
        assert_eq!(unauthorized["data"]["error"], "Unauthorized");
        let status_ok_payload =
            response_plan_for_status(200, &json!({"status":"ok","answer":42})).unwrap();
        assert_eq!(status_ok_payload["data"]["status"], "ok");
        assert_eq!(status_ok_payload["data"]["answer"], 42);
        let not_found = response_plan_for_status(404, &json!({"path":"/missing"})).unwrap();
        assert_eq!(not_found["data"]["error"], "Path '/missing' not found");
        assert!(response_plan_for_status(418, &json!({})).is_err());
    }

    #[test]
    fn webhook_approval_base_uses_rust_defaulting_and_trimming() {
        assert_eq!(
            webhook_approval_base(
                &serde_json::json!({"public_base_url":"https://example.test/agent///"})
            ),
            "https://example.test/agent"
        );
        assert_eq!(
            webhook_approval_base(
                &serde_json::json!({"public_base_url":"", "host":"::1", "port":4312})
            ),
            "http://[::1]:4312"
        );
    }

    #[test]
    fn stream_record_frames_a_stream_event_in_its_sse_shape() {
        let event = json!({"event_type": "tool_call", "data": {"name": "x"}, "event_id": null,
            "trace_id": "t", "session_id": "s", "sequence": 0, "tool_call_id": "c", "extra": 1});
        assert_eq!(
            format_stream_record("sse", None, Some("stream_event"), &event, None).unwrap(),
            "event: tool_call\ndata: {\"event\":\"tool_call\",\"data\":{\"name\":\"x\"},\"trace_id\":\"t\",\"session_id\":\"s\",\"sequence\":0,\"tool_call_id\":\"c\"}\n\n"
        );
        assert!(format_stream_record("sse", None, Some("stream_event"), &json!({}), None).is_err());
        assert!(format_stream_record("ndjson", None, Some("stream_event"), &event, None).is_err());
    }

    #[test]
    fn stream_record_formats_sse_and_ndjson() {
        assert_eq!(
            stream_plan("sse").unwrap()["content_type"],
            "text/event-stream"
        );
        assert_eq!(
            stream_plan("ndjson").unwrap()["content_type"],
            "application/x-ndjson"
        );
        assert!(stream_plan("xml").is_err());
        assert_eq!(
            format_stream_record("sse", Some("token"), None, &json!({"text":"hi"}), None).unwrap(),
            "event: token\ndata: {\"text\":\"hi\"}\n\n"
        );
        assert_eq!(
            format_stream_record("ndjson", None, None, &json!({"text":"hi"}), None).unwrap(),
            "{\"text\":\"hi\"}\n"
        );
        assert_eq!(
            format_stream_record("sse", None, Some("error"), &json!({"error":"failed"}), None,)
                .unwrap(),
            "event: error\ndata: {\"error\":\"failed\"}\n\n"
        );
        assert_eq!(
            format_stream_record(
                "ndjson",
                None,
                Some("error"),
                &json!({"error":"failed"}),
                None,
            )
            .unwrap(),
            "{\"event\":\"error\",\"error\":\"failed\"}\n"
        );
        assert_eq!(
            format_stream_record("sse", None, None, &json!(null), Some("keepalive")).unwrap(),
            ": keepalive\n\n"
        );
        assert!(format_stream_record("ndjson", Some("token"), None, &json!(null), None).is_err());
        assert_eq!(
            format_stream_record(
                "sse",
                None,
                Some("bus"),
                &json!({"topic":"inventory.updated"}),
                None
            )
            .unwrap(),
            "event: inventory.updated\ndata: {\"topic\":\"inventory.updated\"}\n\n"
        );
    }

    #[test]
    fn every_line_end_of_a_comment_starts_a_comment_line() {
        for comment in [
            "a\nevent: x",
            "a\revent: x",
            "a\r\nevent: x",
            "a\revent: x\r",
        ] {
            assert_eq!(
                format_sse_comment(comment),
                ": a\n: event: x\n\n",
                "{comment:?}"
            );
        }
        assert_eq!(format_sse_comment("a\r\rb"), ": a\n: \n: b\n\n");
        assert_eq!(format_sse_comment(""), ":\n\n");
    }
}
