//! The per-session tool wrapper: availability by mode (`readonly` mounts only read-only tools) and
//! the in-stream permission pause of `ask` mode.
//!
//! The pause happens inside the tool call: the turn's task awaits the answer, so the same turn
//! resumes on `answer_permission` (the item 4 spike outcome: an async approval hook in the tool
//! layer, not the snapshot pause/resume across requests).

use super::Session;
use async_trait::async_trait;
use ish_data_plane::events::ToolKind;
use ish_data_plane::interceptors::LifecycleEntity;
use ish_data_plane::tool_backend::{
    PreparedToolInvocation, ToolBackend, ToolCallContext, ToolCallError, ToolHandleResolutionMode,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

/// Whether a tool is read-only: by its own declaration, or for ish's own tools by its kind (`update_plan` declares a
/// change, of the plan). The name of an app's or a server's tool says nothing: their `fetch` can post.
pub fn is_read_only(tool: &dyn ToolBackend) -> bool {
    tool.declared_read_only()
        || (tool.named_by_ish() && ToolKind::of_tool(tool.name()).is_read_only())
}

pub struct GatedTool {
    inner: Arc<dyn ToolBackend>,
    gate: Gate,
    /// Snapshot at the start of the turn: a changed declaration applies next turn.
    rule: GateRule,
    /// The ACP client's file and terminal capabilities, when it advertised them.
    delegation: Option<super::delegate::Delegation>,
}

/// What the session's gate goes by for one tool.
#[derive(Clone, Copy)]
pub(crate) struct GateRule {
    pub(crate) read_only: bool,
    /// Ask in every mode: a host function that requires approval.
    pub(crate) always_ask: bool,
    /// A function of the host application: no decision or rule about the built-in tool of its name
    /// is about it.
    pub(crate) host_function: bool,
}

/// The key a session keeps its "always" decision about the host function `tool` under. No other tool
/// has such a key ([`named_tool_key`]; an MCP tool's begins with `mcp:`).
pub(crate) fn host_function_key(tool: &str) -> String {
    format!("app:{tool}")
}

/// The key of a tool that goes by its name alone: the name, marked when it begins like the key of
/// another kind of tool.
pub(crate) fn named_tool_key(tool: &str) -> String {
    let taken = ["app:", "mcp:", "tool:"];
    if taken.iter().any(|kind| tool.starts_with(kind)) {
        return format!("tool:{tool}");
    }
    tool.to_string()
}

impl GateRule {
    /// The rule of an ordinary tool.
    #[cfg(test)]
    pub(crate) fn plain(read_only: bool) -> Self {
        Self {
            read_only,
            always_ask: false,
            host_function: false,
        }
    }

    /// The options a permission request offers: what requires approval is answered call by call.
    pub(crate) fn options(self) -> Value {
        let mut options = ish_data_plane::events::permission_options();
        if let (true, Some(list)) = (self.always_ask, options.as_array_mut()) {
            list.retain(|option| {
                matches!(
                    option["option_id"].as_str(),
                    Some("allow_once" | "reject_once")
                )
            });
        }
        options
    }
}

/// The session whose gate a tool goes through.
enum Gate {
    /// The session's own tool.
    Session(Arc<Session>),
    /// A tool of a subagent: the session whose turn is running when it is called.
    Running,
}

/// `tools` as a subagent of a session gets them: a call of a host function passes the gate of the
/// session, as a call the session's own model makes does. Other tools are left as they are.
pub fn host_functions_gated(tools: &[Arc<dyn ToolBackend>]) -> Vec<Arc<dyn ToolBackend>> {
    tools
        .iter()
        .map(|tool| match tool.host_function() {
            Some(_) => Arc::new(GatedTool::over(tool.clone(), Gate::Running, None)),
            None => tool.clone(),
        })
        .collect()
}

impl GatedTool {
    pub(super) fn new(
        inner: Arc<dyn ToolBackend>,
        session: Arc<Session>,
        delegation: Option<super::delegate::Delegation>,
    ) -> Self {
        // A host's function runs in the host, whatever its name.
        let delegation = delegation.filter(|_| inner.host_function().is_none());
        Self::over(inner, Gate::Session(session), delegation)
    }

    fn over(
        inner: Arc<dyn ToolBackend>,
        gate: Gate,
        delegation: Option<super::delegate::Delegation>,
    ) -> Self {
        let rule = GateRule {
            read_only: inner
                .host_function()
                .unwrap_or_else(|| is_read_only(&*inner)),
            always_ask: inner.host_function().is_some()
                && inner.requires_approval().unwrap_or(false),
            host_function: inner.host_function().is_some(),
        };
        Self {
            inner,
            gate,
            rule,
            delegation,
        }
    }

    async fn delegated(&self, arguments: &Value) -> Option<Result<String, String>> {
        match (&self.delegation, &self.gate) {
            (Some(delegation), Gate::Session(session)) => {
                delegation.run(&*self.inner, session, arguments).await
            }
            _ => None,
        }
    }

    async fn gate(&self, arguments: &Value) -> Result<(), ToolCallError> {
        let running = match &self.gate {
            Gate::Session(_) => None,
            Gate::Running => super::current_scope(),
        };
        let session = match (&self.gate, &running) {
            (Gate::Session(session), _) => session,
            (Gate::Running, Some(scope)) => scope.session(),
            // Nobody to ask: the call does not run.
            (Gate::Running, None) => {
                return Err(ToolCallError::RecoverableObservation(format!(
                    "Tool '{}' runs only in a turn of its session.",
                    self.inner.name()
                )))
            }
        };
        session
            .gate_call(self.inner.name(), arguments, self.rule)
            .await
            .map_err(ToolCallError::RecoverableObservation)
    }

    /// Whether the gate comes before the first stage of a staged call: every stage of a host's
    /// function runs in the host.
    fn gates_prepare(&self) -> bool {
        self.inner.host_function().is_some()
    }
}

#[async_trait]
impl ToolBackend for GatedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        self.gate(&arguments).await.map_err(|e| match e {
            ToolCallError::RecoverableObservation(m)
            | ToolCallError::Recoverable(m)
            | ToolCallError::Fatal(m) => m,
        })?;
        if let Some(outcome) = self.delegated(&arguments).await {
            return outcome;
        }
        self.inner.call(arguments).await
    }
    async fn call_classified(&self, arguments: Value) -> Result<String, ToolCallError> {
        self.gate(&arguments).await?;
        if let Some(outcome) = self.delegated(&arguments).await {
            return outcome.map_err(ToolCallError::Recoverable);
        }
        self.inner.call_classified(arguments).await
    }
    async fn call_with_source_data(
        &self,
        arguments: Value,
        source_data: &HashMap<String, String>,
    ) -> Result<String, ToolCallError> {
        self.gate(&arguments).await?;
        if let Some(outcome) = self.delegated(&arguments).await {
            return outcome.map_err(ToolCallError::Recoverable);
        }
        self.inner
            .call_with_source_data(arguments, source_data)
            .await
    }
    async fn call_with_runtime_context(
        &self,
        arguments: Value,
        context: ToolCallContext<'_>,
    ) -> Result<String, ToolCallError> {
        self.gate(&arguments).await?;
        if let Some(outcome) = self.delegated(&arguments).await {
            return outcome.map_err(ToolCallError::Recoverable);
        }
        self.inner
            .call_with_runtime_context(arguments, context)
            .await
    }
    async fn call_parts(
        &self,
        arguments: Value,
        context: ToolCallContext<'_>,
    ) -> Result<ish_data_plane::tool_backend::ToolOutput, ToolCallError> {
        self.gate(&arguments).await?;
        if let Some(outcome) = self.delegated(&arguments).await {
            return outcome
                .map(ish_data_plane::tool_backend::ToolOutput::text)
                .map_err(ToolCallError::Recoverable);
        }
        self.inner.call_parts(arguments, context).await
    }
    fn uses_staged_invocation(&self) -> bool {
        self.inner.uses_staged_invocation()
    }
    async fn prepare_invocation(
        &self,
        arguments: Value,
    ) -> Result<PreparedToolInvocation, ToolCallError> {
        if self.gates_prepare() {
            self.gate(&arguments).await?;
        }
        self.inner.prepare_invocation(arguments).await
    }
    async fn normalize_invocation(
        &self,
        invocation: &PreparedToolInvocation,
    ) -> Result<(), ToolCallError> {
        self.inner.normalize_invocation(invocation).await
    }
    async fn before_invocation(
        &self,
        invocation: &PreparedToolInvocation,
    ) -> Result<(), ToolCallError> {
        if !self.gates_prepare() {
            self.gate(&invocation.arguments).await?;
        }
        self.inner.before_invocation(invocation).await
    }
    async fn invoke_prepared(
        &self,
        invocation: &PreparedToolInvocation,
    ) -> Result<String, ToolCallError> {
        self.inner.invoke_prepared(invocation).await
    }
    async fn after_invocation(
        &self,
        invocation: &PreparedToolInvocation,
        output: String,
    ) -> Result<String, ToolCallError> {
        self.inner.after_invocation(invocation, output).await
    }
    async fn discard_invocation(&self, invocation: &PreparedToolInvocation) {
        self.inner.discard_invocation(invocation).await
    }
    async fn finish_tool_output(&self, publish: bool) -> Result<(), String> {
        self.inner.finish_tool_output(publish).await
    }
    fn cancellation_interrupts_in_flight(&self) -> bool {
        self.inner.cancellation_interrupts_in_flight()
    }
    fn secret_input_paths(&self) -> Vec<String> {
        self.inner.secret_input_paths()
    }
    fn schema_json(&self) -> Option<Value> {
        self.inner.schema_json()
    }
    fn openai_schema_json(&self) -> Option<Value> {
        self.inner.openai_schema_json()
    }
    fn exposed_to_model(&self) -> bool {
        self.inner.exposed_to_model()
    }
    fn lifecycle_entity(&self) -> LifecycleEntity {
        self.inner.lifecycle_entity()
    }
    /// The mode is read at every model request and again before a returned call runs, so a switch
    /// to `readonly` applies to the next request and a call already in flight finishes.
    fn available_to_model(&self) -> bool {
        self.inner.available_to_model()
            && match &self.gate {
                Gate::Session(session) => self.rule.read_only || !session.mode_is_readonly(),
                // Mounted by definition, and hidden from a subagent that runs in a read-only session.
                Gate::Running => {
                    self.rule.read_only
                        || crate::subagents::CURRENT_CALL.try_with(|_| ()).is_err()
                        || super::current_scope()
                            .is_none_or(|scope| !scope.session().mode_is_readonly())
                }
            }
    }
    fn handle_resolution_mode(&self) -> ToolHandleResolutionMode {
        self.inner.handle_resolution_mode()
    }
    fn raw_handles(&self) -> bool {
        self.inner.raw_handles()
    }
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }
    fn declared_read_only(&self) -> bool {
        self.inner.declared_read_only()
    }
    fn mutates(&self) -> bool {
        self.inner.mutates()
    }
    fn output_reader(&self) -> Option<Arc<dyn ToolBackend>> {
        self.inner.output_reader()
    }
    fn result_limit(&self) -> ish_data_plane::tool_backend::ResultLimit {
        self.inner.result_limit()
    }
    fn own_tool(&self) -> bool {
        self.inner.own_tool()
    }
    fn named_by_ish(&self) -> bool {
        self.inner.named_by_ish()
    }
    fn host_function(&self) -> Option<bool> {
        self.inner.host_function()
    }
    fn parallel_safe(&self) -> bool {
        self.inner.parallel_safe()
    }
    fn return_direct(&self) -> bool {
        self.inner.return_direct()
    }
    fn requires_approval(&self) -> Result<bool, String> {
        self.inner.requires_approval()
    }
    fn approval_granted(&self) -> bool {
        self.inner.approval_granted()
    }
    /// The session asks for a host function that requires approval when it is called ([`GateRule`]):
    /// the turn goes on with the answer.
    fn approval_granted_for(&self, arguments: &Value) -> bool {
        self.rule.always_ask || self.inner.approval_granted_for(arguments)
    }
    fn accepts_secret_at_path(&self, path: &str) -> bool {
        self.inner.accepts_secret_at_path(path)
    }
    fn is_unfoldable(&self) -> bool {
        self.inner.is_unfoldable()
    }
    fn unfold_strategy(&self) -> Option<String> {
        self.inner.unfold_strategy()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Named {
        name: &'static str,
        own: bool,
    }

    #[async_trait]
    impl ToolBackend for Named {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            ""
        }
        fn own_tool(&self) -> bool {
            self.own
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok(String::new())
        }
    }

    /// An app's `fetch` that posts must be asked about, and must not run in a read-only session.
    #[test]
    fn an_apps_tool_is_not_read_only_by_its_name() {
        for name in ["fetch", "http", "search", "read", "update_plan"] {
            assert!(!is_read_only(&Named { name, own: false }), "{name}");
        }
        assert!(is_read_only(&Named {
            name: "update_plan",
            own: true
        }));
        assert!(!is_read_only(&Named {
            name: "bash",
            own: true
        }));
    }
}
