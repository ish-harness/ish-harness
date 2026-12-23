//! What happens around a gated call, in this order: the `before_tool` hook, the rules that reject,
//! the application's policy handler, the other rules and the question, the change record, the
//! call, the `after_tool` hooks, the change record again; then the call's `tool_end`.

use super::GateRule;
use crate::session::{plan, Session};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;

/// A call of a tool that goes through a session's gate.
#[derive(Clone, Copy)]
pub(crate) struct GatedCall<'a> {
    /// The id of the call; empty for a tool that is called outside the loop.
    pub(crate) id: &'a str,
    pub(crate) tool: &'a str,
    pub(crate) arguments: &'a Value,
    pub(crate) rule: GateRule,
}

/// A call that was let through. It is handed to [`Session::after_call`] with the call's result;
/// one that is dropped instead was cancelled.
pub(crate) struct CallRecord {
    #[allow(dead_code)] // for the hooks and the change record
    pub(crate) id: String,
    #[allow(dead_code)]
    pub(crate) tool: String,
}

/// What a session remembers between the steps of its calls.
#[derive(Default)]
pub(crate) struct CallHooks {
    /// What the `before_tool` hook said of the calls that were put to the policy handler, so that
    /// it runs once for each.
    asked: Mutex<HashMap<String, Result<(), String>>>,
}

impl CallHooks {
    /// The turn ended: its calls did too.
    pub(crate) fn clear(&self) {
        self.asked.lock().clear();
    }
}

impl Session {
    /// The steps before the application's policy handler. `Err`: the refusal the model reads.
    pub(crate) async fn before_policy(&self, call: &GatedCall<'_>) -> Result<(), String> {
        self.mode_allows(call)?;
        let said = self.before_tool_hook(call).await;
        let asked = (call.id.to_string(), said.clone());
        self.call_hooks.asked.lock().extend([asked]);
        said?;
        self.refused_by_rule(call)
    }

    /// Everything before a call runs. `Err`: the refusal the model reads.
    pub(crate) async fn before_call(&self, call: &GatedCall<'_>) -> Result<CallRecord, String> {
        let outcome = self.decide(call).await;
        if outcome.is_err() {
            self.mark_rejected(call);
        }
        outcome?;
        // (Here the change record of the call is opened.)
        Ok(CallRecord {
            id: call.id.to_string(),
            tool: call.tool.to_string(),
        })
    }

    async fn decide(&self, call: &GatedCall<'_>) -> Result<(), String> {
        self.mode_allows(call)?;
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
    pub(crate) async fn after_call(&self, _record: CallRecord, _result: Result<String, String>) {
        // (Here run the `after_tool` hooks; then the change record of the call is closed.)
    }

    fn mode_allows(&self, call: &GatedCall<'_>) -> Result<(), String> {
        let mode = self.mode();
        if mode.is_read_only() && !call.rule.read_only {
            return Err(plan::Limits::of(mode).message(call.tool));
        }
        Ok(())
    }

    /// No hook is run yet.
    async fn before_tool_hook(&self, _call: &GatedCall<'_>) -> Result<(), String> {
        Ok(())
    }

    /// There are no rules yet.
    fn refused_by_rule(&self, _call: &GatedCall<'_>) -> Result<(), String> {
        Ok(())
    }
}
