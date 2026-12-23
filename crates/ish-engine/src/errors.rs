/// Structured details for a token or cost budget failure.
#[derive(Clone, Debug, PartialEq)]
pub struct BudgetExceededDetails {
    pub reason: String,
    pub total_tokens: u64,
    pub total_cost_usd: f64,
}

/// Manual approval request emitted before the host tool callback is invoked.
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalRequiredDetails {
    pub reason: String,
    pub snapshot_id: String,
    pub action: serde_json::Value,
    /// The paused run's state as a JSON object: `history` (the conversation up to the paused tool
    /// call), `source_data` and `inherited_source_data` (the `$SOURCE_DATA` registers), and `spent`
    /// (what the run had used, an [`ish_data_plane::approvals::RunSpent`]). Its members
    /// join the approval error's details; `null` when unknown.
    pub paused_state: serde_json::Value,
}

/// A portable `$SOURCE_DATA` reference could not be resolved by the Rust
/// data-plane boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceRegisterResolutionError {
    Missing {
        reference: String,
        target_tool: String,
    },
    AmbiguousLocal {
        reference: String,
        sources: Vec<String>,
    },
    AmbiguousInherited {
        reference: String,
        sources: Vec<String>,
    },
    PolicyError {
        message: String,
    },
}

/// A tool dispatch could not proceed because model-generated call data was
/// invalid, or because the named tool was not registered. Unknown tools are
/// kept as recoverable observations so the model can choose another action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolDispatchError {
    InvalidArguments {
        tool_name: String,
    },
    InvalidUnfoldStrategy {
        tool_name: String,
    },
    EmptyUnfoldArray {
        parameter_name: String,
        tool_name: String,
    },
    FanOutLimitExceeded {
        call_count: usize,
        limit: usize,
    },
    UnknownTool {
        tool_name: String,
    },
}

impl std::fmt::Display for ToolDispatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidArguments { tool_name } => write!(
                formatter,
                "ToolArgumentsError: arguments for '{tool_name}' must be a JSON object"
            ),
            Self::InvalidUnfoldStrategy { tool_name } => write!(
                formatter,
                "SchemaValidationError: Multiple array arguments detected for tool '{tool_name}' without explicit combination strategy ('zip' or 'cartesian_product')"
            ),
            Self::EmptyUnfoldArray {
                parameter_name,
                tool_name,
            } => write!(
                formatter,
                "SchemaValidationError: Cannot unfold empty array argument for parameter '{parameter_name}' in tool '{tool_name}'"
            ),
            Self::FanOutLimitExceeded { call_count, limit } => write!(
                formatter,
                "FanOutLimitExceededError: Unfolded calls count ({call_count}) exceeds limit of {limit}"
            ),
            Self::UnknownTool { tool_name } => write!(formatter, "Tool '{tool_name}' not found"),
        }
    }
}

impl std::fmt::Display for SourceRegisterResolutionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing {
                reference,
                target_tool,
            } => write!(
                formatter,
                "MissingHandleError: Register '{reference}' is empty or unregistered before invoking '{target_tool}'"
            ),
            Self::AmbiguousLocal { sources, .. } => write!(
                formatter,
                "AmbiguityError: Ambiguous $SOURCE_DATA reference with multiple eligible local sources: {sources:?}. Use explicit $SOURCE_DATA:<tool_name>."
            ),
            Self::AmbiguousInherited { sources, .. } => write!(
                formatter,
                "AmbiguityError: Ambiguous $SOURCE_DATA reference with multiple eligible inherited sources: {sources:?}. Use explicit $SOURCE_DATA:<tool_name>."
            ),
            Self::PolicyError { message } => write!(formatter, "DataPlanePolicyError: {message}"),
        }
    }
}

/// Structured details for a user configured guardrail violation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardrailViolationDetails {
    pub stage: String,
    pub violation_type: String,
    pub message: String,
}

/// A security policy rejected a secret marker in tool arguments. Structured
/// fields preserve the destination and nested source location while Display
/// retains the historical SecurityPolicyError text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecurityPolicyViolationDetails {
    pub target_tool: String,
    pub argument_path: String,
    pub marker: Option<String>,
    pub error: crate::permissions::SecurityPolicyError,
}

/// A data-plane access check rejected a handle before it crossed the host
/// adapter boundary. The legacy display string is retained for Rust and C ABI
/// callers, while native bindings can inspect the denial fields directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostHandleAccessError {
    Cancelled,
    Denied {
        calling_agent: String,
        target_tool: String,
        resource: String,
        handle: String,
        /// The failed policy callback the denial came from (a failed callback fails closed): the
        /// error text carries its id ([`ish_data_plane::callback_failure`]).
        callback_failure: Option<u64>,
    },
}

impl std::fmt::Display for HostHandleAccessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(formatter, "StreamCancelled: execution cancelled"),
            Self::Denied {
                calling_agent,
                target_tool,
                resource,
                handle,
                callback_failure,
            } => {
                write!(
                    formatter,
                    "DataPlanePolicyViolationError: Access denied: {calling_agent} calling {target_tool} cannot access {resource} '{handle}'"
                )?;
                match callback_failure {
                    Some(id) => formatter.write_str(&ish_data_plane::callback_failure::marker(*id)),
                    None => Ok(()),
                }
            }
        }
    }
}

/// Model-reported or locally-derived cost accounting could not be trusted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelUsageError {
    /// Cache tokens were billed and the run has no cache rate to price them.
    UnpricedCachedTokens,
    /// A billed call or attempt has no price at all (the provider priced none of it and the run
    /// has no rates of its own) while a cost cap is in force. `model` names the model when known.
    UnpricedCall {
        model: Option<String>,
    },
    InvalidEstimatedCost,
    MissingCostProvenance,
    InvalidCostProvenance(String),
    NonFiniteAggregateCost,
}

/// Checkpoint setup failures with stable categories for native bindings.
/// `Display` preserves the historical public error strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunnerCheckpointError {
    InvalidOptions,
    MissingLogger,
    /// An execution, persistence, or resume failure already formatted for the
    /// legacy runner API. Retaining the formatted text keeps adapter behavior
    /// stable while preserving its checkpoint error category for native APIs.
    Execution(String),
}

impl std::fmt::Display for RunnerCheckpointError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidOptions => formatter.write_str(
                "RunnerCheckpointError: run_id and execution_fingerprint must be non-empty",
            ),
            Self::MissingLogger => formatter.write_str(
                "RunnerCheckpointError: checkpointing requires a configured SQLite WAL logger",
            ),
            Self::Execution(message) => formatter.write_str(message),
        }
    }
}

impl std::fmt::Display for ModelUsageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnpricedCachedTokens => formatter.write_str(
                "ModelUsageError: cached prompt usage was reported without cache-specific pricing; cannot enforce max_cost_usd accurately",
            ),
            Self::UnpricedCall { model } => write!(
                formatter,
                "ModelUsageError: {} has no price; max_cost_usd can be enforced only when every billed call is priced (set the run's per-token rates, or use a provider that reports the cost of every call)",
                match model {
                    Some(model) => format!("a call to model '{model}'"),
                    None => "a model call".to_string(),
                }
            ),
            Self::InvalidEstimatedCost => formatter.write_str(
                "ModelUsageError: estimated cost must be a finite non-negative number",
            ),
            Self::MissingCostProvenance => formatter.write_str(
                "ModelUsageError: cost budget requires provenance for the cost estimate returned by the model",
            ),
            Self::InvalidCostProvenance(message) => write!(
                formatter,
                "ModelUsageError: cost budget cannot use stale pricing: {message}"
            ),
            Self::NonFiniteAggregateCost => {
                formatter.write_str("ModelUsageError: aggregate estimated cost must be finite")
            }
        }
    }
}

/// Typed run errors exposed to native host bindings. Existing String-returning
/// APIs continue to format this error with the established message.
#[derive(Clone, Debug, PartialEq)]
pub enum CoreRunnerError {
    ApprovalRequired(Box<ApprovalRequiredDetails>),
    SourceRegisterResolution(SourceRegisterResolutionError),
    ToolDispatch(ToolDispatchError),
    BudgetExceeded(BudgetExceededDetails),
    ModelUsage(ModelUsageError),
    /// Provider/request failure returned by a typed model backend. The display
    /// form is identical to the legacy model error string.
    ModelFailure(crate::models::ModelError),
    HostHandleAccess(HostHandleAccessError),
    SecurityPolicyViolation(Box<SecurityPolicyViolationDetails>),
    GuardrailConfiguration(String),
    GuardrailViolation(GuardrailViolationDetails),
    CostConfiguration(String),
    StructuredOutputConfiguration(String),
    /// Durable-checkpoint configuration or lifecycle failure. The payload
    /// retains the established `RunnerCheckpointError:` message for adapters.
    Checkpoint(RunnerCheckpointError),
    SessionHistory(String),
    /// The history given to a run (by the caller, or stored under its `session_id`) breaks the
    /// tool-call pairing every provider requires (one result per call, in order, right after the calls):
    /// the run is refused before any request instead of failing at the provider.
    InvalidHistory(String),
    /// An image of the run's prompt that cannot be sent (`index`: its zero-based place among the
    /// prompt's parts): the run is refused before any request, and nothing of it is stored.
    InvalidPromptImage {
        index: usize,
        reason: String,
    },
    Trace(String),
    ToolExecution(String),
    /// The sandbox of a tool cannot be used: no container engine, one that does not answer, or one the
    /// application says cannot be had.
    SandboxUnavailable(String),
    /// The request cannot fit the context window even after compaction (A.8):
    /// the run ends with stop reason `context_overflow`.
    ContextOverflow(String),
    /// The final answer did not match the requested schema after every repair attempt.
    StructuredOutput(String),
    /// A lifecycle hook failed; the message is the hook's own.
    LifecycleHook(String),
    /// A `$SOURCE_DATA` or handle argument of a call could not be resolved, or the data-plane
    /// policy or access control refused it. The message starts with the error's class name.
    DataPlane(String),
    /// The loop's own failure (a task of it panicked), not one of the model, a tool or the caller.
    Other(String),
}

impl std::error::Error for CoreRunnerError {}

impl CoreRunnerError {
    /// The error of a run that the fatal failure `text` of a tool ended.
    pub(crate) fn fatal_tool(text: String) -> Self {
        match ish_data_plane::tool_backend::ToolCallError::sandbox_unavailable_reason(&text) {
            Some(reason) => Self::SandboxUnavailable(reason.to_string()),
            None => Self::ToolExecution(text),
        }
    }
}

impl std::fmt::Display for CoreRunnerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceRegisterResolution(error) => error.fmt(formatter),
            Self::ToolDispatch(error) => error.fmt(formatter),
            Self::ApprovalRequired(details) => {
                write!(formatter, "Approval required: {}", details.reason)
            }
            Self::BudgetExceeded(details) => write!(
                formatter,
                "Budget exceeded: {} (tokens: {}, cost: ${:.4})",
                details.reason, details.total_tokens, details.total_cost_usd
            ),
            Self::ModelUsage(error) => error.fmt(formatter),
            Self::ModelFailure(error) => error.fmt(formatter),
            Self::HostHandleAccess(error) => error.fmt(formatter),
            Self::SecurityPolicyViolation(details) => details.error.fmt(formatter),
            Self::GuardrailConfiguration(message) => {
                write!(formatter, "GuardrailConfigurationError: {message}")
            }
            Self::GuardrailViolation(details) => write!(
                formatter,
                "GuardrailViolationError: {}: {}: {}",
                details.stage, details.violation_type, details.message
            ),
            Self::CostConfiguration(message) => {
                write!(formatter, "CostConfigurationError: {message}")
            }
            Self::StructuredOutputConfiguration(message) => {
                write!(formatter, "StructuredOutputConfigurationError: {message}")
            }
            Self::Checkpoint(error) => error.fmt(formatter),
            Self::SessionHistory(message) => write!(formatter, "SessionHistoryError: {message}"),
            Self::InvalidHistory(message) => write!(formatter, "InvalidHistoryError: {message}"),
            Self::InvalidPromptImage { index, reason } => {
                write!(formatter, "Invalid image in prompt part {index}: {reason}")
            }
            Self::Trace(message) => write!(formatter, "TraceError: {message}"),
            Self::ToolExecution(message) => write!(formatter, "ToolExecutionError: {message}"),
            Self::SandboxUnavailable(message) => formatter.write_str(message),
            Self::ContextOverflow(message) => write!(formatter, "context_overflow: {message}"),
            Self::StructuredOutput(message) => {
                write!(formatter, "StructuredOutputValidationError: {message}")
            }
            Self::LifecycleHook(message) | Self::DataPlane(message) | Self::Other(message) => {
                formatter.write_str(message)
            }
        }
    }
}

impl CoreRunnerError {
    /// Stable machine code and structured details for hosts that cannot inspect the Rust enum
    /// (the C ABI error envelope). `details.kind` is the variant name in snake_case; the other
    /// fields are the variant's data, so a host can rebuild a typed exception without parsing
    /// the message. `code` is `None` for an untyped `Other` error.
    pub fn abi_error_details(&self) -> (Option<&'static str>, serde_json::Value) {
        use serde_json::json;
        match self {
            Self::ApprovalRequired(details) => {
                let mut members = json!({
                    "kind": "approval_required",
                    "reason": details.reason,
                    "snapshot_id": details.snapshot_id,
                    "action": details.action,
                });
                // A member the paused run did not report is left out, not null.
                for name in ["history", "source_data", "inherited_source_data", "spent"] {
                    if let Some(value) = details.paused_state.get(name) {
                        members[name] = value.clone();
                    }
                }
                (Some("approval_required"), members)
            }
            Self::SourceRegisterResolution(error) => {
                let (code, mut details) = match error {
                    SourceRegisterResolutionError::Missing {
                        reference,
                        target_tool,
                    } => (
                        "source_register_missing",
                        json!({"resolution": "missing", "reference": reference, "target_tool": target_tool}),
                    ),
                    SourceRegisterResolutionError::AmbiguousLocal { reference, sources } => (
                        "source_register_ambiguous_local",
                        json!({"resolution": "ambiguous_local", "reference": reference, "sources": sources}),
                    ),
                    SourceRegisterResolutionError::AmbiguousInherited { reference, sources } => (
                        "source_register_ambiguous_inherited",
                        json!({"resolution": "ambiguous_inherited", "reference": reference, "sources": sources}),
                    ),
                    SourceRegisterResolutionError::PolicyError { message } => (
                        "source_register_policy_error",
                        json!({"resolution": "policy_error", "message": message}),
                    ),
                };
                details["kind"] = json!("source_register_resolution");
                (Some(code), details)
            }
            Self::ToolDispatch(error) => {
                let mut details = match error {
                    ToolDispatchError::InvalidArguments { tool_name } => {
                        json!({"reason": "invalid_arguments", "tool_name": tool_name})
                    }
                    ToolDispatchError::InvalidUnfoldStrategy { tool_name } => {
                        json!({"reason": "invalid_unfold_strategy", "tool_name": tool_name})
                    }
                    ToolDispatchError::EmptyUnfoldArray {
                        parameter_name,
                        tool_name,
                    } => {
                        json!({"reason": "empty_unfold_array", "tool_name": tool_name, "parameter_name": parameter_name})
                    }
                    ToolDispatchError::FanOutLimitExceeded { call_count, limit } => {
                        json!({"reason": "fan_out_limit_exceeded", "call_count": call_count, "limit": limit})
                    }
                    ToolDispatchError::UnknownTool { tool_name } => {
                        json!({"reason": "unknown_tool", "tool_name": tool_name})
                    }
                };
                details["kind"] = json!("tool_dispatch");
                (Some("tool_dispatch_error"), details)
            }
            Self::BudgetExceeded(details) => (
                Some("budget_exceeded"),
                json!({
                    "kind": "budget_exceeded",
                    "reason": details.reason,
                    "total_tokens": details.total_tokens,
                    "total_cost_usd": details.total_cost_usd,
                }),
            ),
            Self::ModelUsage(error) => {
                let reason = match error {
                    ModelUsageError::UnpricedCachedTokens => "unpriced_cached_tokens",
                    ModelUsageError::UnpricedCall { .. } => "unpriced_call",
                    ModelUsageError::InvalidEstimatedCost => "invalid_estimated_cost",
                    ModelUsageError::MissingCostProvenance => "missing_cost_provenance",
                    ModelUsageError::InvalidCostProvenance(_) => "invalid_cost_provenance",
                    ModelUsageError::NonFiniteAggregateCost => "non_finite_aggregate_cost",
                };
                (
                    Some("model_usage_error"),
                    json!({"kind": "model_usage", "reason": reason, "message": error.to_string()}),
                )
            }
            Self::ModelFailure(error) => match error.cause() {
                crate::models::ModelError::MissingCredential { variables, .. } => {
                    (Some("auth_required"), json!({"variables": variables}))
                }
                cause => {
                    let mut details =
                        json!({"kind": "model_failure", "message": error.to_string()});
                    if let Some(seconds) = cause.retry_after_seconds() {
                        details["retry_after_seconds"] = json!(seconds);
                    }
                    (Some("model_failure"), details)
                }
            },
            Self::HostHandleAccess(error) => match error {
                HostHandleAccessError::Cancelled => (
                    Some("stream_cancelled"),
                    json!({"kind": "host_handle_access", "access": "cancelled"}),
                ),
                HostHandleAccessError::Denied {
                    calling_agent,
                    target_tool,
                    resource,
                    handle,
                    ..
                } => (
                    Some("host_handle_access_denied"),
                    json!({
                        "kind": "host_handle_access",
                        "access": "denied",
                        "calling_agent": calling_agent,
                        "target_tool": target_tool,
                        "resource": resource,
                        "handle": handle,
                    }),
                ),
            },
            Self::SecurityPolicyViolation(details) => {
                let mut members = json!({
                    "kind": "security_policy_violation",
                    "target_tool": details.target_tool,
                    "argument_path": details.argument_path,
                });
                if let Some(marker) = &details.marker {
                    members["marker"] = json!(marker);
                }
                (Some("security_policy_violation"), members)
            }
            Self::GuardrailConfiguration(message) => (
                Some("guardrail_configuration"),
                json!({"kind": "guardrail_configuration", "message": message}),
            ),
            Self::GuardrailViolation(details) => (
                Some("guardrail_violation"),
                json!({
                    "kind": "guardrail_violation",
                    "stage": details.stage,
                    "violation_type": details.violation_type,
                    "message": details.message,
                }),
            ),
            Self::CostConfiguration(message) => (
                Some("cost_configuration"),
                json!({"kind": "cost_configuration", "message": message}),
            ),
            Self::StructuredOutputConfiguration(message) => (
                Some("structured_output_configuration"),
                json!({"kind": "structured_output_configuration", "message": message}),
            ),
            Self::Checkpoint(error) => {
                let reason = match error {
                    RunnerCheckpointError::InvalidOptions => "invalid_options",
                    RunnerCheckpointError::MissingLogger => "missing_logger",
                    RunnerCheckpointError::Execution(_) => "execution",
                };
                (
                    Some("checkpoint_error"),
                    json!({"kind": "checkpoint", "reason": reason, "message": error.to_string()}),
                )
            }
            Self::SessionHistory(message) => (
                Some("session_history"),
                json!({"kind": "session_history", "message": message}),
            ),
            Self::InvalidHistory(message) => (
                Some("invalid_argument"),
                json!({"kind": "invalid_history", "message": message}),
            ),
            Self::InvalidPromptImage { index, reason } => (
                Some("invalid_argument"),
                json!({"kind": "invalid_image", "index": index, "reason": reason}),
            ),
            Self::Trace(message) => (
                Some("trace_error"),
                json!({"kind": "trace", "message": message}),
            ),
            Self::ToolExecution(message) => (
                Some("tool_execution"),
                json!({"kind": "tool_execution", "message": message}),
            ),
            Self::SandboxUnavailable(message) => (
                Some("sandbox_unavailable"),
                json!({"kind": "sandbox_unavailable", "message": message}),
            ),
            Self::ContextOverflow(message) => (
                Some("context_overflow"),
                json!({"kind": "context_overflow", "message": message}),
            ),
            Self::StructuredOutput(message) => (
                Some("structured_output_invalid"),
                json!({"kind": "structured_output", "message": message}),
            ),
            Self::LifecycleHook(message) => (
                Some("lifecycle_hook_failed"),
                json!({"kind": "lifecycle_hook_failed", "message": message}),
            ),
            Self::Other(message) => (None, json!({"kind": "other", "message": message})),
            Self::DataPlane(message) => {
                const PREFIXES: [(&str, &str, &str); 4] = [
                    (
                        "DataPlanePolicyError: ",
                        "DataPlanePolicyError",
                        "data_plane_policy_violation",
                    ),
                    (
                        "DataPlanePolicyViolationError: ",
                        "DataPlanePolicyViolationError",
                        "data_plane_policy_violation",
                    ),
                    (
                        "MissingHandleError: ",
                        "MissingHandleError",
                        "missing_handle",
                    ),
                    ("AmbiguityError: ", "AmbiguityError", "ambiguity"),
                ];
                for (prefix, class, code) in PREFIXES {
                    if let Some(rest) = message.strip_prefix(prefix) {
                        return (
                            Some(code),
                            json!({"kind": "other", "error_class": class, "message": rest}),
                        );
                    }
                }
                // A host access control or sanitizer that failed: the call is refused.
                (
                    Some("data_plane_policy_violation"),
                    json!({"kind": "other", "message": message}),
                )
            }
        }
    }
}

impl CoreRunnerError {
    /// The run was cancelled rather than failed.
    pub(crate) fn is_cancelled(&self) -> bool {
        matches!(
            self,
            Self::HostHandleAccess(HostHandleAccessError::Cancelled)
        )
    }

    /// The payload of a session's `error` event: the code, message and details `agent.run` fails
    /// with, without the paused run's history and registers, which no event carries.
    pub(crate) fn event_payload(&self) -> serde_json::Value {
        let (code, mut details) = self.abi_error_details();
        if let (Self::ApprovalRequired(_), Some(members)) = (self, details.as_object_mut()) {
            for name in ["history", "source_data", "inherited_source_data"] {
                members.remove(name);
            }
        }
        serde_json::json!({
            "code": code.unwrap_or("unclassified_error"),
            "message": self.to_string(),
            "details": details,
        })
    }
}

impl From<ToolDispatchError> for CoreRunnerError {
    fn from(err: ToolDispatchError) -> Self {
        Self::ToolDispatch(err)
    }
}

impl From<SourceRegisterResolutionError> for CoreRunnerError {
    fn from(err: SourceRegisterResolutionError) -> Self {
        Self::SourceRegisterResolution(err)
    }
}

impl From<HostHandleAccessError> for CoreRunnerError {
    fn from(err: HostHandleAccessError) -> Self {
        Self::HostHandleAccess(err)
    }
}

impl From<ModelUsageError> for CoreRunnerError {
    fn from(err: ModelUsageError) -> Self {
        Self::ModelUsage(err)
    }
}

impl From<crate::models::ModelError> for CoreRunnerError {
    fn from(err: crate::models::ModelError) -> Self {
        Self::ModelFailure(err)
    }
}

impl From<RunnerCheckpointError> for CoreRunnerError {
    fn from(err: RunnerCheckpointError) -> Self {
        Self::Checkpoint(err)
    }
}

impl From<GuardrailViolationDetails> for CoreRunnerError {
    fn from(details: GuardrailViolationDetails) -> Self {
        Self::GuardrailViolation(details)
    }
}
