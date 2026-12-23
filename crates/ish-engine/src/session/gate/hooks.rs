//! What happens around a gated call, in this order: the `before_tool` hook, the rules that reject,
//! the application's policy handler, the other rules and the question, the change record, the
//! call, the `after_tool` hooks, the change record again; then the call's `tool_end`.

use super::GateRule;
use crate::session::checkpoints::CallChange;
use crate::session::{plan, Session};
use ish_data_plane::events::RefusedBy;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;

/// A call of a tool that goes through a session's gate.
#[derive(Clone)]
pub(crate) struct GatedCall<'a> {
    /// The id of the call; empty for a tool that is called outside the loop.
    pub(crate) id: &'a str,
    pub(crate) tool: &'a str,
    pub(crate) arguments: &'a Value,
    pub(crate) rule: GateRule,
    /// The one file the call changes, when it is a call of a file tool.
    pub(crate) file: Option<std::path::PathBuf>,
}

/// A call that was let through. It is handed to [`Session::after_call`] with the call's result;
/// one that is dropped instead was cancelled.
pub(crate) struct CallRecord {
    #[allow(dead_code)] // for the hooks
    pub(crate) id: String,
    #[allow(dead_code)]
    pub(crate) tool: String,
    change: Option<CallChange>,
}

/// Why a call does not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) by: RefusedBy,
    /// What the model reads as the call's result.
    pub(crate) message: String,
    pub(crate) rule_id: Option<String>,
    pub(crate) hook_id: Option<String>,
}

impl Refusal {
    pub(crate) fn new(by: RefusedBy, message: impl Into<String>) -> Self {
        Self {
            by,
            message: message.into(),
            rule_id: None,
            hook_id: None,
        }
    }
}

/// What a session remembers between the steps of its calls.
#[derive(Default)]
pub(crate) struct CallHooks {
    /// What the `before_tool` hook said of the calls that were put to the policy handler, so that
    /// it runs once for each.
    asked: Mutex<HashMap<String, Result<(), Refusal>>>,
    #[cfg(test)]
    refuse_next: Mutex<Option<Refusal>>,
}

impl CallHooks {
    /// The next call is refused for a reason whose feature is not there yet.
    #[cfg(test)]
    pub(crate) fn refuse_next(&self, refusal: Refusal) {
        *self.refuse_next.lock() = Some(refusal);
    }

    /// The turn ended: its calls did too.
    pub(crate) fn clear(&self) {
        self.asked.lock().clear();
    }
}

impl Session {
    /// The steps before the application's policy handler. `Err`: the refusal the model reads.
    pub(crate) async fn before_policy(&self, call: &GatedCall<'_>) -> Result<(), Refusal> {
        self.mode_allows(call)?;
        let said = self.before_tool_hook(call).await;
        let asked = (call.id.to_string(), said.clone());
        self.call_hooks.asked.lock().extend([asked]);
        said?;
        self.refused_by_rule(call)
    }

    /// Everything before a call runs. `Err`: the refusal the model reads.
    pub(crate) async fn before_call(&self, call: &GatedCall<'_>) -> Result<CallRecord, Refusal> {
        if let Err(refusal) = self.decide(call).await {
            self.record_refusal(call, &refusal);
            return Err(refusal);
        }
        Ok(CallRecord {
            id: call.id.to_string(),
            tool: call.tool.to_string(),
            change: self.open_change(call).await,
        })
    }

    async fn decide(&self, call: &GatedCall<'_>) -> Result<(), Refusal> {
        self.mode_allows(call)?;
        #[cfg(test)]
        if let Some(refusal) = self.call_hooks.refuse_next.lock().take() {
            return Err(refusal);
        }
        let said = self.call_hooks.asked.lock().remove(call.id);
        match said {
            Some(said) => said?,
            None => self.before_tool_hook(call).await?,
        }
        // Again when the policy handler was asked: it may have changed the arguments.
        self.refused_by_rule(call)?;
        self.ask_for(call).await
    }

    /// The call has its result, which the model gets after this.
    pub(crate) async fn after_call(&self, record: CallRecord, _result: Result<String, String>) {
        // (Here run the `after_tool` hooks.)
        self.close_change(record.change).await;
    }

    fn mode_allows(&self, call: &GatedCall<'_>) -> Result<(), Refusal> {
        let mode = self.mode();
        if mode.is_read_only() && !call.rule.read_only {
            return Err(Refusal::new(
                RefusedBy::Mode,
                plan::Limits::of(mode).message(call.tool),
            ));
        }
        Ok(())
    }

    /// No hook is run yet.
    async fn before_tool_hook(&self, _call: &GatedCall<'_>) -> Result<(), Refusal> {
        Ok(())
    }

    /// There are no rules yet.
    fn refused_by_rule(&self, _call: &GatedCall<'_>) -> Result<(), Refusal> {
        Ok(())
    }
}
