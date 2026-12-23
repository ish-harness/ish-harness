//! A session's log read backwards, for a client that wants older events on demand, and what a
//! client that comes back without a replay is told.

use super::store::{sql_integer, SessionStore, StoreError};
use super::{ui_store_error, Session, SessionHost, TitleSource, STORED_PAGE};
use ish_data_plane::events::{kind, ConfigOption, CoreEvent, HistoryView, JobInfo, Mode, UiError};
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
pub struct EventPage {
    pub events: Vec<CoreEvent>,
    /// `before` of the page of older events; `None` when there are none.
    pub next_before: Option<u64>,
}

impl EventPage {
    pub fn has_more(&self) -> bool {
        self.next_before.is_some()
    }
}

/// The turn that runs in a session.
#[derive(Debug, Clone, PartialEq)]
pub struct RunningTurn {
    pub turn_id: String,
    /// The sequence of its `turn_start`.
    pub sequence: u64,
}

/// What a client needs to go on with a session it does not replay: the session as of
/// `last_sequence`. The events after that one bring it up to date.
#[derive(Debug, Clone)]
pub struct ResumeState {
    pub last_sequence: u64,
    pub title: Option<(String, TitleSource)>,
    pub mode: Mode,
    pub config: Vec<ConfigOption>,
    /// Whether a prompt would be refused now: a turn runs, or a compaction, of which the log says
    /// nothing before it ends (`turn` is then `None`).
    pub turn_running: bool,
    pub turn: Option<RunningTurn>,
    /// The `permission_requested` events that are not resolved, the oldest first.
    pub permissions: Vec<CoreEvent>,
    pub jobs: Vec<JobInfo>,
}

impl SessionStore {
    /// The last events with a sequence below `before` (the last of the log when `None`), in order:
    /// at most `limit` of them, never more than a page of the store holds nor (but for a single
    /// event) more than [`PAGE_BYTES`].
    pub fn events_before(
        &self,
        id: &str,
        before: Option<u64>,
        limit: usize,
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

    /// The turn that had not ended at event `last`, and its permission requests that were open.
    fn open_turn(
        &self,
        id: &str,
        last: u64,
    ) -> Result<Option<(RunningTurn, Vec<CoreEvent>)>, StoreError> {
        const COLUMNS: &str = "SELECT sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence FROM ui_events WHERE session_id=?1";
        let conn = self.conn.lock();
        let mut statement = conn.prepare_cached(&format!(
            "{COLUMNS} AND sequence<=?2 AND parent_tool_call_id IS NULL AND kind IN ('turn_start','turn_end') ORDER BY sequence DESC LIMIT 1"
        ))?;
        let mut rows = statement.query(params![id, sql_integer(last)])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let (start, _) = Self::event_of(id, row)?;
        if start.kind != kind::TURN_START {
            return Ok(None);
        }
        let mut statement = conn.prepare_cached(&format!(
            "{COLUMNS} AND sequence>?2 AND sequence<=?3 AND kind IN ('permission_requested','permission_resolved') ORDER BY sequence"
        ))?;
        let mut rows =
            statement.query(params![id, sql_integer(start.sequence), sql_integer(last)])?;
        let mut open: Vec<CoreEvent> = Vec::new();
        while let Some(row) = rows.next()? {
            let (event, _) = Self::event_of(id, row)?;
            if event.kind == kind::PERMISSION_REQUESTED {
                open.push(event);
            } else {
                let resolved = event.payload_str("request_id");
                open.retain(|request| request.payload_str("request_id") != resolved);
            }
        }
        let turn = RunningTurn {
            turn_id: start.payload_str("turn_id").unwrap_or("").to_string(),
            sequence: start.sequence,
        };
        Ok(Some((turn, open)))
    }
}

impl SessionHost {
    /// The stored events of any session (live or not) before a sequence, the last ones when
    /// `None`: a page of at most `limit`, in order ([`SessionStore::events_before`]).
    pub fn events_before(
        &self,
        id: &str,
        before: Option<u64>,
        limit: usize,
    ) -> Result<EventPage, UiError> {
        let store = self.store();
        if !store.exists(id).map_err(ui_store_error)? {
            return Err(UiError::session_not_found(id));
        }
        store
            .events_before(id, before, limit)
            .map_err(ui_store_error)
    }

    /// [`Self::events_before`] as the history view has them, for a client that is not told of
    /// retries: without the chunks a `stream_retry` superseded, whether that retry lies in the
    /// page or after it. A page can hold fewer events than there are, even none, with older ones
    /// left.
    pub fn history_before(
        &self,
        id: &str,
        before: Option<u64>,
        limit: usize,
    ) -> Result<EventPage, UiError> {
        let page = self.events_before(id, before, limit)?;
        let Some(last) = page.events.last().map(|event| event.sequence) else {
            return Ok(page);
        };
        let mut view = HistoryView::default();
        page.events.into_iter().for_each(|event| view.push(event));
        let mut events = view.take_settled();
        let mut after = last;
        // read on while a run of chunks that began in the page has not ended
        while view.oldest_open().is_some_and(|open| open <= last) {
            let ahead = self
                .store()
                .events_after(id, after, AHEAD)
                .map_err(ui_store_error)?;
            let Some(end) = ahead.last() else {
                break;
            };
            after = end.sequence;
            ahead.into_iter().for_each(|event| view.push(event));
            events.append(&mut view.take_settled());
        }
        events.append(&mut view.finish());
        events.retain(|event| event.sequence <= last);
        Ok(EventPage {
            events,
            next_before: page.next_before,
        })
    }
}

impl Session {
    /// What a client that reattaches without a replay needs. The turn and its open requests are
    /// read from the log up to `last_sequence`, so the events after it are neither missed nor told
    /// twice.
    pub fn resume_state(&self) -> Result<ResumeState, UiError> {
        // a turn gives its slot up as its end is logged, under this lock
        let (last_sequence, turn_running) = {
            let active = self.active.lock();
            (self.last_sequence(), active.is_some())
        };
        let open = self
            .host
            .store
            .open_turn(&self.id, last_sequence)
            .map_err(ui_store_error)?;
        let (turn, mut permissions) = match open {
            Some((turn, open)) => (Some(turn), open),
            None => (None, Vec::new()),
        };
        // one that was answered at this moment is resolved by an event still to come
        let pending = self.pending_permissions();
        permissions.retain(|request| {
            let id = request.payload_str("request_id");
            pending.iter().any(|pending| Some(pending.as_str()) == id)
        });
        Ok(ResumeState {
            last_sequence,
            title: self.title(),
            mode: self.mode(),
            config: self.config(),
            turn_running,
            turn,
            permissions,
            jobs: self.jobs(),
        })
    }
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
