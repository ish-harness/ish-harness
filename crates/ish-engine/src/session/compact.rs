//! Compacting a session's conversation on request, and what the log says of any compaction.
//!
//! A compaction and a turn both replace the session's conversation, so one is refused while the
//! other runs: the compaction takes the session's turn slot. While it runs a prompt is refused like
//! one sent during a turn, a message waits for its end, [`Session::cancel`] ends it, and a close
//! waits for it as it does for a turn.
//!
//! The log has `compaction_started` when the model is asked, and exactly one `compaction` after it,
//! however it ends.

use super::queue::HoldReason;
use super::store::archive_texts;
use super::turn::{mask_value, masked_history, SessionScope};
use super::{shutting_down, ActiveTurn, Session};
use crate::turn_loop::{CompactReport, CompactRequest};
use crate::types::{ChatMessage, StreamEvent};
use crate::{models::ModelError, CoreRunner, CoreRunnerError};
use futures::FutureExt as _;
use ish_data_plane::events::{
    kind, limits, payload, CompactStatus, Compacted, CompactionEnded, CompactionStarted,
    CompactionTrigger, UiError, UiErrorCode,
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// A compaction that ran to its end, or was cancelled.
#[derive(Debug)]
pub(super) struct Compaction {
    pub answer: Compacted,
    /// What it did; `None` when it was cancelled.
    pub report: Option<CompactReport>,
}

/// `details.reason` of the refusal to compact a conversation that a summary would not make shorter.
pub(super) const NOTHING_TO_COMPACT: &str = "nothing_to_compact";

fn refused_key(error: &CoreRunnerError) -> bool {
    let CoreRunnerError::ModelFailure(error) = error else {
        return false;
    };
    let status = match error.cause() {
        ModelError::ProviderResponse { status, .. } => *status,
        _ => None,
    };
    status == Some(401)
}

fn within_limit(instructions: Option<&str>) -> Result<(), UiError> {
    let most = limits::COMPACT_INSTRUCTIONS_CHARS;
    if instructions.is_some_and(|text| text.chars().count() > most) {
        return Err(UiError::invalid_argument(format!(
            "the instructions of a compaction have at most {most} characters"
        ))
        .with_details(json!({ "max_characters": most })));
    }
    Ok(())
}

impl Session {
    /// Compact the conversation now, with what the user wants of the summary, by the engine's own
    /// compaction and the session's model. The calls it makes are in the log as `usage`, and the
    /// new conversation is stored in one commit with the `compaction` event. A failure (the model's
    /// own error) or a cancel leaves the conversation as it was. Once started it goes on without its
    /// caller.
    pub async fn compact(
        self: &Arc<Self>,
        instructions: Option<&str>,
    ) -> Result<Compacted, UiError> {
        Ok(self.compact_now(instructions).await?.answer)
    }

    pub(super) async fn compact_now(
        self: &Arc<Self>,
        instructions: Option<&str>,
    ) -> Result<Compaction, UiError> {
        self.refuse_closed()?;
        within_limit(instructions)?;
        let instructions = instructions.map(str::to_string);
        let slot = {
            let mut active = self.active.lock();
            // as for a prompt: a close that began meanwhile sees this or is seen here
            self.refuse_closed()?;
            if active.is_some() {
                return Err(UiError::turn_running());
            }
            let (mut turn, slot) = ActiveTurn::new(CancellationToken::new());
            turn.compaction = true;
            *active = Some(turn);
            slot
        };
        let session = self.clone();
        let life = self.host.life.upgrade();
        let work = tokio::spawn(async move {
            let _life = life;
            let scope = SessionScope::of(&session);
            let work = Box::pin(scope.run(session.compact_inner(instructions, &slot.cancel)));
            let outcome = std::panic::AssertUnwindSafe(work).catch_unwind().await;
            // (one that ended has ended it)
            session.end_compaction(CompactStatus::Failed, "an internal error");
            // as after a cancelled turn, the messages that wait stay until the user goes on
            if slot.cancel.is_cancelled() && session.refuse_closed().is_ok() {
                let _ = session.commit::<_, UiError>(|state, _| {
                    state.queue.hold(HoldReason::Cancelled);
                    Ok(())
                });
            }
            session.finish_turn(&slot.done);
            session.run_waiting();
            match outcome {
                Ok(outcome) => outcome,
                Err(panic) => std::panic::resume_unwind(panic),
            }
        });
        match work.await {
            Ok(outcome) => outcome,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => Err(shutting_down()),
        }
    }

    /// The same for a turn that holds the slot already, until `cancel` cancels it.
    pub(super) async fn compact_in_turn(
        self: &Arc<Self>,
        instructions: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Compaction, UiError> {
        within_limit(instructions.as_deref())?;
        Box::pin(self.compact_inner(instructions, cancel)).await
    }

    async fn compact_inner(
        self: &Arc<Self>,
        instructions: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Compaction, UiError> {
        let (history, archives) = {
            let state = self.state.lock();
            (state.history.clone(), state.context_archives.clone())
        };
        // the summary replaces the conversation: nothing of it is left out in silence
        let history: Vec<ChatMessage> = (history.iter())
            .map(|message| ChatMessage::deserialize(&**message))
            .collect::<Result<_, _>>()
            .map_err(|error| {
                UiError::invalid_request(format!(
                    "a message of the conversation cannot be read: {error}"
                ))
            })?;
        let agent = self.agent_now(cancel)?;
        let archives = Arc::new(Mutex::new(archive_texts(&archives)));
        let tools = self.run_tools(agent.tools, self.cwd()).await;
        let barrier = agent.config.artifact_barrier.clone().unwrap_or_default();
        let mut config = agent.config;
        config.context_archives = Some(archives.clone());
        config.meter = Some(self.meter.clone());
        let usage_scope = config.usage_scope.clone();
        let runner = CoreRunner::with_config(agent.model, tools, config.max_turns, barrier, config);
        let messages = history.len();
        let request = CompactRequest {
            system_prompt: agent.system_prompt,
            history,
            instructions,
            reported_tokens: self.meter.read().used,
        };
        // `usage` is logged as it is spent; the compaction with the conversation it leaves
        let id = uuid::Uuid::new_v4().to_string();
        let mut compaction = Value::Null;
        let mut context_used = 0;
        let mut on_event = |event: StreamEvent| match event.event_type.as_str() {
            kind::COMPACTION_STARTED => {
                context_used = event.data["context_used_before"].as_u64().unwrap_or(0);
                self.start_compaction(&id, CompactionTrigger::Requested);
            }
            kind::COMPACTION => compaction = event.data,
            _ => self.ingest(event),
        };
        let run = runner.compact_on_request(request, &mut on_event, Some(cancel));
        let outcome = Box::pin(self.meter.measure(usage_scope.as_deref(), run)).await;
        // What the turn's agent asked of its host is over.
        if let Some(host) = &agent.host {
            host.finish();
        }
        // that this usage was streamed says nothing of the next turn's
        self.usage_streamed.store(false, Ordering::SeqCst);
        let ended = |status, after: usize, before, used| Compacted {
            compaction_id: id.clone(),
            status,
            messages_before: messages as u64,
            messages_after: after as u64,
            context_used_before: before,
            context_used: used,
        };
        let report = match outcome {
            Ok(report) => report,
            Err(error) => {
                let status = if error.is_cancelled() {
                    CompactStatus::Cancelled
                } else {
                    CompactStatus::Failed
                };
                let _ = self.commit::<_, UiError>(|state, _| {
                    // the calls it made were billed
                    state.set_meter(self.meter.read());
                    Ok(())
                });
                let started = self.end_compaction(status, &error.to_string());
                if status == CompactStatus::Failed {
                    let mut failure = error.event_payload();
                    if let Some(host) = &agent.host {
                        failure = host.error_payload(failure);
                    }
                    // a key the provider refuses is one to replace, as one that is missing
                    if refused_key(&error) {
                        failure["code"] = json!("auth_required");
                    }
                    return Err(self.compact_error(failure, started));
                }
                return Ok(Compaction {
                    answer: ended(status, messages, context_used, context_used),
                    report: None,
                });
            }
        };
        if !report.compacted {
            return Err(UiError::unavailable(
                NOTHING_TO_COMPACT,
                "there is nothing to compact: the conversation is short enough as it is",
            ));
        }
        self.store_compaction(&id, compaction, &report, archives.lock().clone())?;
        let (before, used) = (report.context_used_before, report.context_used);
        Ok(Compaction {
            answer: ended(
                CompactStatus::Completed,
                report.messages_after,
                before,
                used,
            ),
            report: Some(report),
        })
    }

    /// The error of a compaction that failed as `failure` says, as a run's; `asked`: the model was asked.
    fn compact_error(&self, mut failure: Value, asked: bool) -> UiError {
        let hider = self.hider();
        mask_value(&mut failure, &hider);
        let code = match failure["code"].as_str() {
            _ if !asked => UiErrorCode::InvalidArgument,
            Some("auth_required") => UiErrorCode::AuthRequired,
            Some("context_overflow") => UiErrorCode::ContextOverflow,
            _ => UiErrorCode::ModelFailure,
        };
        let message = failure["message"].as_str().unwrap_or_default();
        UiError::new(code, message).with_details(failure["details"].take())
    }

    /// The new conversation, what it cost and the event that says so, in one write.
    fn store_compaction(
        &self,
        id: &str,
        mut compaction: Value,
        report: &CompactReport,
        archives: std::collections::BTreeMap<String, String>,
    ) -> Result<(), UiError> {
        let ended = payload(&CompactionEnded {
            compaction_id: id.to_string(),
            status: CompactStatus::Completed,
            context_used_before: Some(report.context_used_before),
            context_used: Some(report.context_used),
            error: None,
        });
        if let (Some(event), Value::Object(ended)) = (compaction.as_object_mut(), ended) {
            event.extend(ended);
        }
        let history = masked_history(&report.history, &self.hider());
        let stored = self.commit::<_, UiError>(|state, events| {
            state.rewrite_history(history);
            state.set_archives(&archives);
            state.set_meter(self.meter.read());
            events.push((kind::COMPACTION.to_string(), compaction));
            Ok(())
        });
        match stored {
            Ok(_) => {
                self.compaction.lock().take();
                Ok(())
            }
            Err(error) => {
                self.end_compaction(CompactStatus::Failed, &error.message);
                Err(error)
            }
        }
    }

    /// Log that the model is asked for a summary.
    pub(super) fn start_compaction(&self, id: &str, trigger: CompactionTrigger) {
        *self.compaction.lock() = Some(id.to_string());
        let started = CompactionStarted {
            compaction_id: id.to_string(),
            trigger,
        };
        self.emit(kind::COMPACTION_STARTED, payload(&started));
    }

    /// Log the end of the compaction that was started and changed nothing. Whether there is one.
    pub(super) fn end_compaction(&self, status: CompactStatus, why: &str) -> bool {
        let open = self.compaction.lock().take();
        if let Some(id) = &open {
            let ended = CompactionEnded {
                compaction_id: id.clone(),
                status,
                context_used_before: None,
                context_used: None,
                error: (status == CompactStatus::Failed).then(|| why.to_string()),
            };
            self.emit(kind::COMPACTION, payload(&ended));
        }
        open.is_some()
    }

    /// Whether the log says that a compaction runs which the end of its process cut short: its id is
    /// then taken for the one that is open.
    pub(super) fn find_cut_compaction(&self) {
        let store = &self.host.store;
        let last = |kind| store.last_sequence_of(&self.id, kind).ok().flatten();
        let Some(started) = last(kind::COMPACTION_STARTED) else {
            return;
        };
        if last(kind::COMPACTION).is_some_and(|ended| ended > started) {
            return;
        }
        let event = store.events_after(&self.id, started - 1, 1).ok();
        let event = event.and_then(|mut page| page.pop());
        *self.compaction.lock() = event
            .as_ref()
            .and_then(|event| event.payload_str("compaction_id"))
            .map(str::to_string);
    }
}

#[cfg(test)]
#[path = "compact_tests.rs"]
mod tests;
