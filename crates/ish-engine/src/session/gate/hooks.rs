//! What happens around a gated call, in this order: the `before_tool` hook, the rules that reject,
//! the application's policy handler, the other rules and the question, the change record, the
//! call, the `after_tool` hooks, the change record again; then the call's `tool_end`.

use super::GateRule;
use crate::session::checkpoints::CallChange;
use crate::session::delegate::Delegation;
use crate::session::rules::ToolOwner;
use crate::session::user_hooks::{HookInput, HookTool, HookVerdict};
use crate::session::{plan, Session};
use ish_data_plane::events::RefusedBy;
use ish_data_plane::tool_backend::ToolBackend;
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
    /// The arguments under the names the tool declares.
    pub(crate) declared: &'a Value,
    /// Whose tool it is.
    pub(crate) owner: &'a ToolOwner,
    pub(crate) rule: GateRule,
    /// Whether the call can wait for an answer: not in work that goes on after its turn has ended.
    pub(crate) can_ask: bool,
    /// Whether the call has a record of its own of what it changes.
    pub(crate) records_change: bool,
    /// The one file the call changes, when it is a call of a file tool.
    pub(crate) file: Option<std::path::PathBuf>,
    /// The client the call's file work is delegated to, and the tool that says which paths it may be given.
    pub(crate) client: Option<(&'a Delegation, &'a dyn ToolBackend)>,
}

/// A call that was let through. It is handed to [`Session::after_call`] with the call's result;
/// one that is dropped instead was cancelled.
pub(crate) struct CallRecord {
    pub(crate) id: String,
    pub(crate) tool: String,
    pub(crate) arguments: Value,
    owner: ToolOwner,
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

fn of_server(owner: &ToolOwner) -> Option<(&str, &str)> {
    match owner {
        ToolOwner::Mcp(call) => Some((&call.server, &call.tool)),
        _ => None,
    }
}

/// What the hook said of a call with these arguments.
struct Asked {
    arguments: Value,
    said: Result<(), Refusal>,
}

/// What a session remembers between the steps of its calls.
#[derive(Default)]
pub(crate) struct CallHooks {
    /// What the `before_tool` hook said of the calls that were put to the policy handler, and with
    /// which arguments, so that it runs once for each.
    asked: Mutex<HashMap<String, Asked>>,
    /// Who refused which call of a subagent, until its `tool_end` says so.
    pub(crate) refused_children: Mutex<HashMap<String, RefusedBy>>,
}

impl CallHooks {
    /// The turn ended: its calls did too.
    pub(crate) fn clear(&self) {
        self.asked.lock().clear();
        self.refused_children.lock().clear();
    }
}

impl Session {
    /// The steps before the application's policy handler. `Err`: the refusal the model reads.
    pub(crate) async fn before_policy(&self, call: &GatedCall<'_>) -> Result<(), Refusal> {
        self.mode_allows(call)?;
        let said = self.before_tool_hook(call).await;
        let asked = Asked {
            arguments: call.arguments.clone(),
            said: said.clone(),
        };
        let id = call.id.to_string();
        self.call_hooks.asked.lock().insert(id, asked);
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
            arguments: call.arguments.clone(),
            owner: call.owner.clone(),
            change: match call.records_change {
                true => self.open_change(call).await,
                false => None,
            },
        })
    }

    async fn decide(&self, call: &GatedCall<'_>) -> Result<(), Refusal> {
        self.mode_allows(call)?;
        let asked = self.call_hooks.asked.lock().remove(call.id);
        match asked {
            Some(asked) if asked.arguments == *call.arguments => asked.said?,
            // Not asked before, or about other arguments than the policy handler gave the call.
            _ => self.before_tool_hook(call).await?,
        }
        // Again when the policy handler was asked: it may have changed the arguments.
        self.refused_by_rule(call)?;
        Box::pin(self.ask_for(call)).await
    }

    /// The call has its result, which the model gets after this.
    pub(crate) async fn after_call(&self, record: CallRecord, result: Result<String, String>) {
        let (status, text) = match &result {
            Ok(text) => ("completed", text),
            Err(text) => ("failed", text),
        };
        let input = HookInput::AfterTool {
            tool: HookTool {
                name: &record.tool,
                of_server: of_server(&record.owner),
                call_id: &record.id,
                arguments: &record.arguments,
            },
            status,
            result: text,
        };
        let _ = Box::pin(self.run_hooks(&input)).await;
        // after the hooks: what they changed is part of what the call changed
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

    async fn before_tool_hook(&self, call: &GatedCall<'_>) -> Result<(), Refusal> {
        let input = HookInput::BeforeTool {
            tool: HookTool {
                name: call.tool,
                of_server: of_server(call.owner),
                call_id: call.id,
                arguments: call.arguments,
            },
        };
        match Box::pin(self.run_hooks(&input)).await {
            HookVerdict::Pass => Ok(()),
            HookVerdict::Blocked { hook_id, message } => Err(Refusal {
                hook_id: Some(hook_id).filter(|id| !id.is_empty()),
                ..Refusal::new(RefusedBy::Hook, message)
            }),
        }
    }
}
