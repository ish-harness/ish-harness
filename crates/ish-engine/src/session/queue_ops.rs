//! The operations on the messages that wait, and who a turn is for.

use super::commands::{parse_message, Asked, WorkspaceCommands};
use super::queue::{waiting, Edit, Gone, NewMessage, QueueError, QueueState, QueuedMessage};
use super::Session;
use ish_data_plane::events::{
    kind, ContentPart, CoreEvent, Delivery, EnqueueRequest, EnqueueState, Enqueued, ItemKind,
    QueueChange, QueueResumed, QueuedChange, QueuedMessage as WaitingMessage, UiError, UiErrorCode,
};
use serde_json::Value;
use std::sync::Arc;

/// The running turn, or the last one.
#[derive(Debug, Clone, Default)]
pub(super) struct TurnOwner {
    pub turn_id: Option<String>,
    /// Who sent the message it is for.
    pub origin: Option<Value>,
}

tokio::task_local! {
    static ORIGIN: Value;
}

/// Runs `request`, one of a client of this host, as `origin`: the messages it sends keep it, and
/// their turns are built for it ([`super::TurnBuild::origin`]).
pub async fn with_origin<F: std::future::Future>(origin: Value, request: F) -> F::Output {
    ORIGIN.scope(origin, request).await
}

pub(super) fn origin() -> Option<Value> {
    ORIGIN.try_with(Clone::clone).ok()
}

/// How many events a search of the log reads at a time.
const PAGE: usize = 500;

impl QueueError {
    /// As a caller that named the message `id` gets it.
    fn told(self, id: &str) -> UiError {
        let message = self.to_string();
        match self {
            Self::Session(error) => error,
            Self::Empty | Self::TooLarge | Self::InvalidId => {
                UiError::new(UiErrorCode::InvalidArgument, message)
            }
            Self::Full => UiError::invalid_request(message),
            Self::Unknown(_) | Self::Taken(_) => {
                UiError::item_not_found(ItemKind::QueuedMessage, id)
            }
            Self::Repeated(_) | Self::Conflict(_) | Self::Changed { .. } => {
                UiError::new(UiErrorCode::Conflict, message)
            }
        }
    }
}

/// `wanted`, unless the message is not one the running turn takes: it is queued then.
fn delivery(wanted: Delivery, sender: Option<&Value>, turn: Option<&TurnOwner>) -> Delivery {
    match turn {
        Some(turn) if turn.origin.as_ref() == sender => wanted,
        _ => Delivery::Queue,
    }
}

/// A command is a turn of its own: no running turn takes it.
fn is_command(parts: &[ContentPart], commands: Option<&dyn WorkspaceCommands>) -> bool {
    commands.is_some_and(|workspace| parse_message(parts, workspace).is_some())
}

impl Session {
    /// The one place every change of the queue is told: its events are stored with it, before
    /// those of what it led to.
    pub(super) fn tell_queue(&self, queue: &mut QueueState, events: &mut Vec<(String, Value)>) {
        let start = events.iter().find(|(kind, _)| kind == kind::TURN_START);
        let starts = start
            .and_then(|(_, payload)| payload["turn_id"].as_str())
            .map(str::to_string);
        let mut turn = self.turn_owner.lock();
        if starts.is_some() {
            turn.turn_id.clone_from(&starts);
        }
        if queue.untold() {
            let told = queue.told(starts.as_deref(), turn.turn_id.as_deref());
            events.splice(0..0, told);
        }
    }

    /// Leave a message for the running turn or for after it. Without a running turn it starts one,
    /// unless the queue is held.
    pub(super) async fn send_message(
        self: &Arc<Self>,
        mut new: NewMessage,
    ) -> Result<Arc<QueuedMessage>, QueueError> {
        self.refuse_closed()?;
        new.parts = self.accepted_parts(new.parts, new.origin.as_ref()).await?;
        if !matches!(self.asked(&new.parts), Asked::Text) {
            new.delivery = Delivery::Queue;
        }
        self.change_queue_of(|queue, turn| {
            new.delivery = delivery(new.delivery, new.origin.as_ref(), turn);
            queue.send(new)
        })
    }

    pub(super) async fn edit_message(
        self: &Arc<Self>,
        id: &str,
        mut edit: Edit,
    ) -> Result<WaitingMessage, QueueError> {
        self.refuse_closed()?;
        if let Some(parts) = edit.parts.take() {
            let parts = self.accepted_parts(parts, edit.origin.as_ref()).await?;
            edit.parts = Some(parts);
        }
        let commands = self.workspace_commands();
        self.change_queue_of(|queue, turn| {
            let message = queue.messages().iter().find(|m| m.id == id);
            if let Some(message) = message {
                let sender = match edit.parts {
                    Some(_) => edit.origin.as_ref(),
                    None => message.origin.as_ref(),
                };
                // (Also of one that is steered already: the running turn may not be its new sender's.)
                let mut wanted = edit.delivery.unwrap_or(message.delivery);
                let parts = edit.parts.as_ref().unwrap_or(&message.parts);
                if is_command(parts, commands.as_deref()) {
                    wanted = Delivery::Queue;
                }
                edit.delivery = Some(delivery(wanted, sender, turn));
            }
            let changed = queue.change(id, edit)?;
            let at = queue.position(id).unwrap_or_default();
            Ok(waiting(at as usize, &changed))
        })
    }

    pub(super) async fn enqueue_message(
        self: &Arc<Self>,
        request: EnqueueRequest,
    ) -> Result<Enqueued, UiError> {
        let EnqueueRequest {
            parts,
            delivery,
            message_id,
        } = request;
        let last = self.idle_since();
        let sent = self
            .send_message(NewMessage {
                id: message_id,
                parts,
                delivery,
                origin: origin(),
            })
            .await;
        let id = match sent {
            Ok(message) => message.id.clone(),
            Err(QueueError::Repeated(id)) => id,
            Err(error) => return Err(error.told("")),
        };
        if let Some(last) = last {
            self.started_with(&id, &last).await?;
        }
        let (gone, position, held) = {
            let queue = &self.state.lock().queue;
            let gone = queue.gone(&id).cloned();
            (gone, queue.position(&id), queue.held().is_some())
        };
        let turn_id = match gone {
            Some(Gone::Blocked) => {
                return Err(UiError::new(
                    UiErrorCode::InvalidArgument,
                    format!("the input check refused the message '{id}'"),
                ))
            }
            Some(Gone::Delivered(Some(turn_id))) => Some(turn_id),
            Some(Gone::Delivered(None)) => self.delivered_to(&id)?,
            Some(Gone::Removed) | None => None,
        };
        Ok(Enqueued {
            message_id: id,
            state: if turn_id.is_some() {
                EnqueueState::Started
            } else {
                EnqueueState::Waiting
            },
            position,
            turn_id,
            held,
        })
    }

    pub(super) async fn update_message(
        self: &Arc<Self>,
        id: &str,
        change: QueuedChange,
    ) -> Result<WaitingMessage, UiError> {
        let edit = Edit {
            parts: change.parts,
            delivery: change.delivery,
            position: change.position,
            origin: origin(),
            seen: None,
        };
        let changed = self.edit_message(id, edit).await;
        changed.map_err(|error| error.told(id))
    }

    pub(super) fn remove_message(self: &Arc<Self>, id: &str) -> Result<(), UiError> {
        let removed = self.change_queue(|queue| queue.remove(id));
        removed.map(drop).map_err(|error| error.told(id))
    }

    /// Let the queue go on.
    pub(super) async fn resume_messages(self: &Arc<Self>) -> Result<QueueResumed, UiError> {
        let last = self.idle_since();
        let next = self.change_queue(|queue| {
            queue.resume();
            Ok(queue.next().map(|next| next.id.clone()))
        });
        let mut next = next.map_err(|error| error.told(""))?;
        let mut turn_id = None;
        if let Some(last) = last {
            // The first the input check lets through begins the turn.
            while let Some(id) = next.take() {
                match self.started_with(&id, &last).await? {
                    Some(Gone::Delivered(turn)) => turn_id = turn,
                    Some(Gone::Removed | Gone::Blocked) => {
                        let state = self.state.lock();
                        next = state.queue.next().map(|next| next.id.clone());
                    }
                    None => {}
                }
            }
        }
        let held = self.state.lock().queue.held().is_some();
        Ok(QueueResumed { held, turn_id })
    }

    /// `Some` when no turn runs: the last one that did.
    fn idle_since(&self) -> Option<Option<String>> {
        let active = self.active.lock();
        let idle = active.is_none();
        idle.then(|| self.turn_owner.lock().turn_id.clone())
    }

    /// Wait while the waiting message `id` is the one a turn is being started for, in a session
    /// whose last turn was `last`, and say what became of it; `None`: it waits.
    /// `Err`: the session ended before that turn began (the store refused its start).
    async fn started_with(&self, id: &str, last: &Option<String>) -> Result<Option<Gone>, UiError> {
        let mut log = self.seq_tx.subscribe();
        loop {
            // A start that failed leaves no event: it lets go of the turn's slot.
            let over = self.turn_over.notified();
            tokio::pin!(over);
            over.as_mut().enable();
            if let Some(gone) = self.state.lock().queue.gone(id) {
                return Ok(Some(gone.clone()));
            }
            self.refuse_closed()?;
            {
                let queue = &self.state.lock().queue;
                let another = self.turn_owner.lock().turn_id != *last;
                if another || queue.next().is_none_or(|next| next.id != id) {
                    // (It may have left the queue since, or the start failed just now.)
                    let gone = queue.gone(id).cloned();
                    return match gone {
                        Some(gone) => Ok(Some(gone)),
                        None => self.refuse_closed().map(|()| None),
                    };
                }
            }
            tokio::select! {
                _ = log.changed() => {}
                () = &mut over => {}
                () = self.closing.cancelled() => {
                    self.refuse_closed()?;
                    return Err(super::closed_refusal(&self.id));
                }
            }
        }
    }

    /// The turn the message `id` was delivered to, from the log.
    fn delivered_to(&self, id: &str) -> Result<Option<String>, UiError> {
        let of = |event: &CoreEvent| {
            event.kind == kind::QUEUE_CHANGED
                && event.payload["change"] == QueueChange::Delivered.as_str()
                && event.payload["message_id"] == id
        };
        let mut after = 0;
        loop {
            let page = self.host.store.events_after(&self.id, after, PAGE);
            let page = page.map_err(super::ui_store_error)?;
            let Some(last) = page.last() else {
                return Ok(None);
            };
            after = last.sequence;
            if let Some(event) = page.iter().find(|event| of(event)) {
                return Ok(event.payload_str("turn_id").map(str::to_string));
            }
        }
    }
}
