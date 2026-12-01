use futures::StreamExt;
use reqwest::Response;

const MAX_SSE_BUFFER_BYTES: usize = 16 * 1024 * 1024;
const MAX_SSE_BUFFER_ERROR: &str = "SSE line exceeded maximum buffer size (16 MiB)";

/// Parses an SSE stream from an HTTP response, calling `on_event(event_name, data)`
/// for each complete data chunk.
pub(super) async fn for_each_sse_event<F, E>(response: Response, mut on_event: F) -> Result<(), E>
where
    F: FnMut(&str, &str) -> Result<(), E>,
    E: From<String>,
{
    let mut bytes = response.bytes_stream();
    let mut buffer = Vec::new();
    let mut sse_event = String::new();

    while let Some(chunk) = bytes.next().await {
        let chunk = chunk.map_err(|e| format!("Model stream error: {e}"))?;
        let mut remaining = chunk.as_ref();
        while !remaining.is_empty() {
            let newline = remaining.iter().position(|byte| *byte == b'\n');
            let append_len = newline.map_or(remaining.len(), |index| index + 1);
            let line_bytes = newline.unwrap_or(append_len);
            if buffer.len().saturating_add(line_bytes) > MAX_SSE_BUFFER_BYTES {
                return Err(MAX_SSE_BUFFER_ERROR.to_string().into());
            }
            buffer.extend_from_slice(&remaining[..append_len]);
            consume_lines(&mut buffer, &mut sse_event, &mut on_event)?;
            remaining = &remaining[append_len..];
        }
    }
    if !buffer.is_empty() {
        buffer.push(b'\n');
        consume_lines(&mut buffer, &mut sse_event, &mut on_event)?;
    }
    Ok(())
}

fn consume_lines<F, E>(
    buffer: &mut Vec<u8>,
    sse_event: &mut String,
    on_event: &mut F,
) -> Result<(), E>
where
    F: FnMut(&str, &str) -> Result<(), E>,
    E: From<String>,
{
    while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
        if newline > MAX_SSE_BUFFER_BYTES {
            return Err(MAX_SSE_BUFFER_ERROR.to_string().into());
        }
        let line = String::from_utf8(buffer.drain(..=newline).collect())
            .map_err(|error| format!("Model stream contains invalid UTF-8: {error}"))?;
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(event) = line.strip_prefix("event:") {
            *sse_event = event.trim().to_string();
            continue;
        }
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        on_event(sse_event, data)?;
    }
    if buffer.len() > MAX_SSE_BUFFER_BYTES {
        return Err(MAX_SSE_BUFFER_ERROR.to_string().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{consume_lines, MAX_SSE_BUFFER_BYTES, MAX_SSE_BUFFER_ERROR};

    #[test]
    fn utf8_codepoint_split_across_network_chunks_is_preserved() {
        let mut buffer = b"event: message\ndata: caf\xc3".to_vec();
        let mut event = String::new();
        let mut observed = Vec::new();
        consume_lines(&mut buffer, &mut event, &mut |name, data| {
            observed.push((name.to_string(), data.to_string()));
            Ok::<_, String>(())
        })
        .unwrap();
        buffer.extend_from_slice(b"\xa9\n");
        consume_lines(&mut buffer, &mut event, &mut |name, data| {
            observed.push((name.to_string(), data.to_string()));
            Ok::<_, String>(())
        })
        .unwrap();
        assert_eq!(observed, [("message".to_string(), "café".to_string())]);
    }

    #[test]
    fn oversized_sse_line_is_rejected_before_newline() {
        let mut buffer = vec![b'x'; MAX_SSE_BUFFER_BYTES + 1];
        let mut event = String::new();
        let error =
            consume_lines(&mut buffer, &mut event, &mut |_, _| Ok::<_, String>(())).unwrap_err();
        assert_eq!(error, MAX_SSE_BUFFER_ERROR);
    }
}
