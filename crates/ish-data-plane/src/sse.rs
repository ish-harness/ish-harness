//! The one incremental `text/event-stream` decoder of the workspace: streamed model replies
//! (ish-models) and MCP's Streamable HTTP transport (ish-caps) both read their events with it.
//!
//! Lines end at `\r\n`, `\n` or a bare `\r`, as the event-stream format defines, also when a
//! network chunk splits the `\r\n` pair or a UTF-8 character. A leading byte order mark is
//! dropped, and a line without a colon is a field whose value is empty (a bare `data` line adds
//! an empty data line).

/// One decoded event: the `event:` name (empty when none) and its joined `data:` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// Why the stream cannot be read on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseError {
    /// One line is longer than the decoder's line limit (bytes).
    LineTooLong(usize),
    /// The event being read (its data so far and the current line) exceeds the event limit.
    EventTooLarge(usize),
    /// A line is not UTF-8.
    InvalidUtf8(String),
}

impl std::fmt::Display for SseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LineTooLong(limit) => {
                write!(
                    formatter,
                    "SSE line exceeded maximum buffer size ({limit} bytes)"
                )
            }
            Self::EventTooLarge(limit) => {
                write!(formatter, "SSE event exceeded maximum size ({limit} bytes)")
            }
            Self::InvalidUtf8(error) => {
                write!(formatter, "Event stream contains invalid UTF-8: {error}")
            }
        }
    }
}

/// The line limit of [`SseDecoder::default`]: 16 MiB, the default line limit of streamed model
/// replies.
const DEFAULT_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Feeds on network chunks (which may split lines and UTF-8 characters) and yields events.
#[derive(Debug)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    event: String,
    /// The event's `data` lines so far, joined with `\n`: what it holds is what the event limit
    /// counts, whatever the number of lines.
    data: String,
    /// At least one `data` line was read for this event (its value may be empty).
    has_data: bool,
    /// The first line was read (a byte order mark can only start it).
    started: bool,
    max_line_bytes: usize,
    /// When set, the current line and the event's data together stay within this many bytes.
    /// The whole raw line counts (its field name, and lines that add no data too): it is
    /// checked while it is still arriving, before its field is known, and it is held in memory
    /// as much as the data is. An event within a few bytes of the limit can so be refused at a
    /// following `id:` or comment line.
    max_event_bytes: Option<usize>,
    /// The last line ended with `\r`: a `\n` that follows (perhaps in the next chunk) belongs
    /// to the same line end.
    after_cr: bool,
}

impl Default for SseDecoder {
    /// A decoder with a 16 MiB line limit and no event limit.
    fn default() -> Self {
        Self::new(DEFAULT_MAX_LINE_BYTES)
    }
}

impl SseDecoder {
    pub fn new(max_line_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            event: String::new(),
            data: String::new(),
            has_data: false,
            started: false,
            max_line_bytes,
            max_event_bytes: None,
            after_cr: false,
        }
    }

    /// Also bounds a whole event: the data of its lines so far plus the line being read. Without
    /// it (streamed model replies) an event holds what the server sends for it, as the reply it
    /// belongs to does; its memory is the bytes of its data, however many lines carry them.
    pub fn with_max_event_bytes(mut self, max_event_bytes: usize) -> Self {
        self.max_event_bytes = Some(max_event_bytes);
        self
    }

    /// Add a network chunk and return the events it completed. On an error the events completed
    /// earlier in the same chunk are not returned: the stream cannot be read on, and its readers
    /// stop at the error.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        let mut events = Vec::new();
        let mut remaining = chunk;
        while !remaining.is_empty() {
            if std::mem::take(&mut self.after_cr) && remaining[0] == b'\n' {
                remaining = &remaining[1..];
                continue;
            }
            // A line ends at `\r\n`, `\n` or a bare `\r`.
            let end = remaining
                .iter()
                .position(|byte| matches!(byte, b'\n' | b'\r'));
            let line_bytes = end.unwrap_or(remaining.len());
            let line_total = self.buffer.len().saturating_add(line_bytes);
            if line_total > self.max_line_bytes {
                return Err(SseError::LineTooLong(self.max_line_bytes));
            }
            if let Some(limit) = self.max_event_bytes {
                if self.data.len().saturating_add(line_total) > limit {
                    return Err(SseError::EventTooLarge(limit));
                }
            }
            self.buffer.extend_from_slice(&remaining[..line_bytes]);
            let Some(end) = end else {
                break;
            };
            self.after_cr = remaining[end] == b'\r';
            remaining = &remaining[end + 1..];
            self.take_line(&mut events)?;
        }
        Ok(events)
    }

    /// The stream ended: flush a final line and event that had no trailing blank line. The
    /// event-stream specification discards such an event; the readers differ on purpose:
    /// streamed model replies call this and keep it (a provider that closes the stream without
    /// a last blank line still completes the reply), MCP's Streamable HTTP reader does not.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, SseError> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            self.take_line(&mut events)?;
        }
        self.dispatch(&mut events);
        Ok(events)
    }

    fn take_line(&mut self, events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        let bytes = std::mem::take(&mut self.buffer);
        let mut line =
            String::from_utf8(bytes).map_err(|error| SseError::InvalidUtf8(error.to_string()))?;
        if !std::mem::replace(&mut self.started, true) && line.starts_with('\u{feff}') {
            line.drain(..'\u{feff}'.len_utf8());
        }
        if line.is_empty() {
            self.dispatch(events);
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(()); // comment
        }
        // `field:value` with one optional space after the colon; a line without a colon is a
        // field with an empty value.
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line.as_str(), ""),
        };
        match field {
            "event" => self.event = value.to_string(),
            "data" => {
                if std::mem::replace(&mut self.has_data, true) {
                    self.data.push('\n');
                }
                self.data.push_str(value);
            }
            _ => {}
        }
        Ok(())
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        if !std::mem::take(&mut self.has_data) {
            self.event.clear();
            return;
        }
        events.push(SseEvent {
            event: std::mem::take(&mut self.event),
            data: std::mem::take(&mut self.data),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{SseDecoder, SseError};

    const LIMIT: usize = 16 * 1024 * 1024;

    #[test]
    fn utf8_codepoint_split_across_network_chunks_is_preserved() {
        let mut decoder = SseDecoder::new(LIMIT);
        let mut events = decoder.push(b"event: message\ndata: caf\xc3").unwrap();
        events.extend(decoder.push(b"\xa9\n\n").unwrap());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "message");
        assert_eq!(events[0].data, "café");
    }

    #[test]
    fn oversized_sse_line_is_rejected_before_newline() {
        let mut decoder = SseDecoder::new(LIMIT);
        let error = decoder.push(&vec![b'x'; LIMIT + 1]).unwrap_err();
        assert_eq!(error, SseError::LineTooLong(LIMIT));
    }

    #[test]
    fn a_configured_line_limit_replaces_the_default() {
        let mut decoder = SseDecoder::new(8);
        let error = decoder.push(b"data: 0123456789\n").unwrap_err();
        assert_eq!(error, SseError::LineTooLong(8));
        assert_eq!(
            error.to_string(),
            "SSE line exceeded maximum buffer size (8 bytes)"
        );
    }

    #[test]
    fn an_event_limit_bounds_the_data_of_several_lines() {
        let mut decoder = SseDecoder::new(64).with_max_event_bytes(20);
        assert!(decoder.push(b"data: 0123456789\n").unwrap().is_empty());
        let error = decoder.push(b"data: 0123456789\n").unwrap_err();
        assert_eq!(error, SseError::EventTooLarge(20));
        // A dispatched event frees its budget.
        let mut decoder = SseDecoder::new(64).with_max_event_bytes(20);
        let mut events = decoder.push(b"data: 0123456789\n\n").unwrap();
        events.extend(decoder.push(b"data: 0123456789\n\n").unwrap());
        assert_eq!(events.len(), 2);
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
    fn bare_cr_and_split_crlf_end_lines() {
        let mut decoder = SseDecoder::new(1024);
        let mut events = decoder.push(b"data: a\rdata: b\r").unwrap();
        events.extend(decoder.push(b"\n\r\n").unwrap());
        events.extend(decoder.push(b"data: c\r\r").unwrap());
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].data, "a\nb");
        assert_eq!(events[1].data, "c");
    }

    #[test]
    fn many_short_data_lines_reach_the_event_limit() {
        // Each line counts whole while it is read (`data:`, 5 bytes) on top of the data held
        // (one joining newline per earlier line): 17 lines hold 16 bytes, and the 18th line is
        // refused (16 + 5 > 20).
        let mut decoder = SseDecoder::new(64).with_max_event_bytes(20);
        assert!(decoder.push(&b"data:\n".repeat(17)).unwrap().is_empty());
        assert_eq!(
            decoder.push(b"data:\n").unwrap_err(),
            SseError::EventTooLarge(20)
        );
        let mut decoder = SseDecoder::new(64).with_max_event_bytes(20);
        let error = decoder.push(&b"data:\n".repeat(40)).unwrap_err();
        assert_eq!(error, SseError::EventTooLarge(20));
        let mut decoder = SseDecoder::new(64).with_max_event_bytes(20);
        let error = decoder.push(&b"data\n".repeat(40)).unwrap_err();
        assert_eq!(error, SseError::EventTooLarge(20));
        // Up to the limit the lines are kept, joined.
        let mut decoder = SseDecoder::new(64).with_max_event_bytes(20);
        let mut stream = b"data:\n".repeat(10);
        stream.push(b'\n');
        let events = decoder.push(&stream).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "\n".repeat(9));
    }

    #[test]
    fn a_line_that_is_not_utf8_is_refused() {
        let mut decoder = SseDecoder::new(1024);
        let error = decoder.push(b"data: caf\xe9\n\n").unwrap_err();
        assert!(matches!(error, SseError::InvalidUtf8(_)), "{error:?}");
        assert!(error
            .to_string()
            .starts_with("Event stream contains invalid UTF-8"));
    }

    #[test]
    fn a_leading_byte_order_mark_is_dropped() {
        let mut decoder = SseDecoder::new(1024);
        let events = decoder.push(b"\xef\xbb\xbfdata: a\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "a");
        // Also when a network chunk splits it.
        let mut decoder = SseDecoder::new(1024);
        let mut events = decoder.push(b"\xef\xbb").unwrap();
        events.extend(decoder.push(b"\xbfevent: e\ndata: b\n\n").unwrap());
        assert_eq!(events.len(), 1);
        assert_eq!(
            (events[0].event.as_str(), events[0].data.as_str()),
            ("e", "b")
        );
        // Only the stream's first line can start with one.
        let mut decoder = SseDecoder::new(1024);
        let events = decoder.push(b"data: a\n\n\xef\xbb\xbfdata: b\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "a");
    }

    /// The value of a field loses one leading space and nothing else.
    #[test]
    fn an_event_name_keeps_all_but_one_leading_space() {
        let mut decoder = SseDecoder::new(1024);
        let events = decoder.push(b"event:  a b \ndata: x\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, " a b ");
    }

    /// A default decoder reads ordinary lines (a 16 MiB line limit, no event limit).
    #[test]
    fn a_default_decoder_reads_lines() {
        let mut decoder = SseDecoder::default();
        let events = decoder.push(b"data: x\n\n").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x");
        assert_eq!(
            decoder.push(&vec![b'x'; 16 * 1024 * 1024 + 1]).unwrap_err(),
            SseError::LineTooLong(16 * 1024 * 1024)
        );
    }

    #[test]
    fn a_field_without_a_colon_has_an_empty_value() {
        let mut decoder = SseDecoder::new(1024);
        let events = decoder
            .push(b"data\n\ndata: a\ndata\ndata: b\n\nevent: e\nevent\ndata: c\n\n")
            .unwrap();
        let events: Vec<(&str, &str)> = events
            .iter()
            .map(|event| (event.event.as_str(), event.data.as_str()))
            .collect();
        assert_eq!(events, vec![("", ""), ("", "a\n\nb"), ("", "c")]);
        // Other fields without a colon, and a `data` prefix of a longer name, add nothing.
        let mut decoder = SseDecoder::new(1024);
        assert!(decoder.push(b"id\nretry\ndatum\n\n").unwrap().is_empty());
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
