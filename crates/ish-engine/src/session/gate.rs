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

/// Whether a tool is read-only: its own declaration, or a read-only kind by name.
pub fn is_read_only(tool: &dyn ToolBackend) -> bool {
    tool.read_only() || ToolKind::of_tool(tool.name()).is_read_only()
}

pub struct GatedTool {
    pub(super) inner: Arc<dyn ToolBackend>,
    pub(super) session: Arc<Session>,
    /// Snapshot at the start of the turn: a changed declaration applies next turn.
    pub(super) read_only: bool,
    /// The ACP client's file and terminal capabilities, when it advertised them.
    pub(super) delegation: Option<super::delegate::Delegation>,
}

impl GatedTool {
    async fn delegated(&self, arguments: &Value) -> Option<Result<String, String>> {
        match &self.delegation {
            Some(delegation) => delegation.run(&*self.inner, &self.session, arguments).await,
            None => None,
        }
    }

    async fn gate(&self, arguments: &Value) -> Result<(), ToolCallError> {
        self.session
            .gate_call(self.inner.name(), arguments, self.read_only)
            .await
            .map_err(ToolCallError::RecoverableObservation)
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
        self.gate(&invocation.arguments).await?;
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
        self.inner.available_to_model() && !(self.session.mode_is_readonly() && !self.read_only)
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
    fn mutates(&self) -> bool {
        self.inner.mutates()
    }
    fn own_tool(&self) -> bool {
        self.inner.own_tool()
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
    fn approval_granted_for(&self, arguments: &Value) -> bool {
        self.inner.approval_granted_for(arguments)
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
