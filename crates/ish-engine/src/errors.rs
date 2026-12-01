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
            } => write!(
                formatter,
                "DataPlanePolicyViolationError: Access denied: {calling_agent} calling {target_tool} cannot access {resource} '{handle}'"
            ),
        }
    }
}

/// Model-reported or locally-derived cost accounting could not be trusted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelUsageError {
    UnpricedCachedTokens,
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
    ApprovalRequired(ApprovalRequiredDetails),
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
    Trace(String),
    ToolExecution(String),
    Other(String),
}

impl std::error::Error for CoreRunnerError {}

impl std::fmt::Display for CoreRunnerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceRegisterResolution(error) => error.fmt(formatter),
            Self::ToolDispatch(error) => error.fmt(formatter),
            Self::ApprovalRequired(details) => write!(
                formatter,
                "ISH_APPROVAL_REQUIRED:{}",
                serde_json::json!({
                    "reason": details.reason,
                    "snapshot_id": details.snapshot_id,
                    "action": details.action,
                })
            ),
            Self::BudgetExceeded(details) => write!(
                formatter,
                "BudgetExceededError: {}; tokens={}, cost=${:.4}",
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
            Self::Trace(message) => write!(formatter, "TraceError: {message}"),
            Self::ToolExecution(message) => write!(formatter, "ToolExecutionError: {message}"),
            Self::Other(message) => formatter.write_str(message),
        }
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

impl From<String> for CoreRunnerError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for CoreRunnerError {
    fn from(message: &str) -> Self {
        Self::Other(message.to_string())
    }
}
