//! Streamed model replies are read with the workspace's one event-stream decoder
//! ([`ish_data_plane::sse`]); this wrapper gives its errors as the text a broken stream reports.

pub use ish_data_plane::sse::SseEvent;

/// Feeds on network chunks (which may split lines and UTF-8 characters) and yields events.
#[derive(Debug, Default)]
pub struct SseDecoder(ish_data_plane::sse::SseDecoder);

impl SseDecoder {
    pub fn new(max_line_bytes: usize) -> Self {
        Self(ish_data_plane::sse::SseDecoder::new(max_line_bytes))
    }

    /// Add a network chunk and return the events it completed.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, String> {
        self.0.push(chunk).map_err(|error| error.to_string())
    }

    /// The stream ended: flush a final line and event that had no trailing blank line.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, String> {
        self.0.finish().map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::SseDecoder;
    use crate::transport::DEFAULT_SSE_MAX_LINE_BYTES;

    #[test]
    fn oversized_sse_line_is_rejected_before_newline() {
        let mut decoder = SseDecoder::new(DEFAULT_SSE_MAX_LINE_BYTES);
        let error = decoder
            .push(&vec![b'x'; DEFAULT_SSE_MAX_LINE_BYTES + 1])
            .unwrap_err();
        assert_eq!(
            error,
            format!("SSE line exceeded maximum buffer size ({DEFAULT_SSE_MAX_LINE_BYTES} bytes)")
        );
    }

    #[test]
    fn a_bare_cr_ends_a_line() {
        let mut decoder = SseDecoder::new(1024);
        let events = decoder.push(b"event: a\rdata: 1\r\r").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            (events[0].event.as_str(), events[0].data.as_str()),
            ("a", "1")
        );
    }
}
