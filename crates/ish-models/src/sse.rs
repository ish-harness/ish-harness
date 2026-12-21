//! An incremental server-sent-events decoder for streamed model replies.

/// One decoded event: the `event:` name (empty when none) and its joined `data:` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// Feeds on network chunks (which may split lines and UTF-8 characters) and yields events.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    event: String,
    data: Vec<String>,
    max_line_bytes: usize,
}

fn line_too_long(max_line_bytes: usize) -> String {
    format!("SSE line exceeded maximum buffer size ({max_line_bytes} bytes)")
}

impl SseDecoder {
    pub fn new(max_line_bytes: usize) -> Self {
        Self {
            max_line_bytes,
            ..Self::default()
        }
    }

    /// Add a network chunk and return the events it completed.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, String> {
        let mut events = Vec::new();
        let mut remaining = chunk;
        while !remaining.is_empty() {
            let newline = remaining.iter().position(|byte| *byte == b'\n');
            let take = newline.map_or(remaining.len(), |index| index + 1);
            let line_bytes = newline.unwrap_or(take);
            if self.buffer.len().saturating_add(line_bytes) > self.max_line_bytes {
                return Err(line_too_long(self.max_line_bytes));
            }
            self.buffer.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if newline.is_some() {
                self.take_line(&mut events)?;
            }
        }
        Ok(events)
    }

    /// The stream ended: flush a final line and event that had no trailing blank line.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, String> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            self.buffer.push(b'\n');
            self.take_line(&mut events)?;
        }
        self.dispatch(&mut events);
        Ok(events)
    }

    fn take_line(&mut self, events: &mut Vec<SseEvent>) -> Result<(), String> {
        let bytes = std::mem::take(&mut self.buffer);
        let line = String::from_utf8(bytes)
            .map_err(|error| format!("Model stream contains invalid UTF-8: {error}"))?;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            self.dispatch(events);
        } else if line.starts_with(':') {
            // comment
        } else if let Some(value) = line.strip_prefix("event:") {
            self.event = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("data:") {
            self.data
                .push(value.strip_prefix(' ').unwrap_or(value).to_string());
        }
        Ok(())
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        if self.data.is_empty() {
            self.event.clear();
            return;
        }
        events.push(SseEvent {
            event: std::mem::take(&mut self.event),
            data: std::mem::take(&mut self.data).join("\n"),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::SseDecoder;
    use crate::transport::DEFAULT_SSE_MAX_LINE_BYTES;

    #[test]
    fn utf8_codepoint_split_across_network_chunks_is_preserved() {
        let mut decoder = SseDecoder::new(DEFAULT_SSE_MAX_LINE_BYTES);
        let mut events = decoder.push(b"event: message\ndata: caf\xc3").unwrap();
        events.extend(decoder.push(b"\xa9\n\n").unwrap());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "message");
        assert_eq!(events[0].data, "café");
    }

    #[test]
    fn oversized_sse_line_is_rejected_before_newline() {
        let mut decoder = SseDecoder::new(DEFAULT_SSE_MAX_LINE_BYTES);
        let error = decoder
            .push(&vec![b'x'; DEFAULT_SSE_MAX_LINE_BYTES + 1])
            .unwrap_err();
        assert_eq!(error, super::line_too_long(DEFAULT_SSE_MAX_LINE_BYTES));
    }

    #[test]
    fn a_configured_line_limit_replaces_the_default() {
        let mut decoder = SseDecoder::new(8);
        let error = decoder.push(b"data: 0123456789\n").unwrap_err();
        assert_eq!(error, super::line_too_long(8));
    }

    #[test]
    fn event_names_reset_between_events_and_data_lines_join() {
        let mut decoder = SseDecoder::new(1024);
        let events = decoder
            .push(b"event: a\ndata: 1\ndata: 2\n\ndata: 3\n\n: comment\n\n")
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            (events[0].event.as_str(), events[0].data.as_str()),
            ("a", "1\n2")
        );
        assert_eq!(
            (events[1].event.as_str(), events[1].data.as_str()),
            ("", "3")
        );
    }

    #[test]
    fn a_final_event_without_a_blank_line_is_flushed_at_the_end() {
        let mut decoder = SseDecoder::new(1024);
        assert!(decoder.push(b"data: tail").unwrap().is_empty());
        let events = decoder.finish().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "tail");
    }
}
