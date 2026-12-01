use serde_json::Value;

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
        "lookup_error" => (404, serde_json::json!({"error":error()})),
        "not_configured" => (501, serde_json::json!({"error":error()})),
        "server_error" | "resume_error" => (500, serde_json::json!({"error":error()})),
        _ => return Err(format!("Unknown HTTP response outcome '{outcome}'")),
    };
    let reason_phrase = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Error",
    };
    let body = format_json_response_body(&data)?;
    Ok(serde_json::json!({
        "status": status,
        "reason_phrase": reason_phrase,
        "data": data,
        "body": body,
        "content_type": "application/json; charset=utf-8",
        "connection": "close"
    }))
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
    let content_type = match format {
        "sse" => "text/event-stream",
        "ndjson" => "application/x-ndjson",
        _ => return Err(format!("Unsupported stream format '{format}'")),
    };
    Ok(serde_json::json!({
        "status": 200,
        "reason_phrase": "OK",
        "content_type": content_type,
        "cache_control": "no-cache",
        "connection": "keep-alive"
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

/// Encode one JSON payload as a Server-Sent Events record.
pub fn format_sse_frame(event_type: Option<&str>, data: &Value) -> Result<String, String> {
    if let Some(event_type) = event_type {
        if event_type.is_empty()
            || event_type
                .chars()
                .any(|character| matches!(character, '\r' | '\n' | '\0'))
        {
            return Err(
                "SSE event type must be non-empty and contain no line breaks or NUL".into(),
            );
        }
    }
    let serialized = serde_json::to_string(data)
        .map_err(|error| format!("Could not serialize SSE data: {error}"))?;
    let mut frame = String::new();
    if let Some(event_type) = event_type {
        frame.push_str("event: ");
        frame.push_str(event_type);
        frame.push('\n');
    }
    frame.push_str("data: ");
    frame.push_str(&serialized);
    frame.push_str("\n\n");
    Ok(frame)
}

/// Encode an SSE comment record, used as a connection keepalive.
pub fn format_sse_comment(comment: &str) -> String {
    let mut frame = String::new();
    for line in comment.lines() {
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

/// Serialize a JSON HTTP response body using the shared Rust JSON encoder.
pub fn format_json_response_body(data: &Value) -> Result<String, String> {
    serde_json::to_string(data)
        .map_err(|error| format!("Could not serialize HTTP response: {error}"))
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

fn encode_path_segment(value: &str) -> String {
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
        format_stream_record, response_plan, response_plan_for_status, stream_plan,
        webhook_approval_base,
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
        ] {
            assert_eq!(
                response_plan(outcome, &json!({"error":"no", "path":"/x"})).unwrap()["status"],
                status
            );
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
            r#"{"resume_url":"https://example.test/v1/approvals/s%20a%2Fx","snapshot_id":"s a/x","status":"approval_required"}"#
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
            "{\"error\":\"failed\",\"event\":\"error\"}\n"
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
}
