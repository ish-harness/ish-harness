//! HTTP wire formatters shared by ish-core's per-agent HTTP adapter and the
//! `ish-server` control plane, so both encode SSE records and JSON bodies the
//! same way.

use serde_json::Value;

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

/// Serialize a JSON HTTP response body using the shared Rust JSON encoder.
pub fn format_json_response_body(data: &Value) -> Result<String, String> {
    serde_json::to_string(data)
        .map_err(|error| format!("Could not serialize HTTP response: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sse_frame_has_event_and_data_lines() {
        assert_eq!(
            format_sse_frame(Some("token"), &json!({"a": 1})).unwrap(),
            "event: token\ndata: {\"a\":1}\n\n"
        );
        assert_eq!(
            format_sse_frame(None, &json!("x")).unwrap(),
            "data: \"x\"\n\n"
        );
        assert!(format_sse_frame(Some(""), &json!(1)).is_err());
        assert!(format_sse_frame(Some("a\nb"), &json!(1)).is_err());
    }

    #[test]
    fn json_body_is_compact() {
        assert_eq!(
            format_json_response_body(&json!({"ok": true})).unwrap(),
            "{\"ok\":true}"
        );
    }
}
