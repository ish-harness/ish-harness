//! The per-session tool wrapper: availability by mode (`readonly` mounts only read-only tools) and
//! the in-stream permission pause of `ask` mode.
//!
//! The pause happens inside the tool call: the turn's task awaits the answer, so the same turn
//! resumes on `answer_permission` (the item 4 spike outcome: an async approval hook in the tool
//! layer, not the snapshot pause/resume across requests).

mod ask;
pub mod decide;
mod hooks;

pub(crate) use hooks::{CallHooks, CallRecord, GatedCall, Refusal};

use super::rules::{McpCall, ToolOwner};
use super::Session;
use crate::access::Admitted;
use async_trait::async_trait;
use ish_data_plane::interceptors::LifecycleEntity;
use ish_data_plane::tool_arguments::own_tool_arguments;
use ish_data_plane::tool_backend::{
    PreparedToolInvocation, ToolBackend, ToolCallContext, ToolCallError, ToolHandleResolutionMode,
    ToolOutput,
};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

/// Whether the session counts a tool as read-only.
pub fn is_read_only(tool: &dyn ToolBackend) -> bool {
    crate::access::reads_only(tool)
}

pub struct GatedTool {
    inner: Arc<dyn ToolBackend>,
    gate: Gate,
    /// Snapshot at the start of the turn: a changed declaration applies next turn.
    rule: GateRule,
    /// What it was declared to be then.
    declared_read_only: bool,
    /// Whose tool it is, for the permission rules.
    owner: ToolOwner,
    /// The ACP client's file and terminal capabilities, when it advertised them.
    delegation: Option<super::delegate::Delegation>,
    /// See [`GatedCall::can_ask`].
    can_ask: bool,
    /// See [`GatedCall::records_change`].
    records_change: bool,
    /// The staged calls that were let through and have not ended, by the id of the call.
    records: Mutex<HashMap<String, CallRecord>>,
}

/// What the session's gate goes by for one tool.
#[derive(Clone, Copy)]
pub(crate) struct GateRule {
    pub(crate) read_only: bool,
    /// Ask in every mode: a host function that requires approval.
    pub(crate) always_ask: bool,
}

impl GateRule {
    /// The rule of an ordinary tool.
    #[cfg(test)]
    pub(crate) fn plain(read_only: bool) -> Self {
        Self {
            read_only,
            always_ask: false,
        }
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

/// Whether the running call is one of a subagent.
pub(super) fn in_subagent() -> bool {
    crate::subagents::current_delegation().is_some_and(|state| state.depth > 1)
}

/// A subagent's call on its way through the gate of the session.
struct OfSubagent {
    tool: GatedTool,
    record: CallRecord,
}

#[async_trait]
impl Admitted for OfSubagent {
    async fn done(self: Box<Self>, result: Result<String, String>) {
        self.tool.leave(self.record, result).await;
    }
}

/// The gate for a call that a subagent of `session` makes, whose tools nobody wraps: the same decision as for the
/// session's own calls. `Err`: the refusal the model reads.
pub(super) async fn admit_subagent(
    session: Arc<Session>,
    can_ask: bool,
    detached: bool,
    tool: &Arc<dyn ToolBackend>,
    declared: bool,
    arguments: &Value,
) -> Result<Option<Box<dyn Admitted>>, String> {
    if tool.gated() || !in_subagent() {
        return Ok(None);
    }
    let mut tool = GatedTool::declared_as(declared, tool.clone(), Gate::Session(session), None);
    tool.can_ask = can_ask;
    // What a subagent changes is recorded with the call that runs the subagent; work that goes on beside that call
    // records its own.
    tool.records_change = detached;
    let entered = Box::pin(tool.enter(arguments)).await;
    let record = entered.map_err(|error| message(&error))?;
    Ok(Some(Box::new(OfSubagent { tool, record })))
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

    /// The tool of an MCP server.
    pub(super) fn of_server(mut self, server: Option<&McpCall>) -> Self {
        if let Some(server) = server {
            self.owner = ToolOwner::Mcp(server.clone());
        }
        self
    }

    /// `arguments` under the names the tool declares: what one of ish's own tools runs with.
    fn declared(&self, arguments: &Value) -> Value {
        let named = (self.owner == ToolOwner::Ish)
            .then(|| self.inner.schema_json())
            .flatten()
            .and_then(|schema| {
                own_tool_arguments(self.inner.name(), &schema, arguments.clone()).ok()
            });
        named.unwrap_or_else(|| arguments.clone())
    }

    fn over(
        inner: Arc<dyn ToolBackend>,
        gate: Gate,
        delegation: Option<super::delegate::Delegation>,
    ) -> Self {
        Self::declared_as(inner.declared_read_only(), inner, gate, delegation)
    }

    /// The gate over a tool that was declared read-only, or not, when the turn began.
    fn declared_as(
        declared_read_only: bool,
        inner: Arc<dyn ToolBackend>,
        gate: Gate,
        delegation: Option<super::delegate::Delegation>,
    ) -> Self {
        let rule = GateRule {
            read_only: inner
                .host_function()
                .unwrap_or_else(|| crate::access::reads_only_as(&*inner, declared_read_only)),
            always_ask: inner.host_function().is_some()
                && inner.requires_approval().unwrap_or(false),
        };
        let owner = if inner.own_tool() && inner.host_function().is_none() {
            ToolOwner::Ish
        } else {
            ToolOwner::App {
                read_only: rule.read_only,
            }
        };
        Self {
            declared_read_only,
            inner,
            gate,
            rule,
            owner,
            delegation,
            can_ask: true,
            records_change: true,
            records: Mutex::default(),
        }
    }

    fn client(&self) -> Option<(&super::delegate::Delegation, &dyn ToolBackend)> {
        let delegation = self.delegation.as_ref();
        delegation.map(|delegation| (delegation, &*self.inner))
    }

    async fn delegated(&self, arguments: &Value) -> Option<Result<String, String>> {
        match (&self.delegation, &self.gate) {
            (Some(delegation), Gate::Session(session)) => {
                delegation.run(&*self.inner, session, arguments).await
            }
            _ => None,
        }
    }

    /// The session whose gate this call goes through.
    fn session(&self) -> Result<Arc<Session>, ToolCallError> {
        match &self.gate {
            Gate::Session(session) => Ok(session.clone()),
            // Nobody to ask: the call does not run.
            Gate::Running => super::current_scope()
                .map(|scope| scope.session().clone())
                .ok_or_else(|| {
                    ToolCallError::RecoverableObservation(format!(
                        "Tool '{}' runs only in a turn of its session.",
                        self.inner.name()
                    ))
                }),
        }
    }

    fn call_id() -> String {
        crate::subagents::CURRENT_CALL
            .try_with(|scope| scope.call_id.clone())
            .unwrap_or_default()
    }

    /// Let the call through, or give the refusal the model reads.
    async fn enter(&self, arguments: &Value) -> Result<CallRecord, ToolCallError> {
        let id = Self::call_id();
        self.session()?
            .before_call(&GatedCall {
                id: &id,
                tool: self.inner.name(),
                arguments,
                declared: &self.declared(arguments),
                owner: &self.owner,
                rule: self.rule,
                can_ask: self.can_ask,
                records_change: self.records_change,
                file: self.inner.written_file(arguments),
                client: self.client(),
            })
            .await
            .map_err(|refusal| ToolCallError::RecoverableObservation(refusal.message))
    }

    /// The call has its result.
    async fn leave(&self, record: CallRecord, result: Result<String, String>) {
        if let Ok(session) = self.session() {
            session.after_call(record, result).await;
        }
    }

    /// Run one call between the two: in the client when it does this tool's work, else by `run`.
    async fn through<T: Send>(
        &self,
        arguments: &Value,
        delegated: impl FnOnce(String) -> T + Send,
        text: impl Fn(&T) -> String + Send,
        run: impl std::future::Future<Output = Result<T, ToolCallError>> + Send,
    ) -> Result<T, ToolCallError> {
        let work = async {
            let record = self.enter(arguments).await?;
            let result = match self.delegated(arguments).await {
                Some(outcome) => outcome.map(delegated).map_err(ToolCallError::Recoverable),
                None => run.await,
            };
            Ok((record, result))
        };
        let (record, result) = ish_caps::jobs::with_job_call(&Self::call_id(), work).await?;
        let told = match &result {
            Ok(output) => Ok(text(output)),
            Err(error) => Err(message(error)),
        };
        self.leave(record, told).await;
        result
    }

    /// A staged call is let through: it ends in [`Self::leave_staged`], after its last stage or at
    /// the first stage that fails, or is discarded when it was cancelled.
    async fn enter_staged(&self, arguments: &Value) -> Result<(), ToolCallError> {
        let record = self.enter(arguments).await?;
        self.records.lock().insert(Self::call_id(), record);
        Ok(())
    }

    /// A stage failed: the call has its result, as one without stages that failed.
    async fn leave_on_error<T>(&self, result: &Result<T, ToolCallError>) {
        if let Err(error) = result {
            self.leave_staged(Err(message(error))).await;
        }
    }

    async fn leave_staged(&self, result: Result<String, String>) {
        let record = self.records.lock().remove(&Self::call_id());
        if let Some(record) = record {
            self.leave(record, result).await;
        }
    }

    /// Whether the gate comes before the first stage of a staged call: every stage of a host's
    /// function runs in the host.
    fn gates_prepare(&self) -> bool {
        self.inner.host_function().is_some()
    }
}

pub(crate) fn message(error: &ToolCallError) -> String {
    match error {
        ToolCallError::RecoverableObservation(text)
        | ToolCallError::Recoverable(text)
        | ToolCallError::NotStarted(text)
        | ToolCallError::Fatal(text) => text.clone(),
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
    async fn before_policy(&self, call_id: &str, arguments: &Value) -> bool {
        let Ok(session) = self.session() else {
            return false;
        };
        let call = GatedCall {
            id: call_id,
            tool: self.inner.name(),
            arguments,
            declared: &self.declared(arguments),
            owner: &self.owner,
            rule: self.rule,
            can_ask: self.can_ask,
            records_change: self.records_change,
            file: self.inner.written_file(arguments),
            client: self.client(),
        };
        session.before_policy(&call).await.is_ok()
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let given = arguments.clone();
        let run = async { self.inner.call(given).await.map_err(ToolCallError::Fatal) };
        let done = self.through(&arguments, |text| text, String::clone, run);
        done.await.map_err(|error| message(&error))
    }
    async fn call_classified(&self, arguments: Value) -> Result<String, ToolCallError> {
        let run = self.inner.call_classified(arguments.clone());
        self.through(&arguments, |text| text, String::clone, run)
            .await
    }
    async fn call_with_source_data(
        &self,
        arguments: Value,
        source_data: &HashMap<String, String>,
    ) -> Result<String, ToolCallError> {
        let run = self
            .inner
            .call_with_source_data(arguments.clone(), source_data);
        self.through(&arguments, |text| text, String::clone, run)
            .await
    }
    async fn call_with_runtime_context(
        &self,
        arguments: Value,
        context: ToolCallContext<'_>,
    ) -> Result<String, ToolCallError> {
        let run = self
            .inner
            .call_with_runtime_context(arguments.clone(), context);
        self.through(&arguments, |text| text, String::clone, run)
            .await
    }
    async fn call_parts(
        &self,
        arguments: Value,
        context: ToolCallContext<'_>,
    ) -> Result<ToolOutput, ToolCallError> {
        let run = self.inner.call_parts(arguments.clone(), context);
        let text = |output: &ToolOutput| ish_caps::mcp::tool_parts_text(&output.parts);
        self.through(&arguments, ToolOutput::text, text, run).await
    }
    fn uses_staged_invocation(&self) -> bool {
        self.inner.uses_staged_invocation()
    }
    async fn prepare_invocation(
        &self,
        arguments: Value,
    ) -> Result<PreparedToolInvocation, ToolCallError> {
        if self.gates_prepare() {
            self.enter_staged(&arguments).await?;
        }
        let prepared = self.inner.prepare_invocation(arguments).await;
        self.leave_on_error(&prepared).await;
        prepared
    }
    async fn normalize_invocation(
        &self,
        invocation: &PreparedToolInvocation,
    ) -> Result<(), ToolCallError> {
        let normalized = self.inner.normalize_invocation(invocation).await;
        self.leave_on_error(&normalized).await;
        normalized
    }
    async fn before_invocation(
        &self,
        invocation: &PreparedToolInvocation,
    ) -> Result<(), ToolCallError> {
        if !self.gates_prepare() {
            self.enter_staged(&invocation.arguments).await?;
        }
        let before = self.inner.before_invocation(invocation).await;
        self.leave_on_error(&before).await;
        before
    }
    async fn invoke_prepared(
        &self,
        invocation: &PreparedToolInvocation,
    ) -> Result<String, ToolCallError> {
        let result = self.inner.invoke_prepared(invocation).await;
        self.leave_on_error(&result).await;
        result
    }
    async fn after_invocation(
        &self,
        invocation: &PreparedToolInvocation,
        output: String,
    ) -> Result<String, ToolCallError> {
        let result = self.inner.after_invocation(invocation, output).await;
        let told = match &result {
            Ok(output) => Ok(output.clone()),
            Err(error) => Err(message(error)),
        };
        self.leave_staged(told).await;
        result
    }
    async fn discard_invocation(&self, invocation: &PreparedToolInvocation) {
        self.records.lock().remove(&Self::call_id());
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
    fn gated(&self) -> bool {
        true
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
        self.inner.available_to_model() && self.hidden_by_mode().is_none()
    }
    fn hidden_by_mode(&self) -> Option<String> {
        if self.rule.read_only {
            return None;
        }
        let session = match &self.gate {
            Gate::Session(session) => session.clone(),
            // Mounted by definition, and hidden from a subagent that runs in a read-only session.
            Gate::Running => {
                crate::subagents::CURRENT_CALL.try_with(|_| ()).ok()?;
                super::current_scope()?.session().clone()
            }
        };
        let mode = session.mode();
        mode.is_read_only()
            .then(|| super::plan::Limits::of(mode).message(self.inner.name()))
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
        self.declared_read_only
    }
    fn mutates(&self) -> bool {
        self.inner.mutates()
    }
    fn hands_off_work(&self) -> bool {
        self.inner.hands_off_work()
    }
    fn output_reader(&self) -> Option<Arc<dyn ToolBackend>> {
        self.inner.output_reader()
    }
    fn result_limit(&self) -> ish_data_plane::tool_backend::ResultLimit {
        self.inner.result_limit()
    }
    fn own_confinement(&self) -> Option<ish_data_plane::events::CallConfinement> {
        self.inner.own_confinement()
    }
    fn own_tool(&self) -> bool {
        self.inner.own_tool()
    }
    fn takes_every_spelling(&self) -> bool {
        self.inner.takes_every_spelling()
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
