//! Transport-neutral server-sent events: a core event stream turned into frames.
//!
//! A frame carries the core event's `sequence` as its `id:`, its kind as `event:` and the event
//! JSON as `data:`, so a client that reconnects with `Last-Event-ID: n` resumes after sequence
//! `n` with no gap and no repeat. The wire form is produced by [`SseFrame::to_wire`]; sockets and
//! HTTP framing belong to the caller.

use crate::session::{EventCursor, StoredEvents, TurnHandle};
use ish_data_plane::events::CoreEvent;
use std::collections::VecDeque;
use std::time::Duration;

/// An SSE comment line sent while a stream is idle, so proxies and clients keep the connection.
pub const KEEPALIVE_COMMENT: &str = ": keepalive\n\n";

/// One SSE message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub id: Option<u64>,
    pub event: Option<String>,
    pub data: String,
}

impl SseFrame {
    /// `id: n\nevent: kind\ndata: {json}\n\n`. Data holding line breaks becomes several `data:`
    /// lines (a client joins them with `\n`).
    pub fn to_wire(&self) -> String {
        let mut out = String::new();
        if let Some(id) = self.id {
            out.push_str(&format!("id: {id}\n"));
        }
        if let Some(event) = &self.event {
            let clean: String = event.chars().filter(|c| *c != '\n' && *c != '\r').collect();
            out.push_str(&format!("event: {clean}\n"));
        }
        let data = self.data.replace("\r\n", "\n").replace('\r', "\n");
        for line in data.split('\n') {
            out.push_str("data: ");
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
        out
    }

    /// The frame of a core event. An event that was not stored (empty `event_id`, such as a
    /// store read failure) has no `id:`, so a client's `Last-Event-ID` stays on the last stored one.
    pub fn from_event(event: &CoreEvent) -> Self {
        Self {
            id: (!event.event_id.is_empty()).then_some(event.sequence),
            event: Some(event.kind.clone()),
            data: event.to_json().to_string(),
        }
    }
}

/// What a bounded wait for the next frame produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseNext {
    Frame(SseFrame),
    /// Nothing arrived within the interval: send [`KEEPALIVE_COMMENT`].
    Keepalive,
    /// The stream is complete.
    End,
}

enum Source {
    Cursor(EventCursor),
    Stored(VecDeque<CoreEvent>),
    Paged(StoredEvents),
}

/// A stream of frames over a session's event log.
///
/// A live source ends after the turn's `turn_end` (a prompt stream) or the session's
/// `session_closed` (an events stream); a stored source ends with its last event. Dropping the
/// stream drops the cursor and nothing else: a running turn is not cancelled.
pub struct SseStream {
    source: Source,
    /// Done to each event before it is framed, for what a server's clients are not shown.
    edit: Option<fn(&mut serde_json::Value)>,
}

impl SseStream {
    /// Frames of a live cursor (`Session::events`, or a turn's cursor).
    pub fn from_cursor(cursor: EventCursor) -> Self {
        Self {
            source: Source::Cursor(cursor),
            edit: None,
        }
    }

    /// Frames of one turn: its events, ending after `turn_end`.
    pub fn from_turn(turn: TurnHandle) -> Self {
        Self::from_cursor(turn.into_cursor())
    }

    /// Frames of events already read from the store (a session that is not live).
    pub fn from_events(events: Vec<CoreEvent>) -> Self {
        Self {
            source: Source::Stored(events.into()),
            edit: None,
        }
    }

    /// Frames of a session's stored events, read a page at a time (a session that is not live).
    pub fn from_stored(events: StoredEvents) -> Self {
        Self {
            source: Source::Paged(events),
            edit: None,
        }
    }

    /// The stream with `edit` done to every event's payload.
    pub(crate) fn editing(mut self, edit: fn(&mut serde_json::Value)) -> Self {
        self.edit = Some(edit);
        self
    }

    /// The next frame, waiting for one; `None` when the stream is complete.
    pub async fn next_frame(&mut self) -> Option<SseFrame> {
        let event = match &mut self.source {
            Source::Cursor(cursor) => cursor.next().await,
            Source::Stored(events) => events.pop_front(),
            Source::Paged(events) => events.next_event(),
        };
        event.map(|mut event| {
            if let Some(edit) = self.edit {
                edit(&mut event.payload);
            }
            SseFrame::from_event(&event)
        })
    }

    /// Like [`next_frame`](Self::next_frame) but gives up after `keepalive` of silence. Nothing is
    /// lost when the wait times out: the next call returns the frame.
    pub async fn next_frame_timeout(&mut self, keepalive: Duration) -> SseNext {
        match tokio::time::timeout(keepalive, self.next_frame()).await {
            Ok(Some(frame)) => SseNext::Frame(frame),
            Ok(None) => SseNext::End,
            Err(_) => SseNext::Keepalive,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_form_is_exact() {
        let frame = SseFrame {
            id: Some(7),
            event: Some("token".into()),
            data: "{\"a\":1}".into(),
        };
        assert_eq!(frame.to_wire(), "id: 7\nevent: token\ndata: {\"a\":1}\n\n");
        let multi = SseFrame {
            id: None,
            event: None,
            data: "one\ntwo\r\nthree".into(),
        };
        assert_eq!(multi.to_wire(), "data: one\ndata: two\ndata: three\n\n");
        assert_eq!(KEEPALIVE_COMMENT, ": keepalive\n\n");
    }

    #[tokio::test]
    async fn stored_stream_ends_and_keepalive_does_not_lose_frames() {
        let event = CoreEvent {
            event_id: "s:1".into(),
            session_id: "s".into(),
            sequence: 1,
            kind: "token".into(),
            payload: serde_json::json!({"text": "hi"}),
            time_ms: 0,
            parent_tool_call_id: None,
            child_sequence: None,
        };
        let mut stream = SseStream::from_events(vec![event.clone()]);
        match stream.next_frame_timeout(Duration::from_millis(50)).await {
            SseNext::Frame(frame) => {
                assert_eq!(frame.id, Some(1));
                assert_eq!(frame.event.as_deref(), Some("token"));
                let data: serde_json::Value = serde_json::from_str(&frame.data).unwrap();
                assert_eq!(data["payload"]["text"], "hi");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            stream.next_frame_timeout(Duration::from_millis(50)).await,
            SseNext::End
        );
    }

    #[test]
    fn stream_is_send() {
        fn send<T: Send>() {}
        send::<SseStream>();
    }
}
