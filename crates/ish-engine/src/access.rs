//! Which tools may run right now, decided by the core for a whole turn.
//!
//! A session's tool wrapper sees the calls of the session's own run. A run started inside one of
//! those calls (a subagent) has its own tools, which nobody wraps. The policy here travels with
//! the task instead, so every run on it, at any depth, is held to it: a refused tool is not
//! offered with the next model request, and a call to it that was already decided does not start.
//! Work moved to another task takes the policy along ([`current`], [`within`]).

use ish_data_plane::events::ToolKind;
use ish_data_plane::tool_backend::ToolBackend;
use std::future::Future;
use std::sync::Arc;

/// Asked before each model request and again as each call starts, so its answer may change while
/// the turn runs.
pub trait ToolAccess: Send + Sync {
    /// Why `tool` may not be used now (the text the model gets), or `None`.
    fn refusal(&self, tool: &dyn ToolBackend) -> Option<String>;
}

tokio::task_local! {
    static ACCESS: Arc<dyn ToolAccess>;
}

/// The policy of the running task, if any.
pub fn current() -> Option<Arc<dyn ToolAccess>> {
    ACCESS.try_with(Arc::clone).ok()
}

/// Run `future` under `access`; `None` runs it as it is.
pub async fn within<F: Future>(access: Option<Arc<dyn ToolAccess>>, future: F) -> F::Output {
    match access {
        Some(access) => ACCESS.scope(access, future).await,
        None => future.await,
    }
}

pub(crate) fn refusal(tool: &dyn ToolBackend) -> Option<String> {
    ACCESS.try_with(|access| access.refusal(tool)).ok()?
}

/// Why the session's mode or the policy hides `tool`, though it is there.
pub(crate) fn hidden(tool: &dyn ToolBackend) -> Option<String> {
    refusal(tool).or_else(|| tool.hidden_by_mode())
}

/// Whether `tool` can be called now: it says so itself, and the policy does not refuse it.
pub(crate) fn offered(tool: &dyn ToolBackend) -> bool {
    tool.available_to_model() && refusal(tool).is_none()
}

/// Whether a tool changes nothing, as far as the core can know: it is declared read-only by who
/// provides it (an MCP server's own claim counts only where the host vouches for the server), or
/// ish named it and its kind is a read-only one. The name an application gave a tool says nothing,
/// and a tool that hands work to a run the core does not control is not for its declaration.
pub fn reads_only(tool: &dyn ToolBackend) -> bool {
    !tool.hands_off_work()
        && (tool.declared_read_only()
            || (tool.named_by_ish() && ToolKind::of_tool(tool.name()).is_read_only()))
}
