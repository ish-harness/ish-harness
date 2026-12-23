//! What a client that comes back to a session whose history it has needs from the log: found in the store, so a long
//! log is not read for it.

use super::store::{sql_integer, SessionStore, StoreError};
use super::{ui_store_error, Session, SessionHost, STORED_PAGE};
use ish_data_plane::acp::mapping::STATE_KINDS;
use ish_data_plane::events::{history_view, kind, CoreEvent, UiError};
use rusqlite::{params, OptionalExtension};

pub(crate) struct Resumed {
    /// The last event of each of [`STATE_KINDS`].
    pub state: Vec<CoreEvent>,
    /// The history view of the running turn, as far as the client has it. Empty when none runs.
    pub turn: Vec<CoreEvent>,
    /// The requests that wait for an answer.
    pub open: Vec<CoreEvent>,
}

impl SessionHost {
    /// The state of `session` as its log has it up to the event `last`.
    pub(crate) fn resumed(&self, session: &Session, last: u64) -> Result<Resumed, UiError> {
        let id = session.id();
        self.known(id)?;
        let store = self.store();
        let undone = session.undone();
        let own = |kind: &str| store.last_own_event(id, kind, last, &undone);
        let read = || -> Result<Resumed, StoreError> {
            let mut state = Vec::new();
            for kind in STATE_KINDS {
                state.extend(own(kind)?);
            }
            let mut open = Vec::new();
            for request in session.open_requests() {
                open.extend(store.request_event(id, &request, last)?);
            }
            let started = own(kind::TURN_START)?.map(|event| event.sequence);
            let ended = own(kind::TURN_END)?.map(|event| event.sequence);
            let mut turn = Vec::new();
            if let Some(started) = started.filter(|started| ended < Some(*started)) {
                let mut after = started - 1;
                while after < last {
                    let page = store.events_after(id, after, STORED_PAGE)?;
                    let Some(end) = page.last() else { break };
                    after = end.sequence;
                    turn.extend(page.into_iter().filter(|event| event.sequence <= last));
                }
            }
            Ok(Resumed {
                state,
                turn: history_view(&turn),
                open,
            })
        };
        read().map_err(ui_store_error)
    }
}

impl SessionStore {
    /// The last event of `kind` of the session's own agent up to `last`, outside the ranges `hidden`.
    fn last_own_event(
        &self,
        id: &str,
        kind: &str,
        mut last: u64,
        hidden: &[(u64, u64)],
    ) -> Result<Option<CoreEvent>, StoreError> {
        loop {
            let found = self.one_event(
                "SELECT sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence FROM ui_events WHERE session_id=?1 AND kind=?2 AND sequence<=?3 AND parent_tool_call_id IS NULL ORDER BY sequence DESC LIMIT 1",
                [id, kind],
                last,
            )?;
            let Some(event) = found else { return Ok(None) };
            let hides = |range: &&(u64, u64)| (range.0..=range.1).contains(&event.sequence);
            match hidden.iter().find(hides) {
                None => return Ok(Some(event)),
                Some((0, _)) => return Ok(None),
                Some((first, _)) => last = first - 1,
            }
        }
    }

    /// The event that asked the request `request`, if it is one up to `last`.
    fn request_event(
        &self,
        id: &str,
        request: &str,
        last: u64,
    ) -> Result<Option<CoreEvent>, StoreError> {
        self.one_event(
            "SELECT sequence, event_id, kind, payload_json, time_ms, parent_tool_call_id, child_sequence FROM ui_events WHERE session_id=?1 AND kind IN ('permission_requested','question_requested','plan_presented') AND json_extract(payload_json, '$.request_id')=?2 AND sequence<=?3 ORDER BY sequence DESC LIMIT 1",
            [id, request],
            last,
        )
    }

    fn one_event(
        &self,
        sql: &str,
        [id, of]: [&str; 2],
        last: u64,
    ) -> Result<Option<CoreEvent>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare_cached(sql)?;
        let found = statement
            .query_row(params![id, of, sql_integer(last)], |row| {
                Ok(Self::event_of(id, row))
            })
            .optional()?;
        Ok(found.transpose()?.map(|(event, _)| event))
    }
}
