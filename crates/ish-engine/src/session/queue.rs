//! Messages sent while a turn runs: queued (each runs as a turn of its own, in order) or steered
//! (given to the model inside the running turn, see [`crate::steering`]).
//!
//! One list holds both, the steered ones first, so when the turn ends before the loop could take a
//! steered message, it simply is the next message to run.
//!
//! **Nothing runs twice and nothing is lost.** The queue is part of the session's state. A message
//! leaves it in the one write that also records its use: the start of its turn, or the step of
//! the running turn whose conversation now holds it ([`super::Session::commit`]). Until then it
//! waits, whatever happens, and can be changed. The one who takes it says which content it saw
//! (the hash): a message changed or removed meanwhile is not taken.
//!
//! **When the queue is held.** A turn that finished, or reached a limit of its own (its turns, the
//! length of a reply), lets the next message run. After a cancel, a failure or a restart the queue
//! is held with its messages kept, until the user resumes it or it is empty: the messages were
//! written for a state that may no longer hold. The hold stops new turns, not the steering of a
//! running one.

use ish_data_plane::events::{ContentPart, StopReason, UiError};
pub(crate) use ish_data_plane::events::{Delivery, HoldReason};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

/// The most messages a queue holds.
pub(crate) const MAX_MESSAGES: usize = 32;
/// The most bytes (as stored JSON, images included) the messages of a queue take together.
pub(crate) const MAX_BYTES: usize = 16 * 1024 * 1024;
/// How many taken ids are remembered, to tell "already taken" from "never known".
const REMEMBERED: usize = 256;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct QueuedMessage {
    pub id: String,
    pub parts: Vec<ContentPart>,
    pub delivery: Delivery,
    /// Of `parts`, as hex. An editor names the one it saw.
    pub content_hash: String,
    pub created_ms: i64,
}

/// The queue of a session. Its messages are rows of `ui_queue`, written with the state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueState {
    messages: Vec<QueuedMessage>,
    held: Option<HoldReason>,
    taken: VecDeque<String>,
}

/// The part of the queue that the session's state holds: why its messages wait.
pub(crate) mod held {
    use super::{HoldReason, QueueState};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(queue: &QueueState, serializer: S) -> Result<S::Ok, S::Error> {
        queue.held.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<QueueState, D::Error> {
        Ok(QueueState {
            held: Option::<HoldReason>::deserialize(deserializer)?,
            ..QueueState::default()
        })
    }
}

/// Make the rows of session `id` those of `queue`. A row whose message no longer waits stays,
/// without its content, and says what became of it.
pub(crate) fn write_rows(conn: &Connection, id: &str, queue: &QueueState) -> rusqlite::Result<()> {
    let mut stored = conn.prepare_cached(
        "SELECT message_id FROM ui_queue WHERE session_id=?1 AND state='waiting'",
    )?;
    let stored = stored
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for gone in &stored {
        if !queue.messages.iter().any(|message| &message.id == gone) {
            let state = if queue.taken.contains(gone) {
                "delivered"
            } else {
                "removed"
            };
            conn.execute(
                "UPDATE ui_queue SET state=?3, parts_json='[]' WHERE session_id=?1 AND message_id=?2",
                params![id, gone, state],
            )?;
        }
    }
    let mut write = conn.prepare_cached(
        "INSERT INTO ui_queue(session_id, message_id, position, delivery, parts_json, content_hash, state, created_ms) VALUES (?1,?2,?3,?4,?5,?6,'waiting',?7) ON CONFLICT(session_id, message_id) DO UPDATE SET position=?3, delivery=?4, parts_json=?5, content_hash=?6 WHERE position<>?3 OR delivery<>?4 OR content_hash<>?6",
    )?;
    for (position, message) in (0_i64..).zip(&queue.messages) {
        write.execute(params![
            id,
            message.id,
            position,
            message.delivery.as_str(),
            json(&message.parts),
            message.content_hash,
            message.created_ms,
        ])?;
    }
    Ok(())
}

/// Read the messages of session `id` that wait into `queue`, and the ids of those that ran.
pub(crate) fn read_rows(
    conn: &Connection,
    id: &str,
    queue: &mut QueueState,
) -> Result<(), super::store::StoreError> {
    let mut rows = conn.prepare(
        "SELECT message_id, delivery, parts_json, content_hash, created_ms FROM ui_queue WHERE session_id=?1 AND state='waiting' ORDER BY position",
    )?;
    let rows = rows.query_map([id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    for row in rows {
        let (id, delivery, parts, content_hash, created_ms) = row?;
        queue.messages.push(QueuedMessage {
            id,
            parts: serde_json::from_str(&parts)?,
            delivery: Delivery::parse(&delivery).unwrap_or(Delivery::Queue),
            content_hash,
            created_ms,
        });
    }
    let mut taken = conn.prepare(
        "SELECT message_id FROM ui_queue WHERE session_id=?1 AND state='delivered' ORDER BY created_ms DESC LIMIT ?2",
    )?;
    let taken = taken.query_map(params![id, REMEMBERED as i64], |row| row.get(0))?;
    queue.taken = taken.collect::<Result<_, _>>()?;
    // the oldest first, as `take` leaves them: that one is forgotten first
    queue.taken.make_contiguous().reverse();
    queue.released_if_empty();
    Ok(())
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub(crate) enum QueueError {
    #[error("a message needs at least one content part")]
    Empty,
    #[error("the queue is full ({MAX_MESSAGES} messages)")]
    Full,
    #[error("the queue's messages may take {MAX_BYTES} bytes together, images included")]
    TooLarge,
    #[error("no queued message '{0}'")]
    Unknown(String),
    #[error("the message '{0}' was already taken by a turn")]
    Taken(String),
    #[error("the message '{id}' was changed meanwhile")]
    Changed { id: String, content_hash: String },
    /// The session refused the request (its content, or it is closed), or could not store it.
    #[error("{0}")]
    Session(String),
}

impl From<UiError> for QueueError {
    fn from(error: UiError) -> Self {
        Self::Session(error.message)
    }
}

fn json(parts: &[ContentPart]) -> String {
    serde_json::to_string(parts).expect("content parts are JSON")
}

fn content_hash(parts: &[ContentPart]) -> String {
    format!("{:x}", Sha256::digest(json(parts)))
}

impl QueueState {
    pub(crate) fn messages(&self) -> &[QueuedMessage] {
        &self.messages
    }

    pub(crate) fn held(&self) -> Option<HoldReason> {
        self.held
    }

    /// The first reason stays: a restart after a cancel does not hide the cancel. An empty queue
    /// is not held.
    pub(crate) fn hold(&mut self, reason: HoldReason) {
        if !self.messages.is_empty() {
            self.held.get_or_insert(reason);
        }
    }

    /// The user continues: the next message may run.
    pub(crate) fn resume(&mut self) {
        self.held = None;
    }

    /// A turn ended for `reason`.
    pub(crate) fn turn_ended(&mut self, reason: StopReason) {
        match reason {
            StopReason::EndTurn
            | StopReason::EmptyFinal
            | StopReason::MaxTurns
            | StopReason::LengthError => {}
            StopReason::Cancelled => self.hold(HoldReason::Cancelled),
            StopReason::Interrupted => self.hold(HoldReason::Reloaded),
            StopReason::ContextOverflow | StopReason::Refusal | StopReason::Error => {
                self.hold(HoldReason::TurnFailed)
            }
        }
    }

    /// The message that runs next: the first one, unless the queue is held.
    pub(crate) fn next(&self) -> Option<&QueuedMessage> {
        self.messages.first().filter(|_| self.held.is_none())
    }

    /// The messages for the running turn, in order.
    pub(crate) fn steers(&self) -> &[QueuedMessage] {
        let steers = self.messages.iter();
        let count = steers.take_while(|m| m.delivery == Delivery::Steer).count();
        &self.messages[..count]
    }

    /// Take `message` out, if it is still there as it was seen.
    pub(crate) fn take(&mut self, message: &QueuedMessage) -> bool {
        let Some(at) = self.messages.iter().position(|m| m == message) else {
            return false;
        };
        self.messages.remove(at);
        self.taken.push_back(message.id.clone());
        if self.taken.len() > REMEMBERED {
            self.taken.pop_front();
        }
        self.released_if_empty();
        true
    }

    pub(crate) fn add(
        &mut self,
        parts: Vec<ContentPart>,
        delivery: Delivery,
    ) -> Result<QueuedMessage, QueueError> {
        if parts.is_empty() {
            return Err(QueueError::Empty);
        }
        if self.messages.len() >= MAX_MESSAGES {
            return Err(QueueError::Full);
        }
        self.fits(0, &parts)?;
        let message = QueuedMessage {
            id: uuid::Uuid::new_v4().to_string(),
            content_hash: content_hash(&parts),
            parts,
            delivery,
            created_ms: super::store::SessionStore::now_ms(),
        };
        self.insert(message.clone());
        Ok(message)
    }

    /// Replace a waiting message's content; it keeps its place. `seen`: the hash the editor saw,
    /// so an edit of an outdated text is refused instead of overwriting the newer one.
    pub(crate) fn edit(
        &mut self,
        id: &str,
        parts: Vec<ContentPart>,
        seen: Option<&str>,
    ) -> Result<QueuedMessage, QueueError> {
        if parts.is_empty() {
            return Err(QueueError::Empty);
        }
        let at = self.find(id)?;
        let now = &self.messages[at];
        if seen.is_some_and(|seen| seen != now.content_hash) {
            return Err(QueueError::Changed {
                id: id.to_string(),
                content_hash: now.content_hash.clone(),
            });
        }
        self.fits(json(&now.parts).len(), &parts)?;
        let message = &mut self.messages[at];
        message.content_hash = content_hash(&parts);
        message.parts = parts;
        Ok(message.clone())
    }

    /// Change how a waiting message is delivered. It becomes the last of the steered messages, or
    /// the first of the queued ones.
    pub(crate) fn set_delivery(
        &mut self,
        id: &str,
        delivery: Delivery,
    ) -> Result<QueuedMessage, QueueError> {
        let at = self.find(id)?;
        if self.messages[at].delivery != delivery {
            let mut message = self.messages.remove(at);
            message.delivery = delivery;
            let at = self.steers().len();
            self.messages.insert(at, message.clone());
            return Ok(message);
        }
        Ok(self.messages[at].clone())
    }

    pub(crate) fn remove(&mut self, id: &str) -> Result<QueuedMessage, QueueError> {
        let at = self.find(id)?;
        let message = self.messages.remove(at);
        self.released_if_empty();
        Ok(message)
    }

    fn released_if_empty(&mut self) {
        if self.messages.is_empty() {
            self.held = None;
        }
    }

    fn insert(&mut self, message: QueuedMessage) {
        let at = match message.delivery {
            Delivery::Steer => self.steers().len(),
            Delivery::Queue => self.messages.len(),
        };
        self.messages.insert(at, message);
    }

    /// Whether `parts` fit in place of `replaced` bytes.
    fn fits(&self, replaced: usize, parts: &[ContentPart]) -> Result<(), QueueError> {
        let now: usize = self.messages.iter().map(|m| json(&m.parts).len()).sum();
        if now - replaced + json(parts).len() > MAX_BYTES {
            return Err(QueueError::TooLarge);
        }
        Ok(())
    }

    fn find(&self, id: &str) -> Result<usize, QueueError> {
        let at = self.messages.iter().position(|m| m.id == id);
        at.ok_or_else(|| {
            if self.taken.iter().any(|known| known == id) {
                QueueError::Taken(id.to_string())
            } else {
                QueueError::Unknown(id.to_string())
            }
        })
    }
}
