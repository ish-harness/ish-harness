pub(crate) use crate as runner;
pub(crate) use ish_context as context;
pub(crate) use ish_data_plane::{barrier, crypto, interceptors, permissions, types};
pub(crate) use ish_models as models;
pub(crate) use ish_storage::wal as persistence;

pub mod access;
pub mod agent;
pub mod agent_presets;
pub use agent::{Agent, AgentBuilder};
pub mod async_delegation;
pub use async_delegation::AsyncDelegationFleet;
pub mod acp;
pub mod approval_resume;
pub mod changes;
pub mod http_api;
pub mod session;
pub mod settings;
pub mod speculative;
pub mod sse;
pub mod steering;
#[cfg(test)]
mod stream_attempt_tests;
pub mod subagents;
#[cfg(test)]
mod test_python;
pub mod usage_scopes;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;

use crate::barrier::ArtifactBarrierConfig;
use crate::models::CostRateRequirement;
pub use crate::models::ModelBackend;
use crate::permissions::SecurityPolicyError;
pub use crate::persistence::SqliteWalLogger;
use crate::types::{AgentResult, ChatMessage, MessagePart, ModelUsage, ToolCall};

pub mod errors;
pub use errors::{
    ApprovalRequiredDetails, BudgetExceededDetails, CoreRunnerError, GuardrailViolationDetails,
    HostHandleAccessError, ModelUsageError, RunnerCheckpointError, SecurityPolicyViolationDetails,
    SourceRegisterResolutionError, ToolDispatchError,
};
pub use native_agent_tools::{context_agent_tools, memory_agent_tools, skill_agent_tools};

pub mod plan;
pub use plan::{
    assemble_system_prompt, update_plan_tool_descriptor, update_plan_tool_parameters_schema,
    PlanState, PlanStep, DEFAULT_AGENT_SYSTEM_PROMPT,
};
pub mod transcript;

pub mod compaction;
pub mod context_archive;
pub mod counting;
pub(crate) mod history_shape;
#[cfg(test)]
mod loop_acceptance;
pub mod loop_engine;
pub mod model_adapter;
pub mod native_agent_tools;
pub mod presets;
pub mod replies;
pub mod schedule;
pub mod stuck;
pub mod tool_args;
pub mod window;
pub mod window_runtime;
pub use native_agent_tools as agent_tools;
pub mod resumable;
use context_archive::{
    context_archive_tool_schema, is_context_archive_key, read_context_archive, ContextArchiveTool,
    CONTEXT_ARCHIVE_TOOL_NAME,
};

pub use crate::data_plane::tool_backend::{
    accepts_secret_at_path, find_secret_marker_path, schema_for_argument_path,
    PreparedToolInvocation, ToolBackend, ToolCallContext, ToolCallError, ToolHandleResolutionMode,
};

pub mod batch;
pub(crate) use batch::*;
pub mod tool_results;
pub mod turn_loop;
pub use turn_loop::{CompactReport, CompactRequest};

pub mod config;
pub use config::*;

mod data_plane;
pub use data_plane::{
    compact_and_tombstone_messages, compact_and_tombstone_messages_recoverable,
    dereference_json_value, dereference_json_value_with_policy, virtualize_tool_output,
};
use data_plane::{
    dereference_json_value_with_access_control, dereference_json_value_with_async_access_control,
    try_dereference_source_registers, try_dereference_source_registers_async,
    try_dereference_source_registers_with_access_control, try_validate_host_handle_access,
    try_validate_host_handle_access_async,
};

pub struct CoreRunner {
    pub model: Arc<dyn ModelBackend>,
    pub tools: HashMap<String, Arc<dyn ToolBackend>>,
    pub config: RunnerConfig,
    pub(crate) results: Option<tool_results::ToolResults>,
}

/// A text prompt as parts: one text part, or none for an empty prompt (no new user message).
pub(crate) fn prompt_parts(text: impl Into<String>) -> Vec<MessagePart> {
    let text = text.into();
    if text.is_empty() {
        Vec::new()
    } else {
        vec![MessagePart::text(text)]
    }
}

/// A prompt as it is stored and sent: each image within the model's image limits (`None`: the
/// limits of an unknown model), no empty text. The first image that cannot be decoded, or that
/// stays over the byte limit after scaling, is an error with its place among `parts`.
pub fn prepare_prompt(
    parts: Vec<MessagePart>,
    image_limits: Option<ish_models::limits::ImageLimits>,
) -> Result<Vec<MessagePart>, CoreRunnerError> {
    let policy = ish_models::images::ImagePolicy::new(true, image_limits);
    let mut prepared = Vec::with_capacity(parts.len());
    for (index, part) in parts.into_iter().enumerate() {
        match part {
            MessagePart::Text { text } if text.is_empty() => {}
            MessagePart::Image { media_type, data } => {
                let (media_type, data) =
                    ish_models::images::prepare_image(&media_type, &data, &policy)
                        .map_err(|reason| CoreRunnerError::InvalidPromptImage { index, reason })?;
                prepared.push(MessagePart::Image { media_type, data });
            }
            part => prepared.push(part),
        }
    }
    Ok(prepared)
}

impl CoreRunner {
    pub(crate) fn validate_run_configuration(&self) -> Result<(), CoreRunnerError> {
        if let Some(error) = self.config.guardrail_config_error.as_deref() {
            return Err(CoreRunnerError::GuardrailConfiguration(error.to_string()));
        }
        if let Some(error) = self.config.cost_validation_error() {
            return Err(CoreRunnerError::CostConfiguration(error.clone()));
        }
        if let Some(error) = self
            .config
            .cost_budget_provenance_error(self.model.as_ref())
        {
            return Err(CoreRunnerError::CostConfiguration(error));
        }
        if let Some(error) = self.config.structured_output_config_error.as_deref() {
            return Err(CoreRunnerError::StructuredOutputConfiguration(
                error.to_string(),
            ));
        }
        Ok(())
    }

    pub fn new(
        model: Arc<dyn ModelBackend>,
        tools: Vec<Arc<dyn ToolBackend>>,
        max_turns: usize,
        artifact_barrier: ArtifactBarrierConfig,
    ) -> Self {
        let config = RunnerConfig {
            max_turns,
            artifact_barrier: Some(artifact_barrier),
            ..Default::default()
        };
        Self::with_config(
            model,
            tools,
            max_turns,
            config.artifact_barrier.clone().unwrap_or_default(),
            config,
        )
    }

    pub fn with_config(
        model: Arc<dyn ModelBackend>,
        tools: Vec<Arc<dyn ToolBackend>>,
        max_turns: usize,
        artifact_barrier: ArtifactBarrierConfig,
        mut config: RunnerConfig,
    ) -> Self {
        config.max_turns = max_turns;
        config.keep_original_caps();
        config.artifact_barrier = Some(artifact_barrier);
        let mut tool_map = HashMap::new();
        for t in tools {
            tool_map.insert(t.name().to_string(), t);
        }
        let results = tool_results::ToolResults::mount(&mut tool_map);
        Self {
            model,
            tools: tool_map,
            config,
            results,
        }
    }

    pub async fn run(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
    ) -> Result<AgentResult, String> {
        self.run_with_history(trace_id, system_prompt, user_prompt, None)
            .await
    }

    /// Run a child invocation with a per-call source register while reusing
    /// this runner's model, tool backends, and portable configuration.
    pub async fn run_with_source_data(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        source_data: HashMap<String, String>,
    ) -> Result<AgentResult, String> {
        self.run_with_source_data_cancellable(
            trace_id,
            system_prompt,
            user_prompt,
            source_data,
            None,
        )
        .await
    }

    /// Run a nested invocation with a per-call source register and shared
    /// cancellation signal while reusing this runner's model and tools.
    pub async fn run_with_source_data_cancellable(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        source_data: HashMap<String, String>,
        cancellation: Option<CancellationToken>,
    ) -> Result<AgentResult, String> {
        self.run_with_source_data_parented_cancellable(
            trace_id,
            system_prompt,
            user_prompt,
            source_data,
            cancellation,
            None,
            None,
        )
        .await
    }

    /// Run a nested invocation with source data, cancellation, and persisted
    /// trace-parent linkage supplied by the dispatching tool.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_source_data_parented_cancellable(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        source_data: HashMap<String, String>,
        cancellation: Option<CancellationToken>,
        parent_trace_id: Option<String>,
        parent_span_id: Option<String>,
    ) -> Result<AgentResult, String> {
        self.run_with_source_data_parented_events(
            trace_id,
            system_prompt,
            user_prompt,
            source_data,
            cancellation,
            parent_trace_id,
            parent_span_id,
            None,
        )
        .await
    }

    /// [`Self::run_with_source_data_parented_cancellable`] reporting the
    /// nested run's events.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_source_data_parented_events(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        source_data: HashMap<String, String>,
        cancellation: Option<CancellationToken>,
        parent_trace_id: Option<String>,
        parent_span_id: Option<String>,
        on_event: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    ) -> Result<AgentResult, String> {
        let mut config = self.config.clone();
        config.initial_source_data = source_data.clone();
        config.inherited_source_data = source_data;
        let max_turns = config.max_turns;
        let artifact_barrier = config.artifact_barrier.clone().unwrap_or_default();
        let child = Self::with_config(
            Arc::clone(&self.model),
            self.tools.values().cloned().collect(),
            max_turns,
            artifact_barrier,
            config,
        );
        let trace_id = parent_trace_id.unwrap_or(trace_id);
        child
            .run_with_history_events_parented(
                trace_id,
                system_prompt,
                prompt_parts(user_prompt),
                None,
                None,
                on_event,
                cancellation,
                None,
                parent_span_id,
            )
            .await
    }

    pub async fn run_with_history(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
    ) -> Result<AgentResult, String> {
        self.run_with_history_events(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    /// Run beneath a validated W3C trace context. The resulting agent run is
    /// represented by a local root span whose parent is the caller's span;
    /// model and tool spans are persisted as descendants of that root.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_trace_context(
        &self,
        context: crate::interceptors::TraceContext,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
        on_event: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
        cancellation: Option<CancellationToken>,
        checkpoint: Option<RunnerCheckpointOptions>,
    ) -> Result<AgentResult, String> {
        let trace_id = context.traceparent.trace_id.clone();
        self.run_with_history_events(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            session_id,
            on_event,
            cancellation,
            checkpoint,
            Some(context),
        )
        .await
    }

    /// Run with persisted conversation history managed by the Rust core.
    /// Session hydration and append are enabled only when a native logger is
    /// configured, keeping the portable session policy shared by all bindings.
    pub async fn run_with_session_history(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
    ) -> Result<AgentResult, String> {
        self.run_with_session_history_cancellable(
            trace_id,
            system_prompt,
            user_prompt,
            existing_history,
            session_id,
            None,
        )
        .await
    }

    /// Cancellable session-history variant for hosts that do not stream events.
    pub async fn run_with_session_history_cancellable(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
        cancellation: Option<CancellationToken>,
    ) -> Result<AgentResult, String> {
        self.run_with_history_events(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            session_id,
            None,
            cancellation,
            None,
            None,
        )
        .await
    }

    pub async fn run_with_history_streaming(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        on_event: &mut (dyn FnMut(crate::types::StreamEvent) + Send),
    ) -> Result<AgentResult, String> {
        self.run_with_history_events(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            None,
            Some(on_event),
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_session_history_streaming(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
        on_event: &mut (dyn FnMut(crate::types::StreamEvent) + Send),
        cancellation: CancellationToken,
    ) -> Result<AgentResult, String> {
        self.run_with_history_events(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            session_id,
            Some(on_event),
            Some(cancellation),
            None,
            None,
        )
        .await
    }

    pub async fn run_with_history_streaming_cancellable(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        on_event: &mut (dyn FnMut(crate::types::StreamEvent) + Send),
        cancellation: CancellationToken,
    ) -> Result<AgentResult, String> {
        self.run_with_history_events(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            None,
            Some(on_event),
            Some(cancellation),
            None,
            None,
        )
        .await
    }

    /// A streaming, cancellable run whose prompt is made of parts: text and images. Each image is
    /// held to the model's image limits first; one that cannot be sent refuses the run
    /// ([`CoreRunnerError::InvalidPromptImage`]) before anything is sent or stored. The text of
    /// the parts is what the input guardrail checks.
    pub async fn run_with_parts_streaming_cancellable(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: Vec<MessagePart>,
        existing_history: Option<Vec<ChatMessage>>,
        on_event: &mut (dyn FnMut(crate::types::StreamEvent) + Send),
        cancellation: CancellationToken,
    ) -> Result<AgentResult, CoreRunnerError> {
        self.run_with_history_events_typed_parented(
            trace_id,
            system_prompt,
            user_prompt,
            existing_history,
            None,
            Some(on_event),
            Some(cancellation),
            None,
            None,
            None,
        )
        .await
    }

    /// Run with an optional durable checkpoint. Checkpoints require the
    /// configured SQLite WAL logger. Host callbacks and model identities that
    /// Rust cannot inspect must be bound through `execution_fingerprint`.
    pub async fn run_with_checkpoint(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        checkpoint: Option<RunnerCheckpointOptions>,
    ) -> Result<AgentResult, String> {
        self.run_with_history_events(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            None,
            None,
            None,
            checkpoint,
            None,
        )
        .await
    }

    /// Streaming, cancellable run with an optional durable checkpoint.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_checkpoint_streaming(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        on_event: &mut (dyn FnMut(crate::types::StreamEvent) + Send),
        cancellation: CancellationToken,
        checkpoint: Option<RunnerCheckpointOptions>,
    ) -> Result<AgentResult, String> {
        self.run_with_history_events(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            None,
            Some(on_event),
            Some(cancellation),
            checkpoint,
            None,
        )
        .await
    }

    /// Session-history variant of [`CoreRunner::run_with_checkpoint`].
    pub async fn run_with_session_history_checkpoint(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
        checkpoint: Option<RunnerCheckpointOptions>,
    ) -> Result<AgentResult, String> {
        self.run_with_session_history_checkpoint_cancellable(
            trace_id,
            system_prompt,
            user_prompt,
            existing_history,
            session_id,
            checkpoint,
            None,
        )
        .await
    }

    /// Cancellable checkpointed session-history variant for non-streaming hosts.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_session_history_checkpoint_cancellable(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
        checkpoint: Option<RunnerCheckpointOptions>,
        cancellation: Option<CancellationToken>,
    ) -> Result<AgentResult, String> {
        self.run_with_history_events(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            session_id,
            None,
            cancellation,
            checkpoint,
            None,
        )
        .await
    }

    /// Streaming, cancellable session-history variant of checkpointed runs.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_session_history_streaming_checkpoint(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
        on_event: &mut (dyn FnMut(crate::types::StreamEvent) + Send),
        cancellation: CancellationToken,
        checkpoint: Option<RunnerCheckpointOptions>,
    ) -> Result<AgentResult, String> {
        self.run_with_history_events(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            session_id,
            Some(on_event),
            Some(cancellation),
            checkpoint,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_with_history_events(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: Vec<MessagePart>,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
        on_event: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
        cancellation: Option<CancellationToken>,
        checkpoint: Option<RunnerCheckpointOptions>,
        parent_context: Option<crate::interceptors::TraceContext>,
    ) -> Result<AgentResult, String> {
        self.run_with_history_events_typed_parented(
            trace_id,
            system_prompt,
            user_prompt,
            existing_history,
            session_id,
            on_event,
            cancellation,
            checkpoint,
            parent_context,
            None,
        )
        .await
        .map_err(|error| error.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_with_history_events_parented(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: Vec<MessagePart>,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
        on_event: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
        cancellation: Option<CancellationToken>,
        checkpoint: Option<RunnerCheckpointOptions>,
        parent_span_id: Option<String>,
    ) -> Result<AgentResult, String> {
        self.run_with_history_events_typed_parented(
            trace_id,
            system_prompt,
            user_prompt,
            existing_history,
            session_id,
            on_event,
            cancellation,
            checkpoint,
            None,
            parent_span_id,
        )
        .await
        .map_err(|error| error.to_string())
    }

    /// Run while retaining structured host failure details for native host
    /// adapters. The public legacy run methods continue to return their
    /// established String errors for C ABI and source compatibility.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_history_events_typed(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: String,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
        on_event: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
        cancellation: Option<CancellationToken>,
        checkpoint: Option<RunnerCheckpointOptions>,
        parent_context: Option<crate::interceptors::TraceContext>,
    ) -> Result<AgentResult, CoreRunnerError> {
        self.run_with_history_events_typed_parented(
            trace_id,
            system_prompt,
            prompt_parts(user_prompt),
            existing_history,
            session_id,
            on_event,
            cancellation,
            checkpoint,
            parent_context,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_with_history_events_typed_parented(
        &self,
        trace_id: String,
        system_prompt: Option<String>,
        user_prompt: Vec<MessagePart>,
        existing_history: Option<Vec<ChatMessage>>,
        session_id: Option<String>,
        on_event: Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
        cancellation: Option<CancellationToken>,
        checkpoint: Option<RunnerCheckpointOptions>,
        parent_context: Option<crate::interceptors::TraceContext>,
        parent_span_id: Option<String>,
    ) -> Result<AgentResult, CoreRunnerError> {
        // Before anything runs, is stored or is sent. From here on the prompt is the prepared one.
        let image_limits = self.model.resolved_limits().image_limits;
        let has_image = |part: &MessagePart| matches!(part, MessagePart::Image { .. });
        let user_prompt = if user_prompt.iter().any(has_image) {
            // Decoding and scaling an image takes the processor for a while: not on a worker that
            // other runs share.
            tokio::task::spawn_blocking(move || prepare_prompt(user_prompt, image_limits))
                .await
                .map_err(|error| {
                    CoreRunnerError::Other(format!("preparing the prompt: {error}"))
                })??
        } else {
            prepare_prompt(user_prompt, image_limits)?
        };
        // Drafting changes the effective prompt, initial source data, and
        // remaining budgets. Keep checkpoint creation and resume identities
        // stable by disabling drafting for every checkpointed invocation.
        let can_prefetch = checkpoint.is_none();
        if can_prefetch {
            self.validate_run_configuration()?;
        }
        let prefetch_started = Instant::now();
        let speculative = if can_prefetch {
            crate::speculative::run_prefetch(
                self,
                &user_prompt,
                &trace_id,
                cancellation.clone(),
                parent_context.clone(),
                parent_span_id.clone(),
            )
            .await?
        } else {
            None
        };
        let Some(speculative) = speculative else {
            return self
                .run_with_history_events_impl(crate::runner::turn_loop::TurnLoopRunArgs {
                    trace_id,
                    system_prompt,
                    user_prompt,
                    existing_history,
                    session_id,
                    on_event,
                    cancellation,
                    checkpoint,
                    parent_context,
                    parent_span_id,
                })
                .await;
        };

        let mut history = existing_history.unwrap_or_default();
        history.extend(speculative.history);
        let mut config = self.config.clone();
        config
            .initial_source_data
            .extend(speculative.initial_source_data);
        if let Some(limit) = config.max_total_tokens {
            config.max_total_tokens =
                Some(limit.saturating_sub(speculative.agent_result.total_tokens as usize));
        }
        if let Some(limit) = config.max_cost_usd {
            config.max_cost_usd = Some((limit - speculative.agent_result.total_cost_usd).max(0.0));
        }
        let max_turns = config.max_turns;
        let barrier = config.artifact_barrier.clone().unwrap_or_default();
        let primary = Self::with_config(
            Arc::clone(&self.model),
            self.tools.values().cloned().collect(),
            max_turns,
            barrier,
            config,
        )
        .run_with_history_events_impl(crate::runner::turn_loop::TurnLoopRunArgs {
            trace_id,
            system_prompt,
            user_prompt,
            existing_history: Some(history),
            session_id,
            on_event,
            cancellation,
            checkpoint,
            parent_context,
            parent_span_id,
        })
        .await?;
        let mut result = primary;
        result.prompt_tokens = result
            .prompt_tokens
            .saturating_add(speculative.agent_result.prompt_tokens);
        result.completion_tokens = result
            .completion_tokens
            .saturating_add(speculative.agent_result.completion_tokens);
        result.reasoning_tokens = result
            .reasoning_tokens
            .saturating_add(speculative.agent_result.reasoning_tokens);
        result.total_tokens = result
            .prompt_tokens
            .saturating_add(result.completion_tokens);
        result.total_cost_usd += speculative.agent_result.total_cost_usd;
        if !result.total_cost_usd.is_finite() {
            return Err(CoreRunnerError::ModelUsage(
                ModelUsageError::NonFiniteAggregateCost,
            ));
        }
        result.tool_calls_count = result
            .tool_calls_count
            .saturating_add(speculative.agent_result.tool_calls_count);
        result.cost_estimate_complete &= speculative.agent_result.cost_estimate_complete;
        let mut model_usages = speculative.agent_result.model_usages;
        model_usages.extend(result.model_usages);
        result.model_usages = model_usages;
        result.duration_ms = prefetch_started.elapsed().as_secs_f64() * 1000.0;
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
