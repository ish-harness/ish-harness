//! Which tools may run right now, decided by the core for a whole turn.
//!
//! A session's tool wrapper sees the calls of the session's own run. A run started inside one of
//! those calls (a subagent) has its own tools, which nobody wraps. The policy here travels with
//! the task instead, so every run on it, at any depth, is held to it: a refused tool is not
//! offered with the next model request, and a call to it that was already decided does not start.
//! Work moved to another task takes the policy along ([`current`], [`within`]).

use async_trait::async_trait;
use ish_data_plane::events::ToolKind;
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::Value;
use std::future::Future;
use std::sync::Arc;

/// Asked before each model request and again as each call starts, so its answer may change while
/// the turn runs.
#[async_trait]
pub trait ToolAccess: Send + Sync {
    /// Why `tool` may not be used now (the text the model gets), or `None`.
    fn refusal(&self, tool: &Arc<dyn ToolBackend>) -> Option<String>;

    /// Asked as each call starts, with what it runs with; may wait for the user. `Err`: it does not run, and why.
    async fn admit(
        &self,
        _tool: &Arc<dyn ToolBackend>,
        _arguments: &Value,
    ) -> Result<Option<Box<dyn Admitted>>, String> {
        Ok(None)
    }

    /// Why the work this policy was given for may not go on, or `None`: its run ends before its next model request.
    fn ended(&self) -> Option<String> {
        None
    }

    /// The policy for work that goes on when the turn that started it has ended; `None`: this one.
    fn detached(&self) -> Option<Arc<dyn ToolAccess>> {
        None
    }
}

/// A call that was let through; dropped when the call is cancelled.
#[async_trait]
pub trait Admitted: Send {
    async fn done(self: Box<Self>, result: Result<String, String>);
}

tokio::task_local! {
    static ACCESS: Arc<dyn ToolAccess>;
}

/// The policy of the running task, if any.
pub fn current() -> Option<Arc<dyn ToolAccess>> {
    ACCESS.try_with(Arc::clone).ok()
}

/// [`current`] for work that goes on beside the turn.
pub(crate) fn current_detached() -> Option<Arc<dyn ToolAccess>> {
    let access = current()?;
    Some(access.detached().unwrap_or(access))
}

/// Run `future` under `access`; `None` runs it as it is.
pub async fn within<F: Future>(access: Option<Arc<dyn ToolAccess>>, future: F) -> F::Output {
    match access {
        Some(access) => ACCESS.scope(access, future).await,
        None => future.await,
    }
}

/// Why the running task's work may not go on ([`ToolAccess::ended`]).
pub(crate) fn ended() -> Option<String> {
    ACCESS.try_with(|access| access.ended()).ok()?
}

pub(crate) fn refusal(tool: &Arc<dyn ToolBackend>) -> Option<String> {
    ACCESS.try_with(|access| access.refusal(tool)).ok()?
}

/// Why the session's mode or the policy hides `tool`, though it is there.
pub(crate) fn hidden(tool: &Arc<dyn ToolBackend>) -> Option<String> {
    refusal(tool).or_else(|| tool.hidden_by_mode())
}

/// Whether `tool` can be called now: it says so itself, and the policy does not refuse it.
pub(crate) fn offered(tool: &Arc<dyn ToolBackend>) -> bool {
    tool.available_to_model() && refusal(tool).is_none()
}

/// Whether a tool changes nothing, as far as the core can know: it is declared read-only by who
/// provides it (an MCP server's own claim counts only where the host vouches for the server), or
/// ish named it and its kind is a read-only one. The name an application gave a tool says nothing,
/// and a tool that hands work to a run the core does not control is not for its declaration.
pub fn reads_only(tool: &dyn ToolBackend) -> bool {
    reads_only_as(tool, tool.declared_read_only())
}

/// [`reads_only`] of a tool that is taken to be declared read-only as `declared` says.
pub(crate) fn reads_only_as(tool: &dyn ToolBackend, declared: bool) -> bool {
    !tool.hands_off_work()
        && (declared || (tool.named_by_ish() && ToolKind::of_tool(tool.name()).is_read_only()))
}
