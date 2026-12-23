//! A session's log read backwards, for a client that wants older events on demand.

use super::store::{sql_integer, SessionStore, StoreError};
use super::{is_undone, ui_store_error, SessionHost, STORED_PAGE};
use ish_data_plane::events::{limits, CoreEvent, HistoryPage, HistoryRequest, UiError};
use rusqlite::params;

/// The most payload bytes of one page read backwards; one larger event is a page of its own.
const PAGE_BYTES: usize = 4 * 1024 * 1024;
/// [`SessionStore::events_before`]. The key bounds it on both sides, so that a page reads its own
/// rows and none of the newer ones.
const EVENTS_BEFORE: &str = "SELECT sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence FROM ui_events WHERE session_id=?1 AND sequence<?2 ORDER BY sequence DESC";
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
        let conn = self.conn.lock();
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
    /// (the last ones of its log when `None`), in order. They are the events as they were logged,
    /// with those a `stream_retry` superseded and without those a restore hides. A page can hold fewer than asked for.
    pub fn history(&self, id: &str, request: HistoryRequest) -> Result<HistoryPage, UiError> {
        let limit = request.limit.unwrap_or(limits::HISTORY_PAGE);
        if limit == 0 {
            return Err(UiError::invalid_argument("limit must be at least 1"));
        }
        let limit = limit.min(limits::HISTORY_PAGE) as usize;
        self.known(id)?;
        let store = self.store();
        let page = store
            .events_before(id, request.before, limit, &self.undone(id)?)
            .map_err(ui_store_error)?;
        Ok(HistoryPage {
            first_sequence: page.events.first().map(|event| event.sequence),
            has_more: page.next_before.is_some(),
            events: page.events,
        })
    }
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
