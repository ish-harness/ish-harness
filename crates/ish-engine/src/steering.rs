//! The points at which a run can be left, saved and spoken to.
//!
//! A **safe point** is reached before every model request, and before a run ends with a final
//! answer. Every tool call made so far then has its result in the history, so what the history
//! holds can be stored and continued from, and a message added there never lands between a call
//! and its result.
//!
//! At each one the loop hands its history to the [`SafePoints`] of the run, which stores it; and
//! it takes the messages the user sent meanwhile ("steering"). They are not taken before the
//! last request the turn limit allows (its reply cannot act any more). At a final answer they are,
//! and the run goes on with them. What the loop does not take stays with the source.
//!
//! A message is held to what a prompt is held to: the model's image limits and the `input`
//! guardrail. One that fails is not given to the model and the run goes on without it.

use crate::types::{parts_text, ChatMessage, MessagePart};
use crate::{prepare_prompt, CoreRunner};
use ish_data_plane::approvals::RunSpent;
use std::sync::Arc;

/// One message for the running turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Steer {
    pub id: String,
    pub parts: Vec<MessagePart>,
}

/// What a run hands over at a safe point.
pub struct SafePoint<'a> {
    pub history: &'a mut Vec<ChatMessage>,
    /// Messages of [`SafePoints::waiting`] that may be given to the model, checked and prepared.
    pub steers: Vec<(String, ChatMessage)>,
    /// Those that may not, and why.
    pub refused: Vec<(String, String)>,
    /// What the run has used so far.
    pub spent: RunSpent,
}

/// How a run goes on after a safe point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continue {
    /// With the history as it is now.
    On,
    /// Not at all: whoever started it builds it again (its tools or model changed) and goes on
    /// from this history and this `spent`. The result of this run is not the turn's.
    Rebuild,
}

/// Called on the run's task. A run that has them was given a prompt that is checked already (the
/// `input` guardrail).
pub trait SafePoints: Send + Sync {
    /// The messages waiting for this run, oldest first.
    fn waiting(&self) -> Vec<Steer>;
    /// Store the history, with the steered messages that still stand as they were seen, and
    /// record their delivery, all in one write. The messages stored that way are added to the
    /// run's history; the others were not given.
    fn reached(&self, point: SafePoint<'_>) -> Continue;
    /// Store the history before the calls of its last message run. They have no result in it: a
    /// process that ends while one runs (or waits for the user) leaves them open.
    fn calling(&self, history: &mut Vec<ChatMessage>);
    /// The history was rewritten (a compaction): it does not go on from what was stored.
    fn rewritten(&self);
}

/// What the loop does after a safe point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AfterPoint {
    /// Nothing was added.
    Same,
    Steered,
    Rebuild,
}

impl CoreRunner {
    /// Reach a safe point; `steer`: messages may be taken at it. An `answered` run is about to
    /// end: without a message for it there is nothing to store yet (the end stores it).
    pub(crate) async fn safe_point(
        &self,
        history: &mut Vec<ChatMessage>,
        spent: RunSpent,
        steer: bool,
        answered: bool,
    ) -> AfterPoint {
        let Some(points) = self.config.safe_points.clone() else {
            return AfterPoint::Same;
        };
        let (mut steers, mut refused) = (Vec::new(), Vec::new());
        for Steer { id, parts } in steer.then(|| points.waiting()).into_iter().flatten() {
            match self.checked_steer(parts).await {
                Ok(parts) => steers.push((
                    id,
                    ChatMessage {
                        role: "user".to_string(),
                        content: parts,
                        name: None,
                        tool_calls: None,
                        tool_call_id: None,
                    },
                )),
                Err(reason) => refused.push((id, reason)),
            }
        }
        if answered && steers.is_empty() && refused.is_empty() {
            return AfterPoint::Same;
        }
        let before = history.len();
        let point = SafePoint {
            history,
            steers,
            refused,
            spent,
        };
        match points.reached(point) {
            Continue::Rebuild => AfterPoint::Rebuild,
            Continue::On if history.len() > before => AfterPoint::Steered,
            Continue::On => AfterPoint::Same,
        }
    }

    /// The history is one that was rewritten.
    pub(crate) fn history_rewritten(&self) {
        if let Some(points) = &self.config.safe_points {
            points.rewritten();
        }
    }

    async fn checked_steer(&self, parts: Vec<MessagePart>) -> Result<Vec<MessagePart>, String> {
        let limits = self.model.resolved_limits().image_limits;
        let has_image = |part: &MessagePart| matches!(part, MessagePart::Image { .. });
        let parts = if parts.iter().any(has_image) {
            tokio::task::spawn_blocking(move || prepare_prompt(parts, limits))
                .await
                .map_err(|error| format!("preparing the message: {error}"))?
        } else {
            prepare_prompt(parts, limits)
        }
        .map_err(|error| error.to_string())?;
        if parts.is_empty() {
            return Err("the message is empty".to_string());
        }
        self.config
            .guardrails
            .check_typed("input", &parts_text(&parts))
            .map_err(|violation| {
                crate::CoreRunnerError::GuardrailViolation(violation).to_string()
            })?;
        Ok(parts)
    }
}

pub type SharedSafePoints = Arc<dyn SafePoints>;
