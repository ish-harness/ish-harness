//! A session's log read backwards, for a client that wants older events on demand.

use super::store::{sql_integer, SessionStore, StoreError};
use super::{is_undone, ui_store_error, SessionHost, STORED_PAGE};
use ish_data_plane::events::{
    limits, CoreEvent, HistoryPage, HistoryRequest, HistoryView, UiError,
};
use rusqlite::params;

/// The most payload bytes of one page read backwards; one larger event is a page of its own.
const PAGE_BYTES: usize = 4 * 1024 * 1024;
/// [`SessionStore::events_before`]. The key bounds it on both sides, so that a page reads its own
/// rows and none of the newer ones.
const EVENTS_BEFORE: &str = "SELECT sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence FROM ui_events WHERE session_id=?1 AND sequence<?2 ORDER BY sequence DESC";
/// Events read at a time past a page, to see whether a retry supersedes chunks in it.
const AHEAD: usize = 64;

/// Events of a log, in order.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct EventPage {
    pub events: Vec<CoreEvent>,
    /// `before` of the page of older events; `None` when there are none.
    pub next_before: Option<u64>,
}

impl SessionStore {
    /// The last events with a sequence below `before` (the last of the log when `None`), in order:
    /// at most `limit` of them, never more than a page of the store holds nor (but for a single
    /// event) more than [`PAGE_BYTES`]. Those in the ranges `undone` are left out.
    pub(super) fn events_before(
        &self,
        id: &str,
        before: Option<u64>,
        limit: usize,
        undone: &[(u64, u64)],
    ) -> Result<EventPage, StoreError> {
        let limit = limit.clamp(1, STORED_PAGE);
        let conn = self.connection();
        let mut statement = conn.prepare_cached(EVENTS_BEFORE)?;
        let before = before.map_or(i64::MAX, sql_integer);
        let mut rows = statement.query(params![id, before])?;
        let mut events: Vec<CoreEvent> = Vec::new();
        let mut bytes = 0;
        let mut more = false;
        while let Some(row) = rows.next()? {
            if is_undone(undone, row.get::<_, i64>(0)?.unsigned_abs()) {
                continue;
            }
            if events.len() == limit {
                more = true;
                break;
            }
            let (event, size) = Self::event_of(id, row)?;
            if !events.is_empty() && bytes + size > PAGE_BYTES {
                more = true;
                break;
            }
            bytes += size;
            events.push(event);
        }
        events.reverse();
        let next_before = events.first().map(|event| event.sequence).filter(|_| more);
        Ok(EventPage {
            events,
            next_before,
        })
    }
}

impl SessionHost {
    /// `session.history`: the newest events of session `id`, open or only stored, before a sequence
    /// (the last ones of its log when `None`), in order: without the chunks a `stream_retry` superseded,
    /// whether that retry lies in the page or after it, and without what a restore hides. A page can hold
    /// fewer than asked for, but is empty only when there are none.
    pub fn history(&self, id: &str, request: HistoryRequest) -> Result<HistoryPage, UiError> {
        let limit = request.limit.unwrap_or(limits::HISTORY_PAGE_DEFAULT);
        for (name, value) in [("limit", Some(limit)), ("before", request.before)] {
            if value == Some(0) {
                return Err(UiError::invalid_argument(format!(
                    "{name} must be at least 1"
                )));
            }
        }
        let limit = limit.min(limits::HISTORY_PAGE) as usize;
        self.known(id)?;
        let undone = self.undone(id)?;
        let mut before = request.before;
        loop {
            let page = self.store().events_before(id, before, limit, &undone);
            let page = page.map_err(ui_store_error)?;
            let events = self.without_retried(id, page.events)?;
            before = page.next_before;
            if !events.is_empty() || before.is_none() {
                return Ok(HistoryPage {
                    first_sequence: events.first().map(|event| event.sequence),
                    has_more: before.is_some(),
                    events,
                });
            }
        }
    }

    /// `events`, a part of the log of session `id`, without the chunks a retry superseded.
    fn without_retried(&self, id: &str, events: Vec<CoreEvent>) -> Result<Vec<CoreEvent>, UiError> {
        let Some(last) = events.last().map(|event| event.sequence) else {
            return Ok(events);
        };
        let mut view = HistoryView::default();
        events.into_iter().for_each(|event| view.push(event));
        let mut kept = view.take_settled();
        let mut after = last;
        // read on while a run of chunks that began in the page has not ended
        while view.oldest_open().is_some_and(|open| open <= last) {
            let ahead = self.store().events_after(id, after, AHEAD);
            let ahead = ahead.map_err(ui_store_error)?;
            let Some(end) = ahead.last() else {
                break;
            };
            after = end.sequence;
            ahead.into_iter().for_each(|event| view.push(event));
            kept.append(&mut view.take_settled());
        }
        kept.append(&mut view.finish());
        kept.retain(|event| event.sequence <= last);
        Ok(kept)
    }
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
