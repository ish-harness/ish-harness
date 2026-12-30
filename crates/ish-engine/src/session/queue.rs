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
//! **Every change is told.** The queue notes what happens to its messages; the commit that stores
//! the change stores the `queue_changed` that tells it ([`QueueState::told`]).
//!
//! **When the queue is held.** A turn that ended by itself lets the next message run, also one
//! that reached its turn limit or its longest answer. After a cancel, an error or a restart the
//! queue is held with its messages kept, until the user resumes it or it is empty: the messages
//! were written for a state that may no longer hold. The hold stops new turns, not the steering of
//! a running one.
//!
//! **A message sent twice.** A client may name its message. The row of a message stays, without
//! its parts, when the message has left, for the last [`MAX_LEFT`] that did: the record is for a
//! send that is repeated, which follows soon on the first. A repeated send whose id was dropped is
//! taken as a new message, and an edit or removal of it as one of an unknown id.

use ish_data_plane::events::{
    kind, payload, rfc3339, ContentPart, DeliveredAs, QueueChange, QueueChanged, QueueReason,
    QueueView, QueuedMessage as WaitingMessage, StopReason, UiError,
};
pub(crate) use ish_data_plane::events::{Delivery, HoldReason};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// The most messages a queue holds.
pub(crate) const MAX_MESSAGES: usize = 32;
/// The most bytes (as stored JSON, images included) the messages of a queue take together.
pub(crate) const MAX_BYTES: usize = 16 * 1024 * 1024;
/// The most messages that have left whose ids are known: many times what a queue holds.
pub(crate) const MAX_LEFT: usize = 1024;
/// The most characters of an id a client gives.
const MAX_ID_CHARS: usize = 128;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct QueuedMessage {
    pub id: String,
    pub parts: Vec<ContentPart>,
    pub delivery: Delivery,
    /// Of `parts`, as hex. An editor names the one it saw.
    pub content_hash: String,
    /// Of its content as it was sent: what a message sent again is compared with.
    pub sent_hash: String,
    pub created_ms: i64,
    /// Who sent it, in the words of the host that took it in; `None`: the host itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Value>,
}

/// A message to be added.
#[derive(Debug, Clone)]
pub(crate) struct NewMessage {
    /// The client's own id for it.
    pub id: Option<String>,
    pub parts: Vec<ContentPart>,
    pub delivery: Delivery,
    pub origin: Option<Value>,
}

/// What to change of a waiting message; what is `None` stays.
#[derive(Debug, Clone, Default)]
pub(crate) struct Edit {
    pub parts: Option<Vec<ContentPart>>,
    pub delivery: Option<Delivery>,
    /// Its place among all that wait. The steered ones stay first, so it is moved no further than
    /// to the first or last place of its own kind.
    pub position: Option<u64>,
    /// Who edits: a new content is theirs, and runs as theirs.
    pub origin: Option<Value>,
    /// The hash of the content the editor saw.
    pub seen: Option<String>,
}

/// What became of a message that does not wait any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Gone {
    /// To this turn; `None`: delivered before the session was loaded, its log says to which.
    Delivered(Option<String>),
    Removed,
    /// The input check refused it.
    Blocked,
}

#[derive(Debug, Clone, PartialEq)]
struct Left {
    sent_hash: String,
    how: Gone,
}

/// A change that no event has told yet.
#[derive(Debug, Clone, PartialEq)]
struct Change {
    what: QueueChange,
    /// As it waits now (added, updated).
    message: Option<WaitingMessage>,
    message_id: Option<String>,
    held: bool,
    reason: Option<QueueReason>,
}

/// The queue of a session. Its messages are rows of `ui_queue`, written with the state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueState {
    /// (Shared with the copies of the state that every step of a turn makes: they may be large.)
    messages: Vec<Arc<QueuedMessage>>,
    held: Option<HoldReason>,
    /// The last messages that have left, by their ids, in the order they left.
    left: Arc<VecDeque<(String, Left)>>,
    changes: Vec<Change>,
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
/// without its content, and says what became of it; its position says when it left.
pub(crate) fn write_rows(conn: &Connection, id: &str, queue: &QueueState) -> rusqlite::Result<()> {
    type Row = (i64, String, String, Option<String>);
    let mut stored = conn.prepare_cached(
        "SELECT message_id, position, delivery, content_hash, origin_json FROM ui_queue WHERE session_id=?1 AND state='waiting'",
    )?;
    let stored = stored
        .query_map([id], |row| {
            let id = row.get::<_, String>(0)?;
            Ok((id, (row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))
        })?
        .collect::<Result<HashMap<String, Row>, _>>()?;
    let left = |gone: &String| !queue.messages.iter().any(|message| &message.id == gone);
    let mut gone: Vec<&String> = stored.keys().filter(|id| left(id)).collect();
    if !gone.is_empty() {
        gone.sort_by_key(|id| queue.left.iter().position(|(left, _)| left == *id));
        let mut at: i64 = conn.query_row(
            "SELECT COALESCE(MAX(position), 0) FROM ui_queue WHERE session_id=?1 AND state<>'waiting'",
            [id],
            |row| row.get(0),
        )?;
        for gone in gone {
            let state = match queue.gone(gone) {
                Some(Gone::Delivered(_)) => "delivered",
                Some(Gone::Blocked) => "blocked",
                _ => "removed",
            };
            at += 1;
            conn.execute(
                "UPDATE ui_queue SET state=?3, parts_json='[]', position=?4 WHERE session_id=?1 AND message_id=?2",
                params![id, gone, state, at],
            )?;
        }
        // (Bookkeeping only: what a message said is in the conversation's own rows.)
        conn.execute(
            "DELETE FROM ui_queue WHERE session_id=?1 AND message_id IN (SELECT message_id FROM ui_queue \
             WHERE session_id=?1 AND state<>'waiting' ORDER BY position DESC LIMIT -1 OFFSET ?2)",
            params![id, MAX_LEFT as i64],
        )?;
    }
    let mut write = conn.prepare_cached(
        "INSERT INTO ui_queue(session_id, message_id, position, delivery, parts_json, content_hash, state, created_ms, origin_json) VALUES (?1,?2,?3,?4,?5,?6,'waiting',?7,?8) ON CONFLICT(session_id, message_id) DO UPDATE SET position=?3, delivery=?4, parts_json=?5, content_hash=?6, origin_json=?8",
    )?;
    let mut moves = conn.prepare_cached(
        "UPDATE ui_queue SET position=?3, delivery=?4 WHERE session_id=?1 AND message_id=?2",
    )?;
    for (position, message) in (0_i64..).zip(&queue.messages) {
        // The hash of what was sent, then that of an edited content.
        let mut hashes = message.sent_hash.clone();
        if message.content_hash != hashes {
            hashes = format!("{hashes} {}", message.content_hash);
        }
        let origin = message.origin.as_ref().map(Value::to_string);
        let row = (
            position,
            message.delivery.as_str().to_string(),
            hashes,
            origin,
        );
        match stored.get(&message.id) {
            Some(was) if *was == row => continue,
            // Only its place changed: the content, which may be large, stays as it is.
            Some(was) if was.2 == row.2 && was.3 == row.3 => {
                moves.execute(params![id, message.id, row.0, row.1])?;
                continue;
            }
            _ => {}
        }
        let (position, delivery, hashes, origin) = row;
        write.execute(params![
            id,
            message.id,
            position,
            delivery,
            json(&message.parts),
            hashes,
            message.created_ms,
            origin,
        ])?;
    }
    Ok(())
}

/// Read the messages of session `id` that wait into `queue`, and what became of the others.
pub(crate) fn read_rows(
    conn: &Connection,
    id: &str,
    queue: &mut QueueState,
) -> Result<(), super::store::StoreError> {
    let mut rows = conn.prepare(
        "SELECT message_id, content_hash, state, delivery, parts_json, created_ms, origin_json FROM ui_queue WHERE session_id=?1 ORDER BY position",
    )?;
    let mut rows = rows.query([id])?;
    let mut left = VecDeque::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let hashes: String = row.get(1)?;
        let sent_hash = hashes.split(' ').next().unwrap_or_default().to_string();
        let how = match row.get::<_, String>(2)?.as_str() {
            "waiting" => {
                let origin: Option<String> = row.get(6)?;
                queue.messages.push(Arc::new(QueuedMessage {
                    id,
                    parts: serde_json::from_str(&row.get::<_, String>(4)?)?,
                    delivery: Delivery::parse(&row.get::<_, String>(3)?).unwrap_or(Delivery::Queue),
                    content_hash: hashes
                        .split(' ')
                        .next_back()
                        .unwrap_or_default()
                        .to_string(),
                    sent_hash,
                    created_ms: row.get(5)?,
                    origin: origin.map(|text| serde_json::from_str(&text)).transpose()?,
                }));
                continue;
            }
            "delivered" => Gone::Delivered(None),
            "blocked" => Gone::Blocked,
            _ => Gone::Removed,
        };
        left.push_back((id, Left { sent_hash, how }));
    }
    queue.left = Arc::new(left);
    queue.released_if_empty();
    Ok(())
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub(crate) enum QueueError {
    #[error("a message needs at least one content part")]
    Empty,
    #[error("a message id has 1 to {MAX_ID_CHARS} characters of A-Z, a-z, 0-9, '.', '_' and '-'")]
    InvalidId,
    /// Its id is known with this content: nothing was added.
    #[error("the message '{0}' was sent already")]
    Repeated(String),
    #[error("the message '{0}' was sent already with other content")]
    Conflict(String),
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
    #[error("{}", .0.message)]
    Session(UiError),
}

impl From<UiError> for QueueError {
    fn from(error: UiError) -> Self {
        Self::Session(error)
    }
}

#[cfg(test)]
thread_local! {
    /// How often this thread made the JSON of a message's content.
    pub(super) static JSON_MADE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn json(parts: &[ContentPart]) -> String {
    #[cfg(test)]
    JSON_MADE.with(|made| made.set(made.get() + 1));
    serde_json::to_string(parts).expect("content parts are JSON")
}

fn content_hash(parts: &[ContentPart]) -> String {
    format!("{:x}", Sha256::digest(json(parts)))
}

/// A message as clients see it.
pub(crate) fn waiting(at: usize, message: &QueuedMessage) -> WaitingMessage {
    WaitingMessage {
        message_id: message.id.clone(),
        position: at as u64,
        delivery: message.delivery,
        parts: message.parts.clone(),
        created_at: rfc3339(message.created_ms),
    }
}

impl QueueState {
    pub(crate) fn messages(&self) -> &[Arc<QueuedMessage>] {
        &self.messages
    }

    pub(crate) fn held(&self) -> Option<HoldReason> {
        self.held
    }

    /// The first reason stays: a restart after a cancel does not hide the cancel. An empty queue
    /// is not held.
    pub(crate) fn hold(&mut self, reason: HoldReason) {
        if !self.messages.is_empty() && self.held.is_none() {
            self.held = Some(reason);
            self.note(QueueChange::Held, None);
        }
    }

    /// The user continues: the next message may run.
    pub(crate) fn resume(&mut self) {
        if self.held.take().is_some() {
            self.note(QueueChange::Released, None);
        }
    }

    /// A turn ended for `reason`. What it did not take of the steered messages is queued.
    pub(crate) fn turn_ended(&mut self, reason: StopReason) {
        self.no_turn();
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

    /// No running turn can take a message: the steered ones wait for a turn of their own.
    pub(crate) fn no_turn(&mut self) {
        for at in 0..self.steers().len() {
            Arc::make_mut(&mut self.messages[at]).delivery = Delivery::Queue;
            self.note(QueueChange::Updated, Some(at));
        }
    }

    /// The message that runs next: the first one, unless the queue is held.
    pub(crate) fn next(&self) -> Option<&Arc<QueuedMessage>> {
        self.messages.first().filter(|_| self.held.is_none())
    }

    /// The messages for the running turn, in order.
    pub(crate) fn steers(&self) -> &[Arc<QueuedMessage>] {
        let steers = self.messages.iter();
        let count = steers.take_while(|m| m.delivery == Delivery::Steer).count();
        &self.messages[..count]
    }

    /// Take `message` out to give it to the agent, if it is still there as it was seen.
    pub(crate) fn take(&mut self, message: &QueuedMessage) -> bool {
        self.leave(message, Gone::Delivered(None))
    }

    /// Take `message` out because the input check refused it, if it is still there as it was seen.
    pub(crate) fn block(&mut self, message: &QueuedMessage) -> bool {
        self.leave(message, Gone::Blocked)
    }

    fn leave(&mut self, message: &QueuedMessage, how: Gone) -> bool {
        let Some(at) = self.messages.iter().position(|m| **m == *message) else {
            return false;
        };
        self.messages.remove(at);
        let id = &message.id;
        let (what, reason) = match how {
            Gone::Delivered(_) => (QueueChange::Delivered, None),
            Gone::Removed => (QueueChange::Removed, None),
            Gone::Blocked => (QueueChange::Removed, Some(QueueReason::Blocked)),
        };
        let sent_hash = message.sent_hash.clone();
        let left = Arc::make_mut(&mut self.left);
        left.push_back((id.clone(), Left { sent_hash, how }));
        if left.len() > MAX_LEFT {
            left.pop_front();
        }
        self.changes.push(Change {
            what,
            message: None,
            message_id: Some(id.clone()),
            held: self.held.is_some(),
            reason,
        });
        self.released_if_empty();
        true
    }

    fn left_of(&self, id: &str) -> Option<&Left> {
        let mut left = self.left.iter();
        left.find(|(known, _)| known == id).map(|(_, left)| left)
    }

    /// What became of the message `id`, when it has left.
    pub(crate) fn gone(&self, id: &str) -> Option<&Gone> {
        self.left_of(id).map(|left| &left.how)
    }

    #[cfg(test)]
    pub(crate) fn add(
        &mut self,
        parts: Vec<ContentPart>,
        delivery: Delivery,
    ) -> Result<Arc<QueuedMessage>, QueueError> {
        self.send(NewMessage {
            id: None,
            parts,
            delivery,
            origin: None,
        })
    }

    /// Add a message. One whose id is known changes nothing and is an error, which says whether it
    /// is the same message.
    pub(crate) fn send(&mut self, new: NewMessage) -> Result<Arc<QueuedMessage>, QueueError> {
        let NewMessage {
            id,
            parts,
            delivery,
            origin,
        } = new;
        if parts.is_empty() {
            return Err(QueueError::Empty);
        }
        let hash = content_hash(&parts);
        let id = match id {
            None => uuid::Uuid::new_v4().to_string(),
            Some(id) => {
                let allowed = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
                if !(1..=MAX_ID_CHARS).contains(&id.len()) || !id.chars().all(allowed) {
                    return Err(QueueError::InvalidId);
                }
                let waits = self.messages.iter().find(|m| m.id == id);
                let known = waits.map(|m| &m.sent_hash);
                let known = known.or(self.left_of(&id).map(|left| &left.sent_hash));
                match known {
                    None => id,
                    Some(known) if *known == hash => return Err(QueueError::Repeated(id)),
                    Some(_) => return Err(QueueError::Conflict(id)),
                }
            }
        };
        if self.messages.len() >= MAX_MESSAGES {
            return Err(QueueError::Full);
        }
        self.fits(0, &parts)?;
        let message = Arc::new(QueuedMessage {
            id,
            content_hash: hash.clone(),
            sent_hash: hash,
            parts,
            delivery,
            created_ms: super::store::SessionStore::now_ms(),
            origin,
        });
        let at = match delivery {
            Delivery::Steer => self.steers().len(),
            Delivery::Queue => self.messages.len(),
        };
        self.messages.insert(at, message.clone());
        self.note(QueueChange::Added, Some(at));
        Ok(message)
    }

    /// Change a waiting message. Without a new position it keeps its place, except that one whose
    /// delivery changes becomes the last of the steered messages, or the first of the queued ones.
    pub(crate) fn change(
        &mut self,
        id: &str,
        edit: Edit,
    ) -> Result<Arc<QueuedMessage>, QueueError> {
        let at = self.find(id)?;
        let mut message = self.messages[at].clone();
        if edit.seen.is_some_and(|seen| seen != message.content_hash) {
            return Err(QueueError::Changed {
                id: id.to_string(),
                content_hash: message.content_hash.clone(),
            });
        }
        if let Some(parts) = edit.parts {
            if parts.is_empty() {
                return Err(QueueError::Empty);
            }
            self.fits(json(&message.parts).len(), &parts)?;
            let changed = Arc::make_mut(&mut message);
            changed.content_hash = content_hash(&parts);
            changed.parts = parts;
            changed.origin = edit.origin;
        }
        let before = self.messages.remove(at);
        let moved = edit.delivery.is_some_and(|new| new != before.delivery);
        if moved {
            Arc::make_mut(&mut message).delivery = edit.delivery.unwrap_or(before.delivery);
        }
        let steers = self.steers().len();
        let places = match message.delivery {
            Delivery::Steer => 0..=steers,
            Delivery::Queue => steers..=self.messages.len(),
        };
        let to = match edit.position {
            Some(to) => usize::try_from(to).unwrap_or(usize::MAX),
            None if moved => steers,
            None => at,
        };
        let to = to.clamp(*places.start(), *places.end());
        self.messages.insert(to, message.clone());
        if to != at || message != before {
            self.note(QueueChange::Updated, Some(to));
        }
        Ok(message)
    }

    #[cfg(test)]
    pub(crate) fn edit(
        &mut self,
        id: &str,
        parts: Vec<ContentPart>,
        seen: Option<&str>,
    ) -> Result<Arc<QueuedMessage>, QueueError> {
        let edit = Edit {
            parts: Some(parts),
            seen: seen.map(str::to_string),
            ..Edit::default()
        };
        self.change(id, edit)
    }

    #[cfg(test)]
    pub(crate) fn set_delivery(
        &mut self,
        id: &str,
        delivery: Delivery,
    ) -> Result<Arc<QueuedMessage>, QueueError> {
        let edit = Edit {
            delivery: Some(delivery),
            ..Edit::default()
        };
        self.change(id, edit)
    }

    pub(crate) fn remove(&mut self, id: &str) -> Result<Arc<QueuedMessage>, QueueError> {
        let message = self.messages[self.find(id)?].clone();
        self.leave(&message, Gone::Removed);
        Ok(message)
    }

    // ----- what is told -----

    fn note(&mut self, what: QueueChange, at: Option<usize>) {
        self.changes.push(Change {
            what,
            message: at.map(|at| waiting(at, &self.messages[at])),
            message_id: at.map(|at| self.messages[at].id.clone()),
            held: self.held.is_some(),
            reason: self
                .held
                .filter(|_| what == QueueChange::Held)
                .map(QueueReason::from),
        });
    }

    /// The events of the changes since the last call. A message delivered in them began `starts`,
    /// the turn that starts in the same commit; without one it was given to `running`.
    pub(crate) fn told(
        &mut self,
        starts: Option<&str>,
        running: Option<&str>,
    ) -> Vec<(String, Value)> {
        let turn = starts.or(running);
        let changes = std::mem::take(&mut self.changes);
        changes
            .into_iter()
            .map(|change| {
                let delivered = change.what == QueueChange::Delivered;
                let id = change.message_id.as_deref().filter(|_| delivered);
                let left = id.and_then(|id| {
                    let mut left = Arc::make_mut(&mut self.left).iter_mut();
                    left.find(|(known, _)| known == id)
                });
                if let Some((_, left)) = left {
                    left.how = Gone::Delivered(turn.map(str::to_string));
                }
                let event = QueueChanged {
                    change: change.what,
                    message: change.message,
                    message_id: change.message_id,
                    delivered_as: delivered.then_some(match starts {
                        Some(_) => DeliveredAs::Prompt,
                        None => DeliveredAs::Steer,
                    }),
                    turn_id: turn.filter(|_| delivered).map(str::to_string),
                    held: change.held,
                    reason: change.reason,
                };
                (kind::QUEUE_CHANGED.to_string(), payload(&event))
            })
            .collect()
    }

    pub(crate) fn untold(&self) -> bool {
        !self.changes.is_empty()
    }

    pub(crate) fn view(&self) -> QueueView {
        let messages = self.messages.iter().enumerate();
        QueueView {
            held: self.held.is_some(),
            reason: self.held,
            messages: messages.map(|(at, m)| waiting(at, m)).collect(),
        }
    }

    pub(crate) fn position(&self, id: &str) -> Option<u64> {
        let at = self.messages.iter().position(|message| message.id == id)?;
        Some(at as u64)
    }

    fn released_if_empty(&mut self) {
        if self.messages.is_empty() {
            self.resume();
        }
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
        at.ok_or_else(|| match self.gone(id) {
            Some(Gone::Delivered(_)) => QueueError::Taken(id.to_string()),
            _ => QueueError::Unknown(id.to_string()),
        })
    }
}
