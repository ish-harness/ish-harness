use super::*;
use crate::data_plane::{
    sanitize_literal_tool_arguments, sanitize_literal_tool_arguments_async,
    sanitize_resolved_secret_arguments, sanitize_resolved_secret_arguments_async,
};
use std::future::Future;
use tokio_util::sync::CancellationToken;

use crate::batch::{call_tool_parts_with_cancellation, ToolPartsCompletion};
use crate::compaction::CompactionError;
use crate::model_adapter::{classify_failure, reply_meta, FailureKind, ModelSummarizer};
use crate::replies::{ReplyDecision, ReplyFacts, ReplyState};
use crate::stuck::{Fingerprint, StuckGuard};
use crate::types::{StopReason, Warning};
use crate::window::ReplyLimitDecision;
use crate::window_runtime::WindowRuntime;

/// The tool call ids of a history: its assistant messages' calls and its tool results.
fn call_ids_in(history: &[ChatMessage]) -> std::collections::HashSet<String> {
    let mut ids = std::collections::HashSet::new();
    for message in history {
        ids.extend(
            message
                .tool_calls
                .iter()
                .flatten()
                .map(|call| call.id.clone()),
        );
        ids.extend(message.tool_call_id.clone());
    }
    ids
}

/// Give each call of one reply an id that is not empty, not in `used` and not shared with another
/// call of the reply: a new `call_` id (as the model layer makes them) where it is.
fn unique_call_ids<'a>(
    calls: impl Iterator<Item = &'a mut ToolCall>,
    used: &std::collections::HashSet<String>,
) {
    let mut seen = std::collections::HashSet::new();
    for call in calls {
        if call.id.is_empty() || used.contains(&call.id) || !seen.insert(call.id.clone()) {
            loop {
                let random = uuid::Uuid::new_v4().simple().to_string();
                let id = format!("call_{}", &random[..24]);
                if !used.contains(&id) && seen.insert(id.clone()) {
                    call.id = id;
                    break;
                }
            }
        }
    }
}

fn emit_usage(
    on_event: &mut Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    data: serde_json::Value,
) {
    if let Some(callback) = on_event.as_deref_mut() {
        callback(crate::types::StreamEvent {
            event_type: "usage".to_string(),
            data,
            ..Default::default()
        });
    }
}

fn emit_warning(
    on_event: &mut Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    warnings: &mut Vec<Warning>,
    warning: Warning,
) {
    if let Some(callback) = on_event.as_deref_mut() {
        callback(crate::types::StreamEvent {
            event_type: "warning".to_string(),
            data: serde_json::json!({"code": warning.code, "message": warning.message}),
            ..Default::default()
        });
    }
    warnings.push(warning);
}

/// Reports the warnings a tool call raised. `supervisor_fallback` states a fact about the whole
/// run, so it is reported once per run; every other code is reported per occurrence.
pub(crate) fn emit_tool_warnings(
    on_event: &mut Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    warnings: &mut Vec<Warning>,
    tool_warnings: Vec<ish_data_plane::tool_backend::ToolWarning>,
) {
    for tool_warning in tool_warnings {
        if tool_warning.code == "supervisor_fallback"
            && warnings.iter().any(|w| w.code == tool_warning.code)
        {
            continue;
        }
        emit_warning(
            on_event,
            warnings,
            Warning::new(tool_warning.code, tool_warning.message),
        );
    }
}

/// What a run has used so far: its own model calls, its compaction summary calls and
/// every nested run it started, at any depth.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct UsageTotals {
    pub(crate) prompt_tokens: u64,
    pub(crate) completion_tokens: u64,
    pub(crate) reasoning_tokens: u64,
    pub(crate) cost_usd: f64,
    /// False when some call had no known price, so `cost_usd` leaves it out.
    pub(crate) cost_estimate_complete: bool,
}

impl Default for UsageTotals {
    fn default() -> Self {
        Self {
            prompt_tokens: 0,
            completion_tokens: 0,
            reasoning_tokens: 0,
            cost_usd: 0.0,
            cost_estimate_complete: true,
        }
    }
}

impl UsageTotals {
    pub(crate) fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

tokio::task_local! {
    /// The totals of the run being executed, so a run it starts (a subagent) adds its usage to
    /// them as it is incurred.
    static RUN_USAGE: Arc<RunUsage>;
}

impl UsageTotals {
    fn add(&mut self, delta: &UsageTotals) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(delta.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(delta.completion_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(delta.reasoning_tokens);
        self.cost_usd += delta.cost_usd;
        self.cost_estimate_complete &= delta.cost_estimate_complete;
    }
}

/// The run's spending guardrails (`max_total_tokens`, `max_cost_usd` and what happens when one is
/// exceeded). They bound everything the run spends: its own calls, its compactions' summary calls
/// and every run it starts, which is checked against them as well as against its own.
#[derive(Clone, Debug, Default)]
pub(crate) struct BudgetLimits {
    pub(crate) max_total_tokens: Option<usize>,
    pub(crate) max_cost_usd: Option<f64>,
    pub(crate) on_exceeded: String,
}

impl BudgetLimits {
    fn of(config: &RunnerConfig) -> Self {
        Self {
            max_total_tokens: config.max_total_tokens,
            max_cost_usd: config.max_cost_usd,
            on_exceeded: config.on_budget_exceeded.clone(),
        }
    }
}

/// A guardrail of this run or of a run that encloses it that the spending so far exceeds.
#[derive(Clone, Debug)]
pub(crate) struct BudgetTrip {
    pub(crate) reason: String,
    /// The totals of the run whose guardrail it is.
    pub(crate) total_tokens: u64,
    pub(crate) total_cost_usd: f64,
    /// That run's `on_budget_exceeded`: the nested run stops the way that run would.
    pub(crate) on_exceeded: String,
}

struct UsageState {
    totals: UsageTotals,
    /// Set when the run has taken its final totals: what a run it started (a background job
    /// that outlives it) spends afterwards is no longer added here or above.
    closed: bool,
    /// The part of `totals` the enclosing run accepted.
    forwarded: UsageTotals,
    /// A nested run made a call that could not be priced while this run's cost guardrail was in
    /// force: this run fails with the same error at its next check.
    pricing_error: Option<ModelUsageError>,
}

/// The totals of one run, shared with the runs it starts. Every addition goes to this run and
/// then to the run that started it, so a nested run's usage reaches each enclosing run exactly
/// once, also when the nested run fails or is cancelled before it returns a result. Additions
/// stop at the first enclosing run that has already ended.
pub(crate) struct RunUsage {
    state: parking_lot::Mutex<UsageState>,
    parent: Option<Arc<RunUsage>>,
    limits: BudgetLimits,
}

impl RunUsage {
    fn new(parent: Option<Arc<RunUsage>>, limits: BudgetLimits) -> Arc<Self> {
        Arc::new(Self {
            state: parking_lot::Mutex::new(UsageState {
                totals: UsageTotals::default(),
                closed: false,
                forwarded: UsageTotals::default(),
                pricing_error: None,
            }),
            parent,
            limits,
        })
    }

    /// The totals of a run that starts now: a child of the run being executed on this task, if
    /// there is one, else of the open run `usage_scope` names (a run delegated from another task
    /// or entry point: a host subagent, a fleet job, a session turn).
    pub(crate) fn begin(limits: BudgetLimits, usage_scope: Option<&str>) -> Arc<Self> {
        let parent =
            current_run_usage().or_else(|| usage_scope.and_then(crate::usage_scopes::usage_scope));
        Self::new(parent, limits)
    }

    /// A scope with no guardrail of its own between a run started off the task (a background
    /// job) and `parent`, the run that launched it: it collects everything the job spends.
    pub(crate) fn detached_scope(parent: Option<Arc<RunUsage>>) -> Arc<Self> {
        Self::new(parent, BudgetLimits::default())
    }

    /// Everything added here, and the part of it that reached the enclosing run.
    pub(crate) fn totals_and_forwarded(&self) -> (UsageTotals, UsageTotals) {
        let state = self.state.lock();
        (state.totals, state.forwarded)
    }

    fn add(&self, delta: &UsageTotals) -> Result<(), ModelUsageError> {
        {
            let mut state = self.state.lock();
            if !(state.totals.cost_usd + delta.cost_usd).is_finite() {
                return Err(ModelUsageError::NonFiniteAggregateCost);
            }
            state.totals.add(delta);
        }
        self.forward(delta);
        Ok(())
    }

    /// An addition from a nested run; false when this run has ended and no longer takes it.
    fn add_nested(&self, delta: &UsageTotals) -> bool {
        {
            let mut state = self.state.lock();
            if state.closed {
                return false;
            }
            // The sum can only overflow after the nested run's own check passed; the error
            // belongs to this run's next own addition.
            state.totals.add(delta);
        }
        self.forward(delta);
        true
    }

    fn forward(&self, delta: &UsageTotals) {
        if let Some(parent) = &self.parent {
            if parent.add_nested(delta) {
                self.state.lock().forwarded.add(delta);
            }
        }
    }

    fn snapshot(&self) -> UsageTotals {
        self.state.lock().totals
    }

    /// Whether the run has taken its final totals.
    pub(crate) fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    /// The run's final totals. From here on nothing a nested run spends is added to them.
    pub(crate) fn close(&self) -> UsageTotals {
        let mut state = self.state.lock();
        state.closed = true;
        state.totals
    }

    /// Resume: the totals the checkpoint saved (nested runs included).
    fn restore(&self, totals: UsageTotals) {
        self.state.lock().totals = totals;
    }

    /// This run and the enclosing runs its additions still reach, innermost first.
    fn open_chain(&self) -> Vec<&RunUsage> {
        let mut chain = vec![self];
        let mut next = self.parent.as_deref();
        while let Some(run) = next {
            if run.state.lock().closed {
                break;
            }
            chain.push(run);
            next = run.parent.as_deref();
        }
        chain
    }

    /// Whether a cost guardrail is in force for this run: its own, or one of a run that
    /// encloses it. A call that cannot be priced is then an error, as it is in that run.
    fn cost_guardrail_in_force(&self) -> bool {
        self.open_chain()
            .iter()
            .any(|run| run.limits.max_cost_usd.is_some())
    }

    /// A call of this run failed `error` under a cost guardrail: each enclosing run whose
    /// guardrail it is fails with the same error at its next check.
    fn report_pricing_error(&self, error: &ModelUsageError) {
        for run in self.open_chain().into_iter().skip(1) {
            if run.limits.max_cost_usd.is_some() {
                run.state
                    .lock()
                    .pricing_error
                    .get_or_insert_with(|| error.clone());
            }
        }
    }

    /// The first guardrail exceeded: this run's own, then each enclosing run's, against that
    /// run's totals (which include this run's spending), so a nested run gets what is left of
    /// every budget above it.
    fn exceeded(&self) -> Option<BudgetTrip> {
        self.open_chain().into_iter().find_map(|run| {
            let totals = run.snapshot();
            let tokens = totals.total_tokens();
            run.limits
                .max_total_tokens
                .filter(|limit| tokens > *limit as u64)
                .map(|limit| format!("Token budget of {limit} exceeded"))
                .or_else(|| {
                    run.limits
                        .max_cost_usd
                        .filter(|limit| totals.cost_usd > *limit)
                        .map(|limit| format!("Cost budget of ${limit:.4} exceeded"))
                })
                .map(|reason| BudgetTrip {
                    reason,
                    total_tokens: tokens,
                    total_cost_usd: totals.cost_usd,
                    on_exceeded: run.limits.on_exceeded.clone(),
                })
        })
    }
}

/// Numbers the text and reasoning chunks of one run's event stream with the attempt of the model
/// call they belong to (from 1). The run's events carry a chunk as its bare text; the events come
/// in order, so the number follows from them: a call starts at attempt 1, `stream_retry
/// {attempt}` starts attempt `attempt` of the same call, and a call ends with its `usage` event
/// (a failed call that is compacted and asked again ends with the `compaction` event).
#[derive(Debug)]
pub(crate) struct ChunkAttempts {
    current: u64,
}

impl Default for ChunkAttempts {
    fn default() -> Self {
        Self { current: 1 }
    }
}

impl ChunkAttempts {
    /// `event` with a chunk's data as `{"text", "attempt"}`; any other event unchanged.
    pub(crate) fn number(
        &mut self,
        mut event: crate::types::StreamEvent,
    ) -> crate::types::StreamEvent {
        match event.event_type.as_str() {
            "token" | "reasoning" | "thought" | "thinking" => {
                // A chunk the loop numbered itself keeps its number.
                if let Some(attempt) = event.attempt {
                    self.current = u64::from(attempt).max(1);
                }
                if let serde_json::Value::String(text) = &event.data {
                    event.data = serde_json::json!({"text": text, "attempt": self.current});
                }
            }
            "stream_retry" => {
                if let Some(attempt) = event
                    .data
                    .get("attempt")
                    .and_then(serde_json::Value::as_u64)
                {
                    self.current = attempt.max(1);
                }
            }
            "usage" | "compaction" => self.current = 1,
            _ => {}
        }
        event
    }
}

/// The totals of the run being executed on this task, if any.
pub(crate) fn current_run_usage() -> Option<Arc<RunUsage>> {
    RUN_USAGE.try_with(Arc::clone).ok()
}

/// Run `future` as part of the run whose totals are `usage`: a run it starts adds to them.
pub(crate) async fn within_run_usage<F: Future>(usage: Arc<RunUsage>, future: F) -> F::Output {
    RUN_USAGE.scope(usage, future).await
}

/// The one place a run's usage is recorded. A model call of the run (the answer to a request or
/// a summary call of a compaction) goes in through [`UsageLedger::record`], which adds it to the
/// totals and to `model_usages` together; the totals also take what the run's nested runs used
/// ([`RunUsage`]) and a billed attempt that failed ([`UsageLedger::add_unlisted`]), which have
/// no entry of their own in `model_usages`.
pub(crate) struct UsageLedger {
    run: Arc<RunUsage>,
    model_usages: Vec<ModelUsage>,
}

impl UsageLedger {
    pub(crate) fn new(run: Arc<RunUsage>) -> Self {
        Self {
            run,
            model_usages: Vec::new(),
        }
    }

    pub(crate) fn totals(&self) -> UsageTotals {
        self.run.snapshot()
    }

    /// The totals of the run's result: from here on what a nested run still spends (a
    /// background job that outlives the run) is in that job's own usage only.
    pub(crate) fn final_totals(&self) -> UsageTotals {
        self.run.close()
    }

    /// The first spending guardrail exceeded, this run's or an enclosing run's.
    pub(crate) fn exceeded(&self) -> Option<BudgetTrip> {
        self.run.exceeded()
    }

    /// The pricing error a nested run's call left for this run's cost guardrail, once.
    pub(crate) fn take_pricing_error(&self) -> Option<ModelUsageError> {
        self.run.state.lock().pricing_error.take()
    }

    pub(crate) fn model_usages(&self) -> &[ModelUsage] {
        &self.model_usages
    }

    /// A priced model call of this run: its tokens and cost go to the totals and the call to
    /// `model_usages`, in one step. A call without a price (`estimated_cost_usd` is `None`)
    /// marks the cost incomplete.
    pub(crate) fn record(&mut self, usage: ModelUsage) -> Result<(), ModelUsageError> {
        self.run.add(&UsageTotals {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            cost_usd: usage.estimated_cost_usd.unwrap_or(0.0),
            cost_estimate_complete: usage.estimated_cost_usd.is_some(),
        })?;
        self.model_usages.push(usage);
        Ok(())
    }

    /// A billed attempt that failed: in the totals, not a call of `model_usages`.
    pub(crate) fn add_unlisted(
        &self,
        prompt_tokens: u64,
        completion_tokens: u64,
        reasoning_tokens: u64,
        cost: Option<f64>,
    ) {
        let _ = self.run.add(&UsageTotals {
            prompt_tokens,
            completion_tokens,
            reasoning_tokens,
            cost_usd: cost.unwrap_or(0.0),
            cost_estimate_complete: cost.is_some(),
        });
    }

    pub(crate) fn restore(&mut self, state: &crate::config::RunnerCheckpointStateV1) {
        self.run.restore(UsageTotals {
            prompt_tokens: state.prompt_tokens,
            completion_tokens: state.completion_tokens,
            reasoning_tokens: state.reasoning_tokens,
            cost_usd: state.total_cost_usd,
            cost_estimate_complete: state.cost_estimate_complete,
        });
        self.model_usages = state.model_usages.clone();
    }

    pub(crate) fn save_to(&self, state: &mut crate::config::RunnerCheckpointStateV1) {
        let totals = self.totals();
        state.prompt_tokens = totals.prompt_tokens;
        state.completion_tokens = totals.completion_tokens;
        state.reasoning_tokens = totals.reasoning_tokens;
        state.total_cost_usd = totals.cost_usd;
        state.cost_estimate_complete = totals.cost_estimate_complete;
        state.model_usages = self.model_usages.clone();
    }
}

pub(crate) struct TurnLoopRunArgs<'a> {
    pub trace_id: String,
    pub system_prompt: Option<String>,
    pub user_prompt: String,
    pub existing_history: Option<Vec<ChatMessage>>,
    pub session_id: Option<String>,
    pub on_event: Option<&'a mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    pub cancellation: Option<CancellationToken>,
    pub checkpoint: Option<RunnerCheckpointOptions>,
    pub parent_context: Option<crate::interceptors::TraceContext>,
    pub parent_span_id: Option<String>,
}

struct TurnLoopInnerArgs<'a> {
    pub trace_id: String,
    pub system_prompt: Option<String>,
    pub user_prompt: String,
    pub existing_history: Option<Vec<ChatMessage>>,
    pub on_event: Option<&'a mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
    pub cancellation: Option<CancellationToken>,
    pub checkpoint: Option<RunnerCheckpointRequest>,
    pub run_span_id: String,
    pub run_usage: Arc<RunUsage>,
}

#[inline]
fn is_blackboard_read_tool(name: &str) -> bool {
    name.eq_ignore_ascii_case("read_context")
        || name.eq_ignore_ascii_case("grep_context")
        || name.eq_ignore_ascii_case("read_context_slice")
}

async fn await_with_run_cancellation<F: Future>(
    future: F,
    cancellation: Option<&CancellationToken>,
) -> Result<F::Output, String> {
    if let Some(cancellation) = cancellation {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err("StreamCancelled: execution cancelled".into()),
            output = future => Ok(output),
        }
    } else {
        Ok(future.await)
    }
}

impl CoreRunner {
    pub(crate) async fn run_with_history_events_impl(
        &self,
        args: TurnLoopRunArgs<'_>,
    ) -> Result<AgentResult, CoreRunnerError> {
        let TurnLoopRunArgs {
            trace_id,
            system_prompt,
            user_prompt,
            mut existing_history,
            session_id,
            mut on_event,
            cancellation,
            checkpoint,
            parent_context,
            parent_span_id: inherited_parent_span_id,
        } = args;
        let trace_id = parent_context
            .as_ref()
            .map(|context| context.traceparent.trace_id.clone())
            .unwrap_or(trace_id);
        let run_span_id = format!("{:016x}", uuid::Uuid::new_v4().as_u128() as u64);
        let parent_span_id = parent_context
            .as_ref()
            .map(|context| context.traceparent.parent_id.clone())
            .or(inherited_parent_span_id);
        let logger = self.config.wal_logger.clone();
        let checkpoint_run_id = checkpoint.as_ref().map(|options| options.run_id.clone());
        if let Some(options) = checkpoint.as_ref() {
            if options.run_id.trim().is_empty() || options.execution_fingerprint.trim().is_empty() {
                return Err(CoreRunnerError::Checkpoint(
                    RunnerCheckpointError::InvalidOptions,
                ));
            }
            if logger.is_none() {
                return Err(CoreRunnerError::Checkpoint(
                    RunnerCheckpointError::MissingLogger,
                ));
            }
        }
        let checkpoint_request = checkpoint.map(|options| {
            let identity = checkpoint_identity(
                &options.execution_fingerprint,
                system_prompt.as_deref(),
                &user_prompt,
                existing_history.as_deref().unwrap_or_default(),
                &self.config,
                &self.tools,
            );
            RunnerCheckpointRequest {
                options,
                identity_sha256: identity,
            }
        });
        let session_enabled = logger.is_some() && session_id.is_some();
        let session_user_prompt = session_enabled.then(|| user_prompt.clone());
        // Keep the ordinary run path free of history duplication. The copy is
        // needed only to reconcile persisted session prefixes after success.
        let caller_history = if session_enabled {
            existing_history.as_deref().unwrap_or_default().to_vec()
        } else {
            Vec::new()
        };
        let mut persisted_session_history = Vec::new();
        if let (Some(logger), Some(session_id)) = (logger.as_ref(), session_id.as_deref()) {
            let logger = logger.clone();
            let session_id = session_id.to_string();
            let rows = run_sqlite_blocking("load session history", move || {
                logger
                    .get_session_messages(&session_id)
                    .map_err(|error| format!("SessionHistoryError: {error}"))
            })
            .await?;
            for (role, content, tool_calls_json, tool_call_id, name) in rows {
                let tool_calls = tool_calls_json
                    .map(|raw| serde_json::from_str(&raw))
                    .transpose()
                    .map_err(|error| {
                        format!("SessionHistoryError: invalid stored tool calls: {error}")
                    })?;
                persisted_session_history.push(ChatMessage {
                    role,
                    content: content
                        .map(|text| vec![crate::types::MessagePart::text(text)])
                        .unwrap_or_default(),
                    name,
                    tool_calls,
                    tool_call_id,
                });
            }
            if !persisted_session_history.is_empty() {
                let mut combined = persisted_session_history.clone();
                combined.extend(caller_history.clone());
                existing_history = Some(combined);
            }
        }
        let history_len = existing_history.as_ref().map_or(0, Vec::len);
        let inserts_system_message = system_prompt
            .as_deref()
            .is_some_and(|prompt| !prompt.is_empty())
            && existing_history
                .as_ref()
                .and_then(|history| history.first())
                .is_none_or(|message| message.role != "system");
        let initial_history_len = history_len + usize::from(inserts_system_message);
        let started_at = if logger.is_some() {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |duration| duration.as_secs_f64())
        } else {
            0.0
        };
        if let Some(logger) = logger.as_ref() {
            // Trace telemetry is best-effort. It must not change whether the
            // model/tool execution itself succeeds.
            let logger = logger.clone();
            let trace_id = trace_id.clone();
            let agent_name = self.config.agent_name.clone();
            let user_prompt = user_prompt.clone();
            let _ = run_sqlite_blocking("start trace", move || {
                logger
                    .start_trace(&trace_id, &agent_name, &user_prompt, started_at)
                    .map_err(|error| error.to_string())
            })
            .await;
        }

        let streaming_enabled = on_event.is_some();
        let mut event_sequence = 0u64;
        let mut enrich_event = |mut event: crate::types::StreamEvent| {
            event_sequence = event_sequence.saturating_add(1);
            event.sequence = Some(event_sequence);
            event.trace_id = Some(trace_id.clone());
            event.session_id = session_id.clone();
            event.event_id = Some(format!("{}:{:016x}", trace_id, event_sequence));
            event.tool_call_id = event
                .data
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if let Some(callback) = on_event.as_deref_mut() {
                callback(event);
            }
        };
        let event_callback = if streaming_enabled {
            Some(&mut enrich_event as &mut (dyn FnMut(crate::types::StreamEvent) + Send))
        } else {
            None
        };
        // A run started by a tool of this one (a subagent) finds these totals and adds to them.
        let run_usage = RunUsage::begin(
            BudgetLimits::of(&self.config),
            self.config.usage_scope.as_deref(),
        );
        let result = RUN_USAGE
            .scope(
                run_usage.clone(),
                self.run_with_history_events_inner(TurnLoopInnerArgs {
                    trace_id: trace_id.clone(),
                    system_prompt,
                    user_prompt,
                    existing_history,
                    on_event: event_callback,
                    cancellation,
                    checkpoint: checkpoint_request,
                    run_span_id: run_span_id.clone(),
                    run_usage: run_usage.clone(),
                }),
            )
            .await;
        // The run has ended, also when it failed: a background job it launched now adds to its
        // own usage only.
        run_usage.close();

        let finished_at = if logger.is_some() {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(started_at, |duration| duration.as_secs_f64())
        } else {
            started_at
        };
        if let Some(logger) = logger.as_ref() {
            let status = match result.as_ref() {
                Ok(_) => "completed",
                Err(_) => "failed",
            };
            let run_output =
                serde_json::json!({"status": status, "agent_name": self.config.agent_name});
            let logger = logger.clone();
            let trace_id = trace_id.clone();
            let agent_name = self.config.agent_name.clone();
            let run_span_id = run_span_id.clone();
            let parent_span_id = parent_span_id.clone();
            let run_output = run_output.to_string();
            let result = result.as_ref().ok().cloned();
            let _ = run_sqlite_blocking("persist run telemetry", move || {
                let _ = logger.log_span_with_parent(
                    &run_span_id,
                    &trace_id,
                    &agent_name,
                    "agent_run",
                    parent_span_id.as_deref(),
                    Some(&run_output),
                    (finished_at - started_at).max(0.0) * 1000.0,
                );
                if let Some(agent_result) = result.as_ref() {
                    persist_run_spans(&logger, agent_result, initial_history_len, &run_span_id);
                }
                let _ = logger.finish_trace(&trace_id, finished_at, status);
                Ok(())
            })
            .await;
        }
        if let (Some(run_id), Some(logger), Ok(agent_result)) = (
            checkpoint_run_id.as_deref(),
            logger.as_ref(),
            result.as_ref(),
        ) {
            let checkpoint_logger = logger.clone();
            let checkpoint_run_id = run_id.to_string();
            let record = run_sqlite_blocking("load runner checkpoint", move || {
                checkpoint_logger
                    .get_runner_checkpoint(&checkpoint_run_id)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|err| CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(err)))?
            .ok_or_else(|| {
                CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(
                    "RunnerCheckpointError: checkpoint disappeared before completion".to_string(),
                ))
            })?;
            if record.status == crate::persistence::RunnerCheckpointStatus::Completed {
                // A resumed completed result is returned without replaying session writes.
            } else if record.status != crate::persistence::RunnerCheckpointStatus::Ready {
                return Err(CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(
                    "RunnerCheckpointError: cannot complete a checkpoint that is not at a ready boundary".into(),
                )));
            } else {
                let pending_messages = if session_id.as_deref().is_some_and(|id| !id.is_empty()) {
                    messages_after_persisted_session_prefix(
                        &agent_result.history,
                        &persisted_session_history,
                        &caller_history,
                        session_user_prompt.as_deref().unwrap_or_default(),
                    )
                    .into_iter()
                    .map(|message| {
                        Ok(crate::persistence::RunnerSessionMessage {
                            content: Some(message.text()).filter(|text| !text.is_empty()),
                            role: message.role.clone(),
                            tool_calls_json: message
                                .tool_calls
                                .as_ref()
                                .map(serde_json::to_string)
                                .transpose()
                                .map_err(|error| format!("SessionPersistenceError: {error}"))?,
                            tool_call_id: message.tool_call_id,
                            name: message.name,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()
                    .map_err(CoreRunnerError::SessionHistory)?
                } else {
                    Vec::new()
                };
                let logger = logger.clone();
                let run_id = run_id.to_string();
                let session_id = session_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                run_sqlite_blocking("complete runner checkpoint", move || {
                    logger
                        .complete_runner_checkpoint(
                            &run_id,
                            record.revision,
                            finished_at,
                            session_id.as_deref(),
                            &pending_messages,
                        )
                        .map_err(|error| error.to_string())
                })
                .await
                .map_err(|err| {
                    CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(err))
                })?;
            }
        }
        if let (Some(logger), Some(session_id), Ok(agent_result)) =
            (logger.as_ref(), session_id.as_deref(), result.as_ref())
        {
            if checkpoint_run_id.is_some() {
                return result;
            }
            let new_messages = messages_after_persisted_session_prefix(
                &agent_result.history,
                &persisted_session_history,
                &caller_history,
                session_user_prompt.as_deref().unwrap_or_default(),
            );
            let mut created_at = finished_at;
            for message in new_messages {
                let message_text = message.text();
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(created_at, |duration| duration.as_secs_f64());
                created_at = now.max(created_at + 0.000_001);
                let tool_calls_json = message
                    .tool_calls
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|error| format!("SessionPersistenceError: {error}"))
                    .map_err(CoreRunnerError::SessionHistory)?;
                let logger = logger.clone();
                let session_id = session_id.to_string();
                run_sqlite_blocking("save session message", move || {
                    logger
                        .save_session_message(
                            &session_id,
                            &message.role,
                            Some(message_text.as_str()).filter(|text| !text.is_empty()),
                            tool_calls_json.as_deref(),
                            message.tool_call_id.as_deref(),
                            message.name.as_deref(),
                            created_at,
                        )
                        .map_err(|error| format!("SessionPersistenceError: {error}"))
                })
                .await
                .map_err(CoreRunnerError::SessionHistory)?;
            }
        }
        result
    }

    async fn run_with_history_events_inner(
        &self,
        args: TurnLoopInnerArgs<'_>,
    ) -> Result<AgentResult, CoreRunnerError> {
        let TurnLoopInnerArgs {
            mut trace_id,
            system_prompt,
            user_prompt,
            existing_history,
            mut on_event,
            cancellation,
            checkpoint,
            run_span_id,
            run_usage,
        } = args;
        let start = Instant::now();
        self.validate_run_configuration()?;
        self.config
            .guardrails
            .check_typed("input", &user_prompt)
            .map_err(CoreRunnerError::GuardrailViolation)?;
        // Mutable register state belongs to one run. CoreRunner instances are
        // cached and can serve concurrent runs, including the same worker ID.
        let mut source_data = self.config.initial_source_data.clone();
        let inherited_source_data = self.config.inherited_source_data.clone();
        let mut history: Vec<ChatMessage> = Vec::new();
        if let Some(eh) = existing_history {
            history.extend(eh);
        }
        if let Some(sp) = system_prompt {
            if !sp.is_empty() && (history.is_empty() || history[0].role != "system") {
                history.insert(0, ChatMessage::system(sp));
            }
        }
        if !user_prompt.is_empty() {
            history.push(ChatMessage::user(user_prompt));
        }

        let mut total_tool_calls = 0;
        let mut ledger = UsageLedger::new(run_usage);
        let mut final_content = String::new();
        let mut call_sig_history: Vec<(String, String)> = Vec::new();
        let mut barrier_retries = 0;
        let mut budget_exit = false;
        let mut structured_output_retries = 0usize;
        let mut next_turn = 0usize;
        let mut accumulated_duration_ms = 0.0;
        let mut checkpoint_runtime = if let Some(request) = checkpoint {
            let logger = self
                .config
                .wal_logger
                .clone()
                .expect("validated checkpoint logger");
            let checkpoint_run_id = request.options.run_id.clone();
            let checkpoint_logger = logger.clone();
            let prior = run_sqlite_blocking("load runner checkpoint", move || {
                checkpoint_logger
                    .get_runner_checkpoint(&checkpoint_run_id)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|err| CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(err)))?;
            let (mut record, mut state) = if request.options.resume {
                let record = prior.ok_or_else(|| {
                    CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(format!(
                        "RunnerCheckpointError: run '{}' has no checkpoint to resume",
                        request.options.run_id
                    )))
                })?;
                if record.status != crate::persistence::RunnerCheckpointStatus::Ready
                    && record.status != crate::persistence::RunnerCheckpointStatus::Completed
                {
                    return Err(CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(format!("RunnerCheckpointError: run '{}' is {:?}; in-flight external actions require explicit reconciliation", request.options.run_id, record.status))));
                }
                let state: RunnerCheckpointStateV1 = serde_json::from_str(&record.state_json)
                    .map_err(|e| {
                        CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(format!(
                            "RunnerCheckpointError: invalid state: {e}"
                        )))
                    })?;
                if state.version != 1
                    || state.identity_sha256 != request.identity_sha256
                    || state.sequence != record.sequence
                {
                    return Err(CoreRunnerError::Checkpoint(RunnerCheckpointError::Execution(
                        "RunnerCheckpointError: checkpoint identity does not match this invocation"
                            .into(),
                    )));
                }
                (Some(record), state)
            } else {
                if prior.is_some() {
                    return Err(CoreRunnerError::Checkpoint(
                        RunnerCheckpointError::Execution(format!(
                            "RunnerCheckpointError: run '{}' already has a checkpoint",
                            request.options.run_id
                        )),
                    ));
                }
                (
                    None,
                    RunnerCheckpointStateV1 {
                        version: 1,
                        sequence: 0,
                        identity_sha256: request.identity_sha256.clone(),
                        trace_id: trace_id.clone(),
                        history: history.clone(),
                        source_data: source_data.clone(),
                        next_turn: 0,
                        total_tool_calls: 0,
                        prompt_tokens: 0,
                        completion_tokens: 0,
                        reasoning_tokens: 0,
                        model_usages: Vec::new(),
                        total_cost_usd: 0.0,
                        cost_estimate_complete: true,
                        final_content: String::new(),
                        call_sig_history: Vec::new(),
                        barrier_retries: 0,
                        budget_exit: false,
                        structured_output_retries: 0,
                        accumulated_duration_ms: 0.0,
                        completed_result: None,
                    },
                )
            };
            if request.options.resume {
                trace_id = state.trace_id.clone();
            }
            if !request.options.resume {
                let mut runtime = RunnerCheckpointRuntime {
                    logger: logger.clone(),
                    run_id: request.options.run_id.clone(),
                    record: record.take(),
                    state: state.clone(),
                };
                runtime
                    .save(crate::persistence::RunnerCheckpointStatus::Ready)
                    .await?;
                record = runtime.record;
                state = runtime.state;
            }
            if request.options.resume {
                history = state.history.clone();
                source_data = state.source_data.clone();
                next_turn = state.next_turn;
                total_tool_calls = state.total_tool_calls;
                ledger.restore(&state);
                final_content = state.final_content.clone();
                call_sig_history = state.call_sig_history.clone();
                barrier_retries = state.barrier_retries;
                budget_exit = state.budget_exit;
                structured_output_retries = state.structured_output_retries;
                accumulated_duration_ms = state.accumulated_duration_ms;
                if let Some(result) = state.completed_result.clone() {
                    if let Some(callback) = on_event.as_deref_mut() {
                        callback(crate::types::StreamEvent {
                            event_type: "done".to_string(),
                            data: serde_json::to_value(&result)
                                .unwrap_or_else(|_| serde_json::json!({"content": result.content})),
                            ..Default::default()
                        });
                    }
                    return Ok(result);
                }
                if next_turn > self.config.max_turns {
                    return Err(CoreRunnerError::Checkpoint(
                        RunnerCheckpointError::Execution(
                            "RunnerCheckpointError: checkpoint turn exceeds configured max_turns"
                                .into(),
                        ),
                    ));
                }
            }
            Some(RunnerCheckpointRuntime {
                logger,
                run_id: request.options.run_id,
                record,
                state,
            })
        } else {
            None
        };

        // Every tool call id the run's history holds: a reply's call reusing one gets a new id.
        let mut used_call_ids = call_ids_in(&history);
        let mut context_has_keys = source_data.keys().any(|key| !is_context_archive_key(key))
            || history.iter().any(|msg| {
                msg.name.as_deref().is_some_and(|n| {
                    n.eq_ignore_ascii_case("write_context") || n.eq_ignore_ascii_case("blackboard")
                }) || msg.tool_calls.iter().flatten().any(|tc| {
                    tc.name.eq_ignore_ascii_case("write_context")
                        || tc.name.eq_ignore_ascii_case("blackboard")
                })
            });

        let (resolved_window, resolved_reply_limit, resolved_model_limits) =
            crate::model_adapter::resolve_limits(&self.config, &self.model.resolved_limits());
        let mut window = WindowRuntime::with_limits(
            &self.config,
            resolved_window,
            resolved_reply_limit.map(u64::from),
            resolved_model_limits,
        );
        let mut warnings: Vec<Warning> = Vec::new();
        let mut stuck_guard = StuckGuard::with_threshold(self.config.circuit_breaker_threshold);
        let mut reply_state = ReplyState::new();
        let mut finish_gate_used = false;
        let mut stop_reason = StopReason::MaxTurns;
        let summarizer = ModelSummarizer {
            model: self.model.clone(),
        };
        let mut started_window = false;
        let mut tools_bytes = 0_i64;
        let user_prompt_for_task = history
            .iter()
            .rposition(|m| m.role == "user")
            .map(|i| history[i].text())
            .unwrap_or_default();
        // A run that stops before its last turn (a cancel, a reply over the length limit) ends
        // like any other: its result is the checkpoint's completed result, so a resume returns
        // it and runs nothing again.
        macro_rules! stop_result {
            ($reason:expr) => {{
                let duration_ms = accumulated_duration_ms + start.elapsed().as_secs_f64() * 1000.0;
                let usage = ledger.final_totals();
                let result = AgentResult {
                    trace_id: trace_id.clone(),
                    content: final_content.clone(),
                    history: history.clone(),
                    tool_calls_count: total_tool_calls,
                    duration_ms,
                    total_tokens: usage.total_tokens(),
                    prompt_tokens: usage.prompt_tokens,
                    completion_tokens: usage.completion_tokens,
                    reasoning_tokens: usage.reasoning_tokens,
                    total_cost_usd: usage.cost_usd,
                    cost_is_estimate: true,
                    cost_estimate_complete: usage.cost_estimate_complete,
                    data: None,
                    model_usages: ledger.model_usages().to_vec(),
                    verification: verification_report(&self.config, &final_content, budget_exit),
                    stop_reason: $reason,
                    warnings: warnings.clone(),
                };
                if let Some(runtime) = checkpoint_runtime.as_mut() {
                    runtime.state.history = result.history.clone();
                    runtime.state.source_data = source_data.clone();
                    runtime.state.total_tool_calls = total_tool_calls;
                    ledger.save_to(&mut runtime.state);
                    runtime.state.final_content = result.content.clone();
                    runtime.state.call_sig_history = call_sig_history.clone();
                    runtime.state.barrier_retries = barrier_retries;
                    runtime.state.budget_exit = budget_exit;
                    runtime.state.structured_output_retries = structured_output_retries;
                    runtime.state.accumulated_duration_ms = duration_ms;
                    runtime.state.completed_result = Some(result.clone());
                    runtime
                        .save(crate::persistence::RunnerCheckpointStatus::Ready)
                        .await?;
                }
                if let Some(callback) = on_event.as_deref_mut() {
                    callback(crate::types::StreamEvent {
                        event_type: "done".to_string(),
                        data: serde_json::to_value(&result)
                            .unwrap_or_else(|_| serde_json::json!({"content": result.content})),
                        ..Default::default()
                    });
                }
                return Ok(result);
            }};
        }
        macro_rules! cancelled_result {
            () => {
                stop_result!(StopReason::Cancelled)
            };
        }
        macro_rules! or_cancel {
            ($expr:expr) => {
                match $expr {
                    Ok(value) => value,
                    Err(error) if error.starts_with("StreamCancelled:") => {
                        cancelled_result!();
                    }
                    Err(error) => return Err(CoreRunnerError::Other(error)),
                }
            };
        }
        // The spending guardrails and a pricing error a nested run left, checked after every step
        // that records usage outside a reply of the loop (a compaction's summary calls, the
        // tools of a turn: subagents and background jobs): `raise` ends the run with the error,
        // `summarize_and_exit` ends it with the budget message and no further model call. A
        // reply's own usage is checked where the reply is handled.
        macro_rules! budget_check {
            ($turns:lifetime) => {
                if let Some(error) = ledger.take_pricing_error() {
                    return Err(CoreRunnerError::ModelUsage(error));
                }
                if let Some(trip) = ledger.exceeded() {
                    if trip.on_exceeded == "raise" {
                        return Err(CoreRunnerError::BudgetExceeded(BudgetExceededDetails {
                            reason: trip.reason,
                            total_tokens: trip.total_tokens,
                            total_cost_usd: trip.total_cost_usd,
                        }));
                    }
                    if trip.on_exceeded == "summarize_and_exit" && !budget_exit {
                        budget_exit = true;
                        final_content = format!("Budget limit reached. {}.", trip.reason);
                        history.push(ChatMessage::assistant(final_content.clone()));
                        stop_reason = StopReason::EndTurn;
                        break $turns;
                    }
                }
            };
        }
        'turns: for turn in next_turn..self.config.max_turns {
            if cancellation
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                cancelled_result!();
            }
            // What the last turn's tools spent (a subagent, a background job) counts against the
            // guardrails before the next request: the run stops as it would after its own reply.
            budget_check!('turns);
            if !started_window {
                started_window = true;
                window.set_tools_bytes(tools_bytes);
                for warning in window.start(&history, &user_prompt_for_task) {
                    emit_warning(&mut on_event, &mut warnings, warning);
                }
            }
            // Compaction on the window trigger (A.8): the history is replaced
            // by one new prefix; nothing is pruned between compactions.
            if window.due(&history) {
                let Some((new_history, archive)) = self
                    .compact_history(
                        &mut window,
                        &history,
                        &summarizer,
                        None,
                        false,
                        &mut ledger,
                        &mut on_event,
                        &mut warnings,
                        cancellation.as_ref(),
                    )
                    .await?
                else {
                    cancelled_result!();
                };
                history = new_history;
                if let Some((key, serialized)) = archive {
                    source_data.insert(key, serialized);
                }
                // The summary calls count before the next request.
                budget_check!('turns);
            }
            if let Some(runtime) = checkpoint_runtime.as_mut() {
                runtime.state.history = history.clone();
                runtime.state.source_data = source_data.clone();
                runtime.state.next_turn = turn;
                runtime.state.total_tool_calls = total_tool_calls;
                ledger.save_to(&mut runtime.state);
                runtime.state.call_sig_history = call_sig_history.clone();
                runtime.state.barrier_retries = barrier_retries;
                runtime.state.budget_exit = budget_exit;
                runtime.state.structured_output_retries = structured_output_retries;
                runtime.state.accumulated_duration_ms =
                    accumulated_duration_ms + start.elapsed().as_secs_f64() * 1000.0;
                runtime
                    .save(crate::persistence::RunnerCheckpointStatus::ModelInFlight)
                    .await?;
            }

            let suppress_blackboard_reads = !context_has_keys;
            let mut tool_schemas: Vec<serde_json::Value> = self
                .tools
                .values()
                .filter(|tool| tool.exposed_to_model() && tool.available_to_model())
                .filter(|tool| !(suppress_blackboard_reads && is_blackboard_read_tool(tool.name())))
                .filter_map(|tool| tool.openai_schema_json())
                .collect();
            let archive_reader_available =
                source_data.keys().any(|key| is_context_archive_key(key))
                    && !self
                        .tools
                        .keys()
                        .any(|name| name.eq_ignore_ascii_case(CONTEXT_ARCHIVE_TOOL_NAME));
            if archive_reader_available {
                tool_schemas.push(context_archive_tool_schema());
            }
            tool_schemas.sort_by(|a, b| {
                a.pointer("/function/name")
                    .and_then(serde_json::Value::as_str)
                    .cmp(
                        &b.pointer("/function/name")
                            .and_then(serde_json::Value::as_str),
                    )
            });
            tools_bytes = serde_json::to_string(&tool_schemas).map_or(0, |s| s.len() as i64);
            window.set_tools_bytes(tools_bytes);
            let mut model_lifecycle = self.config.lifecycle_observer.as_ref().map(|_| {
                let mut context = crate::interceptors::LifecycleContext::new(
                    trace_id.clone(),
                    crate::interceptors::LifecycleEntity::Model,
                    "model",
                    serde_json::to_value(&history).ok(),
                );
                context.parent_span_id = Some(run_span_id.clone());
                context
            });
            if let (Some(observer), Some(context)) = (
                self.config.lifecycle_observer.as_ref(),
                model_lifecycle.as_mut(),
            ) {
                observer
                    .dispatch(
                        crate::interceptors::LifecycleEvent::BeforeModel,
                        context,
                        None,
                    )
                    .await
                    .map_err(CoreRunnerError::Other)?;
                if let Some(messages) = context.input_payload.as_ref().and_then(|value| {
                    serde_json::from_value::<Vec<ChatMessage>>(value.clone()).ok()
                }) {
                    history = messages;
                }
            }
            let buffer_guarded_tokens = !self.config.guardrails.output.is_empty();
            let mut guarded_tokens: Vec<(u32, String)> = Vec::new();
            // The last allowed turn tells the model to stop using tools and
            // summarise its work (A.11); no tool is run from its reply.
            let final_turn = self.config.max_turns != usize::MAX
                && self.config.max_turns >= 2
                && turn + 1 == self.config.max_turns;
            let mut overflow_recoveries = 0usize;
            let mut guard_iterations = 0usize;
            let model_result = loop {
                guard_iterations += 1;
                if guard_iterations > 64 {
                    return Err(CoreRunnerError::ContextOverflow(
                        "the request still does not fit the context window after compaction".into(),
                    ));
                }
                // A.4: the reply limit of this request, from the window and the
                // current count. When the room is too small, compact first.
                if self.config.compaction {
                    match window.reply_limit(&history) {
                        ReplyLimitDecision::CompactFirst => {
                            if !window.has_compactable(&history) {
                                return Err(CoreRunnerError::ContextOverflow(
                                    "the system prompt, tools and task leave no room for a reply and there is nothing to compact"
                                        .into(),
                                ));
                            }
                            let Some((new_history, archive)) = self
                                .compact_history(
                                    &mut window,
                                    &history,
                                    &summarizer,
                                    None,
                                    false,
                                    &mut ledger,
                                    &mut on_event,
                                    &mut warnings,
                                    cancellation.as_ref(),
                                )
                                .await?
                            else {
                                cancelled_result!();
                            };
                            history = new_history;
                            if let Some((key, serialized)) = archive {
                                source_data.insert(key, serialized);
                            }
                            // The summary calls count before the next request.
                            budget_check!('turns);
                            continue;
                        }
                        ReplyLimitDecision::DropRecentTurns => {
                            if !window.drop_oldest_kept_turn(&mut history) {
                                return Err(CoreRunnerError::ContextOverflow(
                                    "no room is left for a reply after compaction, even with no recent turns kept"
                                        .into(),
                                ));
                            }
                            continue;
                        }
                        ReplyLimitDecision::Send(_limit) => {}
                    }
                }
                guarded_tokens.clear();
                let request_history: std::borrow::Cow<'_, [ChatMessage]> = if final_turn {
                    let mut copy = history.clone();
                    match copy.last_mut() {
                        Some(last) if last.role == "tool" => {
                            last.content.push(crate::types::MessagePart::text(format!(
                                "\n\n{}",
                                crate::replies::TURN_CAP_PROMPT
                            )));
                        }
                        _ => copy.push(ChatMessage::user(crate::replies::TURN_CAP_PROMPT)),
                    }
                    std::borrow::Cow::Owned(copy)
                } else {
                    std::borrow::Cow::Borrowed(history.as_slice())
                };
                let options = crate::model_adapter::turn_options(&window.request_values(&history));
                let result = {
                    let lifecycle_observer = self.config.lifecycle_observer.clone();
                    let lifecycle_context = model_lifecycle.clone();
                    let mut callback = on_event.as_deref_mut();
                    let mut handle = |event: crate::models::ModelEvent| match event {
                        crate::models::ModelEvent::Text { attempt, text } => {
                            if let (true, Some(observer), Some(context)) = (
                                callback.is_some(),
                                lifecycle_observer.as_ref(),
                                lifecycle_context.as_ref(),
                            ) {
                                // Chunks are best-effort notifications. A host observer
                                // must not be able to suppress model output or fail a run.
                                let _ = observer.dispatch_chunk(context, &text);
                            }
                            // Chunks carry the attempt of their model call, from 1.
                            let attempt = attempt.saturating_add(1);
                            if buffer_guarded_tokens {
                                guarded_tokens.push((attempt, text));
                            } else if let Some(callback) = callback.as_deref_mut() {
                                callback(crate::types::StreamEvent {
                                    event_type: "token".to_string(),
                                    data: serde_json::json!(text),
                                    attempt: Some(attempt),
                                    ..Default::default()
                                });
                            }
                        }
                        crate::models::ModelEvent::Reasoning { attempt, text } => {
                            if let Some(callback) = callback.as_deref_mut() {
                                callback(crate::types::StreamEvent {
                                    event_type: "reasoning".to_string(),
                                    data: serde_json::json!(text),
                                    attempt: Some(attempt.saturating_add(1)),
                                    ..Default::default()
                                });
                            }
                        }
                        crate::models::ModelEvent::Retry {
                            attempt,
                            reason,
                            status,
                            delay_ms,
                        } => {
                            // The failed attempt's text is not the reply.
                            guarded_tokens.clear();
                            if let Some(callback) = callback.as_deref_mut() {
                                callback(crate::types::StreamEvent {
                                    event_type: "stream_retry".to_string(),
                                    // Attempts are numbered from 1 in events, as chunks are.
                                    data: serde_json::json!({
                                        "attempt": attempt.saturating_add(1),
                                        "reason": reason,
                                        "status": status,
                                        "delay_ms": delay_ms,
                                    }),
                                    ..Default::default()
                                });
                            }
                        }
                        // Provider warnings are also in the reply; they are
                        // recorded once, from there.
                        crate::models::ModelEvent::Warning(_) => {}
                    };
                    let model_future = self.model.call(
                        &request_history,
                        &tool_schemas,
                        self.config.structured_output_schema.as_ref(),
                        &options,
                        &mut handle,
                    );
                    if let Some(cancellation) = cancellation.as_ref() {
                        tokio::select! {
                            biased;
                            _ = cancellation.cancelled() => None,
                            response = model_future => Some(response),
                        }
                    } else {
                        Some(model_future.await)
                    }
                };
                drop(request_history);
                let Some(result) = result else {
                    cancelled_result!();
                };
                // A call that failed after billed attempts (retries, broken streams) was billed
                // for them: they count, whatever happens next (a compaction and a new request,
                // a stop, an error).
                if let Err(error) = &result {
                    for attempt in error.failed_attempts() {
                        self.record_failed_attempt(&ledger, attempt, false, None)?;
                    }
                    // They count before the request is sent again.
                    budget_check!('turns);
                }
                // Recovery (A.4, A.8). A context overflow: compact and retry once;
                // if the request still overflows, a deterministic compaction and one
                // more retry; a further overflow ends the run. A room too small for a
                // reply: compact first (after a compaction, drop recent turns).
                if let Err(error) = &result {
                    let kind = classify_failure(error);
                    if self.config.compaction
                        && window.layout.is_some()
                        && kind == FailureKind::RoomTooSmall
                    {
                        if window.request_kind() == crate::window::RequestKind::AfterCompaction {
                            if !window.drop_oldest_kept_turn(&mut history) {
                                return Err(CoreRunnerError::ContextOverflow(
                                    "no room is left for a reply after compaction, even with no recent turns kept"
                                        .into(),
                                ));
                            }
                        } else {
                            if !window.has_compactable(&history) {
                                return Err(CoreRunnerError::ContextOverflow(format!(
                                    "the system prompt, tools and task leave no room for a reply and there is nothing to compact: {error}"
                                )));
                            }
                            let Some((new_history, archive)) = self
                                .compact_history(
                                    &mut window,
                                    &history,
                                    &summarizer,
                                    None,
                                    false,
                                    &mut ledger,
                                    &mut on_event,
                                    &mut warnings,
                                    cancellation.as_ref(),
                                )
                                .await?
                            else {
                                cancelled_result!();
                            };
                            history = new_history;
                            if let Some((key, serialized)) = archive {
                                source_data.insert(key, serialized);
                            }
                            // The summary calls count before the next request.
                            budget_check!('turns);
                        }
                        continue;
                    }
                    if self.config.compaction
                        && window.layout.is_some()
                        && kind == FailureKind::ContextOverflow
                    {
                        if overflow_recoveries >= 2 {
                            return Err(CoreRunnerError::ContextOverflow(format!(
                                "the request does not fit the context window after compaction: {error}"
                            )));
                        }
                        // The first request holds only the mandatory part: a summary of it
                        // would remove nothing, so the run ends here, with no summary call.
                        if !window.has_compactable(&history) {
                            return Err(CoreRunnerError::ContextOverflow(format!(
                                "the system prompt, tools and task do not fit the context window and there is nothing to compact: {error}"
                            )));
                        }
                        let failed_count = window.count(&history).tokens;
                        let Some((new_history, archive)) = self
                            .compact_history(
                                &mut window,
                                &history,
                                &summarizer,
                                Some(failed_count),
                                overflow_recoveries == 1,
                                &mut ledger,
                                &mut on_event,
                                &mut warnings,
                                cancellation.as_ref(),
                            )
                            .await?
                        else {
                            cancelled_result!();
                        };
                        history = new_history;
                        if let Some((key, serialized)) = archive {
                            source_data.insert(key, serialized);
                        }
                        // The summary calls count before the next request.
                        budget_check!('turns);
                        overflow_recoveries += 1;
                        continue;
                    }
                    if kind == FailureKind::ContextOverflow || kind == FailureKind::RoomTooSmall {
                        return Err(CoreRunnerError::ContextOverflow(error.to_string()));
                    }
                }
                break result;
            };
            let reply = match model_result {
                Ok(reply) => reply,
                Err(error) => {
                    if let (Some(observer), Some(context)) = (
                        self.config.lifecycle_observer.as_ref(),
                        model_lifecycle.as_mut(),
                    ) {
                        context.complete(None, Some(&error.to_string()));
                        let _ = observer
                            .dispatch(
                                crate::interceptors::LifecycleEvent::ModelError,
                                context,
                                None,
                            )
                            .await;
                    }
                    if classify_failure(&error) == FailureKind::LengthError {
                        stop_result!(StopReason::LengthError);
                    }
                    return Err(CoreRunnerError::ModelFailure(error));
                }
            };
            let reasoning_parts = crate::model_adapter::reasoning_parts(&reply);
            let reply_meta = reply_meta(&reply);
            let text_call_error = reply.text_call_error.clone();
            let mut malformed_calls: Vec<ToolCall> = reply
                .malformed_tool_calls
                .iter()
                .map(crate::model_adapter::malformed_as_call)
                .collect();
            // Failed attempts of the call were billed too: their tokens are
            // part of the run's totals.
            for attempt in &reply.failed_attempts {
                self.record_failed_attempt(
                    &ledger,
                    attempt,
                    reply.response.estimated_cost_usd.is_some(),
                    reply.response.model.as_deref(),
                )?;
            }
            for warning in &reply.warnings {
                emit_warning(
                    &mut on_event,
                    &mut warnings,
                    Warning::new(warning.code.clone(), warning.message.clone()),
                );
            }
            let mut resp = reply.response;
            // A call id is unique within the run before anything sees the reply: some servers
            // send the same id on every turn ("call_0"), and the loop, the approval pause and the
            // session key calls on it. The new id is used for the call and its result alike, so
            // the provider gets a matching pair back.
            unique_call_ids(
                resp.tool_calls.iter_mut().chain(malformed_calls.iter_mut()),
                &used_call_ids,
            );
            if let (Some(observer), Some(context)) = (
                self.config.lifecycle_observer.as_ref(),
                model_lifecycle.as_mut(),
            ) {
                context.complete(serde_json::to_value(&resp).ok(), None);
                observer
                    .dispatch(
                        crate::interceptors::LifecycleEvent::AfterModel,
                        context,
                        None,
                    )
                    .await
                    .map_err(CoreRunnerError::Other)?;
                if let Some(output) = context.output_payload.clone() {
                    let replacement: crate::types::ModelResponse = serde_json::from_value(output)
                        .map_err(|error| {
                        CoreRunnerError::Other(format!(
                            "lifecycle after_model output_payload is not a ModelResponse: {error}"
                        ))
                    })?;
                    // Lifecycle hooks may alter the assistant answer and tool
                    // calls, but usage, timing, provider, and price provenance
                    // remain measurements from the actual model response.
                    resp.content = replacement.content;
                    resp.tool_calls = replacement.tool_calls;
                    unique_call_ids(
                        resp.tool_calls.iter_mut().chain(malformed_calls.iter_mut()),
                        &used_call_ids,
                    );
                }
            }
            used_call_ids.extend(
                resp.tool_calls
                    .iter()
                    .chain(malformed_calls.iter())
                    .map(|call| call.id.clone()),
            );
            // Token counters come from remote provider responses. Saturate on
            // malformed/extreme values so accounting cannot panic in debug
            // builds or wrap and bypass configured budgets in release builds.
            let priced_usage =
                self.record_call(&mut ledger, crate::model_adapter::usage_of(&resp))?;
            if let Some(warning) = window.observe(&history, resp.prompt_tokens) {
                emit_warning(&mut on_event, &mut warnings, warning);
            }
            // The call's `usage` event comes after all of its chunks (buffered ones included): it
            // ends the call in the event stream (see `ChunkAttempts`).
            let usage_data = serde_json::json!({
                "prompt_tokens": resp.prompt_tokens,
                "completion_tokens": resp.completion_tokens,
                "cached_tokens": resp.cached_prompt_tokens,
                "cost_usd": priced_usage.estimated_cost_usd,
            });
            // The guardrails bound what the run spends in total (its subagents and summary calls
            // included), and an enclosing run's guardrails bound it too.
            if let Some(error) = ledger.take_pricing_error() {
                return Err(CoreRunnerError::ModelUsage(error));
            }
            if let Some(trip) = ledger.exceeded() {
                if trip.on_exceeded == "raise" {
                    emit_usage(&mut on_event, usage_data);
                    return Err(CoreRunnerError::BudgetExceeded(BudgetExceededDetails {
                        reason: trip.reason,
                        total_tokens: trip.total_tokens,
                        total_cost_usd: trip.total_cost_usd,
                    }));
                }
                if trip.on_exceeded == "summarize_and_exit" {
                    resp.content = Some(format!("Budget limit reached. {}.", trip.reason));
                    resp.tool_calls.clear();
                    budget_exit = true;
                }
            }

            if let Some(content) = resp.content.as_deref() {
                if let Err(violation) = self.config.guardrails.check_typed("output", content) {
                    emit_usage(&mut on_event, usage_data);
                    return Err(CoreRunnerError::GuardrailViolation(violation));
                }
            }
            if buffer_guarded_tokens {
                if let Some(callback) = on_event.as_deref_mut() {
                    for (attempt, chunk) in guarded_tokens {
                        callback(crate::types::StreamEvent {
                            event_type: "token".to_string(),
                            data: serde_json::json!(chunk),
                            attempt: Some(attempt),
                            ..Default::default()
                        });
                    }
                }
            }
            emit_usage(&mut on_event, usage_data);

            if final_turn {
                // The last allowed turn: the reply is the answer (unless the provider refused).
                if reply_meta.finish == crate::replies::Finish::Refusal {
                    final_content = resp.content.unwrap_or_default();
                    history.push(crate::replies::assistant_message(
                        &reasoning_parts,
                        &final_content,
                    ));
                    stop_reason = StopReason::Refusal;
                    break;
                }
                resp.tool_calls.clear();
            } else {
                // A call whose arguments did not parse is answered with a
                // resend message like any other call.
                if reply_meta.finish == crate::replies::Finish::Stop {
                    resp.tool_calls.extend(malformed_calls);
                }
                let facts = ReplyFacts {
                    content: resp.content.as_deref(),
                    tool_calls: &resp.tool_calls,
                    has_reasoning: reply_meta.has_reasoning,
                    reasoning: &reasoning_parts,
                    finish: reply_meta.finish,
                    text_call_problem: text_call_error,
                };
                match reply_state.decide(&facts) {
                    ReplyDecision::Nudge { assistant, user } => {
                        history.push(assistant);
                        history.push(user);
                        continue;
                    }
                    ReplyDecision::Final { text, stop } if stop != StopReason::EndTurn => {
                        final_content = text;
                        history.push(crate::replies::assistant_message(
                            &reasoning_parts,
                            &final_content,
                        ));
                        stop_reason = stop;
                        break;
                    }
                    _ => {}
                }
            }

            if resp.tool_calls.is_empty() {
                if !budget_exit {
                    if let Some(schema) = self.config.structured_output_schema.as_ref() {
                        let content = resp.content.as_deref().unwrap_or_default();
                        let validation = parse_structured_json(content)
                            .map(|value| validate_structured_schema(&value, schema))
                            .unwrap_or_else(|error| vec![error]);
                        if !validation.is_empty() {
                            if structured_output_retries >= self.config.structured_output_retries
                                || turn + 1 >= self.config.max_turns
                            {
                                return Err(CoreRunnerError::Other(format!(
                                    "StructuredOutputValidationError: response did not match the requested schema after {} repair attempt(s): {}",
                                    structured_output_retries,
                                    validation.join("; ")
                                )));
                            }
                            structured_output_retries += 1;
                            // Object keys are sorted so the repair prompt does not depend on the host's map order.
                            let mut sorted_schema = schema.clone();
                            ish_data_plane::canonical_json::sort_keys(&mut sorted_schema);
                            let schema_json = serde_json::to_string_pretty(&sorted_schema)
                                .unwrap_or_else(|_| sorted_schema.to_string());
                            history
                                .push(crate::replies::assistant_message(&reasoning_parts, content));
                            history.push(ChatMessage::user(format!(
                                "Your previous response did not match the required JSON schema. Return only corrected JSON.\nValidation errors:\n- {}\nRequired JSON schema:\n{}",
                                validation.join("\n- "),
                                schema_json
                            )));
                            continue;
                        }
                    }
                }
                if !budget_exit {
                    if let Some(ref barrier) = self.config.artifact_barrier {
                        if barrier.enabled {
                            let missing = barrier.find_missing();
                            if !missing.is_empty()
                                && barrier_retries < barrier.max_retries
                                && turn < self.config.max_turns - 1
                            {
                                barrier_retries += 1;
                                let barrier_msg =
                                    ArtifactBarrierConfig::format_barrier_prompt(&missing);
                                history.push(ChatMessage::assistant(
                                    resp.content.clone().unwrap_or_default(),
                                ));
                                history.push(ChatMessage::user(barrier_msg));
                                continue;
                            }
                        }
                    }
                }

                if self.config.finish_gate && !finish_gate_used && !budget_exit && !final_turn {
                    // A.10: one follow-up asking to check every stated requirement.
                    finish_gate_used = true;
                    history.push(ChatMessage::assistant(
                        resp.content.clone().unwrap_or_default(),
                    ));
                    history.push(ChatMessage::user(crate::replies::FINISH_GATE_PROMPT));
                    continue;
                }
                stop_reason = if final_turn {
                    StopReason::MaxTurns
                } else {
                    StopReason::EndTurn
                };
                final_content = resp.content.unwrap_or_default();
                history.push(crate::replies::assistant_message(
                    &reasoning_parts,
                    &final_content,
                ));
                if let Some(runtime) = checkpoint_runtime.as_mut() {
                    runtime.state.history = history.clone();
                    runtime.state.source_data = source_data.clone();
                    runtime.state.next_turn = turn + 1;
                    runtime.state.total_tool_calls = total_tool_calls;
                    let usage = ledger.final_totals();
                    ledger.save_to(&mut runtime.state);
                    runtime.state.final_content = final_content.clone();
                    runtime.state.call_sig_history = call_sig_history.clone();
                    runtime.state.barrier_retries = barrier_retries;
                    runtime.state.budget_exit = budget_exit;
                    runtime.state.structured_output_retries = structured_output_retries;
                    runtime.state.accumulated_duration_ms =
                        accumulated_duration_ms + start.elapsed().as_secs_f64() * 1000.0;
                    let result = AgentResult {
                        trace_id: trace_id.clone(),
                        content: final_content.clone(),
                        history: history.clone(),
                        tool_calls_count: total_tool_calls,
                        duration_ms: runtime.state.accumulated_duration_ms,
                        total_tokens: usage.total_tokens(),
                        prompt_tokens: usage.prompt_tokens,
                        completion_tokens: usage.completion_tokens,
                        reasoning_tokens: usage.reasoning_tokens,
                        total_cost_usd: usage.cost_usd,
                        cost_is_estimate: true,
                        cost_estimate_complete: usage.cost_estimate_complete,
                        data: None,
                        model_usages: ledger.model_usages().to_vec(),
                        verification: verification_report(
                            &self.config,
                            &final_content,
                            budget_exit,
                        ),
                        stop_reason,
                        warnings: warnings.clone(),
                    };
                    runtime.state.completed_result = Some(result);
                    runtime
                        .save(crate::persistence::RunnerCheckpointStatus::Ready)
                        .await?;
                }
                break;
            }

            // The reasoning goes back in the assistant message exactly as it
            // came. A call whose arguments did not parse is stored with empty
            // arguments (providers need an object) and answered below.
            let mut assistant_parts = reasoning_parts.clone();
            if let Some(text) = resp.content.as_deref().filter(|t| !t.is_empty()) {
                assistant_parts.push(crate::types::MessagePart::text(text));
            }
            history.push(ChatMessage {
                role: "assistant".to_string(),
                content: assistant_parts,
                name: None,
                tool_calls: Some(
                    resp.tool_calls
                        .iter()
                        .map(|call| {
                            let mut call = call.clone();
                            if !call.arguments.is_object() {
                                call.arguments = serde_json::json!({});
                            }
                            call
                        })
                        .collect(),
                ),
                tool_call_id: None,
            });

            for tc in &resp.tool_calls {
                if tc.name.eq_ignore_ascii_case("blackboard")
                    || tc.name.eq_ignore_ascii_case("write_context")
                {
                    context_has_keys = true;
                }
            }

            if let Some(runtime) = checkpoint_runtime.as_mut() {
                runtime.state.history = history.clone();
                runtime.state.source_data = source_data.clone();
                runtime.state.next_turn = turn;
                runtime.state.total_tool_calls = total_tool_calls + resp.tool_calls.len();
                ledger.save_to(&mut runtime.state);
                runtime.state.call_sig_history = call_sig_history.clone();
                runtime.state.barrier_retries = barrier_retries;
                runtime.state.budget_exit = budget_exit;
                runtime.state.structured_output_retries = structured_output_retries;
                runtime.state.accumulated_duration_ms =
                    accumulated_duration_ms + start.elapsed().as_secs_f64() * 1000.0;
                runtime
                    .save(crate::persistence::RunnerCheckpointStatus::ToolInFlight)
                    .await?;
            }

            let mut sequential_tool_calls = resp.tool_calls;
            let mut executed_in_parallel = false;
            if let Some(prepared) = self.prepare_batch(&sequential_tool_calls)? {
                let batch_result = self
                    .execute_read_only_batch(
                        prepared,
                        &trace_id,
                        crate::runner::batch::ReadOnlyBatchContext {
                            history: &mut history,
                            source_data: &mut source_data,
                            total_tool_calls: &mut total_tool_calls,
                            warnings: &mut warnings,
                            on_event: &mut on_event,
                            cancellation: cancellation.as_ref(),
                            stuck: self
                                .config
                                .enable_circuit_breaker
                                .then_some(&mut stuck_guard),
                        },
                    )
                    .await;
                match batch_result {
                    Ok(()) => {}
                    Err(error) if error.starts_with("StreamCancelled:") => {
                        cancelled_result!();
                    }
                    Err(error) => return Err(CoreRunnerError::Other(error)),
                }
                sequential_tool_calls.clear();
                executed_in_parallel = true;
            }
            let single_direct_tool_call = !executed_in_parallel && sequential_tool_calls.len() == 1;
            let mut direct_result: Option<String> = None;
            for tc in sequential_tool_calls {
                total_tool_calls += 1;
                // Unknown tools, malformed arguments and bad arguments are
                // answered in the call's tool result (A.2); argument-name
                // variants are rewritten to the schema's own names.
                let tc = match self.precheck_call(&tc) {
                    crate::runner::batch::Precheck::Reject(message) => {
                        history.push(ChatMessage::tool(message, tc.id, Some(tc.name)));
                        continue;
                    }
                    crate::runner::batch::Precheck::Ready { arguments, .. } => {
                        ToolCall { arguments, ..tc }
                    }
                    crate::runner::batch::Precheck::Defer => tc,
                };
                let fingerprint_args = tc.arguments.clone();
                let mut image_parts: Vec<crate::types::MessagePart> = Vec::new();
                let mut raw_output = crate::runner::batch::RawOutput::default();
                let mut tool_warnings: Vec<ish_data_plane::tool_backend::ToolWarning> = Vec::new();
                let call_scope = crate::subagents::CallScope::new(tc.id.clone());

                // Canonical tool identity resolution and anti-spoofing verification
                let is_context_archive_call =
                    tc.name.eq_ignore_ascii_case(CONTEXT_ARCHIVE_TOOL_NAME)
                        && source_data.keys().any(|key| is_context_archive_key(key))
                        && !self
                            .tools
                            .keys()
                            .any(|name| name.eq_ignore_ascii_case(CONTEXT_ARCHIVE_TOOL_NAME));
                let (canonical_target_tool, canonical_tool_ref) = if is_context_archive_call {
                    (
                        CONTEXT_ARCHIVE_TOOL_NAME.to_string(),
                        Some(Arc::new(ContextArchiveTool) as Arc<dyn ToolBackend>),
                    )
                } else {
                    match self.tools.get(&tc.name) {
                        Some(t) if t.available_to_model() => {
                            (t.name().to_string(), Some(t.clone()))
                        }
                        None => {
                            let found = self.tools.iter().find(|(k, tool)| {
                                k.eq_ignore_ascii_case(&tc.name) && tool.available_to_model()
                            });
                            match found {
                                Some((_, t)) => (t.name().to_string(), Some(t.clone())),
                                None => (tc.name.clone(), None),
                            }
                        }
                        Some(_) => (tc.name.clone(), None),
                    }
                };

                let target_tool_instance = match canonical_tool_ref {
                    Some(tool) => tool,
                    None => {
                        // Tool is unregistered or spoofed; fail closed without dereferencing handles
                        history.push(ChatMessage::tool(
                            ToolDispatchError::UnknownTool {
                                tool_name: tc.name.clone(),
                            }
                            .to_string(),
                            tc.id.clone(),
                            Some(tc.name.clone()),
                        ));
                        continue;
                    }
                };

                if !tc.arguments.is_object() {
                    return Err(CoreRunnerError::ToolDispatch(
                        ToolDispatchError::InvalidArguments {
                            tool_name: canonical_target_tool,
                        },
                    ));
                }
                // Check the model-supplied arguments before invoking any host
                // approval or event callback. The resolved arguments are
                // checked again after handle dereferencing and sanitization.
                self.config
                    .guardrails
                    .check_typed(
                        "tool_input",
                        &serde_json::to_string(&tc.arguments).unwrap_or_default(),
                    )
                    .map_err(CoreRunnerError::GuardrailViolation)?;

                let arg_worker_id = tc
                    .arguments
                    .get("worker_id")
                    .and_then(serde_json::Value::as_i64);
                let register_scope_matches = match (self.config.worker_id, arg_worker_id) {
                    (Some(run_worker), Some(arg_worker)) => run_worker == arg_worker,
                    (Some(_), None) | (None, None) => true,
                    (None, Some(_)) => false,
                };
                let empty_registers = HashMap::new();
                let (register_source, register_inherited) = if register_scope_matches {
                    (&source_data, &inherited_source_data)
                } else {
                    (&empty_registers, &empty_registers)
                };
                let mut tool_call_arguments = tc.arguments.clone();
                if self.config.sanitize_literal_arguments {
                    if let Some(control) = self.config.async_data_plane_access_control.as_deref() {
                        let sanitized = or_cancel!(
                            await_with_run_cancellation(
                                sanitize_literal_tool_arguments_async(
                                    &tool_call_arguments,
                                    control,
                                    &self.config.agent_name,
                                    &canonical_target_tool,
                                ),
                                cancellation.as_ref(),
                            )
                            .await
                        );
                        tool_call_arguments = sanitized.map_err(CoreRunnerError::Other)?;
                    } else if let Some(control) = self.config.data_plane_access_control.as_deref() {
                        tool_call_arguments = sanitize_literal_tool_arguments(
                            &tool_call_arguments,
                            control,
                            &self.config.agent_name,
                            &canonical_target_tool,
                        )
                        .map_err(CoreRunnerError::Other)?;
                    }
                }
                let handle_resolution_mode = target_tool_instance.handle_resolution_mode();
                let deref_res =
                    if let Some(control) = self.config.async_data_plane_access_control.as_deref() {
                        if handle_resolution_mode == ToolHandleResolutionMode::HostAdapter
                            || self.config.skip_rust_deref
                        {
                            let access_check = or_cancel!(
                                await_with_run_cancellation(
                                    try_validate_host_handle_access_async(
                                        &tool_call_arguments,
                                        register_source,
                                        register_inherited,
                                        self.config.data_plane_policy.as_ref(),
                                        control,
                                        &self.config.agent_name,
                                        &canonical_target_tool,
                                    ),
                                    cancellation.as_ref(),
                                )
                                .await
                            );
                            match access_check {
                                Err(error) => Err(CoreRunnerError::HostHandleAccess(error)),
                                Ok(())
                                    if self.config.resolve_source_data_in_rust
                                        && register_scope_matches =>
                                {
                                    let resolved = or_cancel!(
                                        await_with_run_cancellation(
                                            try_dereference_source_registers_async(
                                                &tool_call_arguments,
                                                register_source,
                                                register_inherited,
                                                self.config.data_plane_policy.as_ref(),
                                                control,
                                                &self.config.agent_name,
                                                &canonical_target_tool,
                                                true,
                                            ),
                                            cancellation.as_ref(),
                                        )
                                        .await
                                    );
                                    resolved.map_err(CoreRunnerError::SourceRegisterResolution)
                                }
                                Ok(()) => Ok(tool_call_arguments.clone()),
                            }
                        } else {
                            or_cancel!(
                                await_with_run_cancellation(
                                    dereference_json_value_with_async_access_control(
                                        &tool_call_arguments,
                                        register_source,
                                        register_inherited,
                                        self.config.blob_table.as_ref(),
                                        self.config.object_table.as_ref(),
                                        self.config.data_plane_policy.as_ref(),
                                        control,
                                        &self.config.agent_name,
                                        &canonical_target_tool,
                                    ),
                                    cancellation.as_ref(),
                                )
                                .await
                            )
                            .map_err(CoreRunnerError::Other)
                        }
                    } else if handle_resolution_mode == ToolHandleResolutionMode::HostAdapter {
                        // Host adapters must retain opaque values to preserve
                        // identity, but Rust still applies data-plane access
                        // policy before control crosses the host boundary. Resolve
                        // portable source registers here when configured; `$REF`
                        // handles remain untouched for the host adapter.
                        try_validate_host_handle_access(
                            &tool_call_arguments,
                            register_source,
                            register_inherited,
                            self.config.data_plane_policy.as_ref(),
                            self.config.data_plane_access_control.as_deref(),
                            &self.config.agent_name,
                            &canonical_target_tool,
                        )
                        .map_err(CoreRunnerError::HostHandleAccess)
                        .and_then(|()| {
                            if self.config.resolve_source_data_in_rust && register_scope_matches {
                                let resolved = if let Some(control) =
                                    self.config.data_plane_access_control.as_deref()
                                {
                                    try_dereference_source_registers_with_access_control(
                                        &tool_call_arguments,
                                        register_source,
                                        register_inherited,
                                        self.config.data_plane_policy.as_ref(),
                                        control,
                                        &self.config.agent_name,
                                        &canonical_target_tool,
                                    )
                                } else {
                                    try_dereference_source_registers(
                                        &tool_call_arguments,
                                        register_source,
                                        register_inherited,
                                        self.config.data_plane_policy.as_ref(),
                                        &canonical_target_tool,
                                    )
                                };
                                resolved.map_err(CoreRunnerError::SourceRegisterResolution)
                            } else {
                                Ok(tool_call_arguments.clone())
                            }
                        })
                    } else if self.config.skip_rust_deref {
                        try_validate_host_handle_access(
                            &tool_call_arguments,
                            register_source,
                            register_inherited,
                            self.config.data_plane_policy.as_ref(),
                            self.config.data_plane_access_control.as_deref(),
                            &self.config.agent_name,
                            &canonical_target_tool,
                        )
                        .map_err(CoreRunnerError::HostHandleAccess)
                        .and_then(|()| {
                            if self.config.resolve_source_data_in_rust && register_scope_matches {
                                let resolved = if let Some(control) =
                                    self.config.data_plane_access_control.as_deref()
                                {
                                    try_dereference_source_registers_with_access_control(
                                        &tool_call_arguments,
                                        register_source,
                                        register_inherited,
                                        self.config.data_plane_policy.as_ref(),
                                        control,
                                        &self.config.agent_name,
                                        &canonical_target_tool,
                                    )
                                } else {
                                    try_dereference_source_registers(
                                        &tool_call_arguments,
                                        register_source,
                                        register_inherited,
                                        self.config.data_plane_policy.as_ref(),
                                        &canonical_target_tool,
                                    )
                                };
                                resolved.map_err(CoreRunnerError::SourceRegisterResolution)
                            } else {
                                Ok(tool_call_arguments.clone())
                            }
                        })
                    } else if handle_resolution_mode == ToolHandleResolutionMode::Core
                        && (self.config.blob_table.is_some()
                            || self.config.object_table.is_some()
                            || !register_source.is_empty()
                            || !register_inherited.is_empty()
                            || self.config.data_plane_policy.is_some()
                            || self.config.data_plane_access_control.is_some())
                    {
                        dereference_json_value_with_access_control(
                            &tool_call_arguments,
                            register_source,
                            register_inherited,
                            self.config.blob_table.as_ref(),
                            self.config.object_table.as_ref(),
                            self.config.data_plane_policy.as_ref(),
                            self.config.data_plane_access_control.as_deref(),
                            &self.config.agent_name,
                            &canonical_target_tool,
                        )
                        .map_err(CoreRunnerError::Other)
                    } else {
                        Ok(tool_call_arguments.clone())
                    };

                let mut args = match deref_res {
                    Err(_)
                        if cancellation
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled) =>
                    {
                        cancelled_result!();
                    }
                    result => result?,
                };
                let mut tool_lifecycle = self.config.lifecycle_observer.as_ref().map(|_| {
                    let mut context = crate::interceptors::LifecycleContext::new(
                        trace_id.clone(),
                        target_tool_instance.lifecycle_entity(),
                        canonical_target_tool.clone(),
                        Some(args.clone()),
                    );
                    context.parent_span_id = Some(run_span_id.clone());
                    context
                });
                if let (Some(observer), Some(context)) = (
                    self.config.lifecycle_observer.as_ref(),
                    tool_lifecycle.as_mut(),
                ) {
                    observer
                        .dispatch(
                            crate::interceptors::LifecycleEvent::BeforeTool,
                            context,
                            None,
                        )
                        .await
                        .map_err(CoreRunnerError::Other)?;
                    if let Some(input) = context.input_payload.clone() {
                        if !input.is_object() {
                            return Err(CoreRunnerError::ToolDispatch(
                                ToolDispatchError::InvalidArguments {
                                    tool_name: canonical_target_tool.clone(),
                                },
                            ));
                        }
                        args = input;
                    }
                }

                if let Some(ref masker) = self.config.secret_masker {
                    let unresolved_secret_args = args.clone();
                    let principal = crate::permissions::Principal(self.config.agent_name.clone());
                    let tool_id =
                        crate::permissions::CanonicalToolId(canonical_target_tool.clone());
                    match masker.resolve_json_capabilities_with_context(
                        &args,
                        "",
                        &principal,
                        &tool_id,
                        Some(target_tool_instance.as_ref()),
                        self.config.data_plane_policy.as_ref(),
                    ) {
                        Ok(resolved) => {
                            args = resolved;
                            if self.config.sanitize_literal_arguments {
                                if let Some(control) =
                                    self.config.async_data_plane_access_control.as_deref()
                                {
                                    let sanitized = or_cancel!(
                                        await_with_run_cancellation(
                                            sanitize_resolved_secret_arguments_async(
                                                &unresolved_secret_args,
                                                &args,
                                                control,
                                                &self.config.agent_name,
                                                &canonical_target_tool,
                                            ),
                                            cancellation.as_ref(),
                                        )
                                        .await
                                    );
                                    args = sanitized.map_err(CoreRunnerError::Other)?;
                                } else if let Some(control) =
                                    self.config.data_plane_access_control.as_deref()
                                {
                                    args = sanitize_resolved_secret_arguments(
                                        &unresolved_secret_args,
                                        &args,
                                        control,
                                        &self.config.agent_name,
                                        &canonical_target_tool,
                                    )
                                    .map_err(CoreRunnerError::Other)?;
                                }
                            }
                        }
                        Err(failure) => {
                            // Critical Security Invariant: Fail the entire tool invocation!
                            return Err(CoreRunnerError::SecurityPolicyViolation(Box::new(
                                SecurityPolicyViolationDetails {
                                    target_tool: canonical_target_tool.clone(),
                                    argument_path: failure.argument_path,
                                    marker: failure.marker,
                                    error: *failure.error,
                                },
                            )));
                        }
                    }
                } else {
                    // Anti-Injection Invariant: Any recognized [SECRET:...] token without an active session manifest fails closed
                    if let Some((argument_path, marker)) = find_secret_marker_path(&args, "") {
                        return Err(CoreRunnerError::SecurityPolicyViolation(Box::new(
                            SecurityPolicyViolationDetails {
                                target_tool: canonical_target_tool.clone(),
                                argument_path,
                                marker: Some(marker),
                                error: SecurityPolicyError::General(format!(
                                    "Forged or unissued secret reference detected in arguments to '{}' without active session manifest",
                                    canonical_target_tool
                                )),
                            },
                        )));
                    }
                    if let Some(ref pol) = self.config.data_plane_policy {
                        if pol.mask_secrets || pol.mask_pii || !pol.custom_patterns.is_empty() {
                            if let Ok(s) = serde_json::to_string(&args) {
                                let sanitized = pol.sanitize(&s);
                                if let Ok(parsed) = serde_json::from_str(&sanitized) {
                                    args = parsed;
                                }
                            }
                        }
                    }
                }

                self.config
                    .guardrails
                    .check_typed(
                        "tool_input",
                        &serde_json::to_string(&args).unwrap_or_default(),
                    )
                    .map_err(CoreRunnerError::GuardrailViolation)?;

                let is_unfoldable = target_tool_instance.is_unfoldable();
                let mut array_keys = Vec::new();
                if is_unfoldable {
                    if let serde_json::Value::Object(ref map) = args {
                        for (k, v) in map {
                            if let serde_json::Value::Array(ref arr) = v {
                                array_keys.push((k.clone(), arr.clone()));
                            }
                        }
                    }
                }
                let unfold_strategy = if is_unfoldable && array_keys.len() > 1 {
                    let strategy = target_tool_instance.unfold_strategy().unwrap_or_default();
                    if strategy != "zip" && strategy != "cartesian_product" {
                        return Err(CoreRunnerError::ToolDispatch(
                            ToolDispatchError::InvalidUnfoldStrategy {
                                tool_name: canonical_target_tool.clone(),
                            },
                        ));
                    }
                    Some(strategy)
                } else {
                    None
                };
                if is_unfoldable && !array_keys.is_empty() {
                    for (key, array) in &array_keys {
                        if array.is_empty() {
                            return Err(CoreRunnerError::ToolDispatch(
                                ToolDispatchError::EmptyUnfoldArray {
                                    parameter_name: key.clone(),
                                    tool_name: canonical_target_tool.clone(),
                                },
                            ));
                        }
                    }
                    let call_count = match unfold_strategy.as_deref() {
                        Some("zip") => array_keys
                            .iter()
                            .map(|(_, array)| array.len())
                            .min()
                            .unwrap_or(0),
                        Some("cartesian_product") => {
                            array_keys.iter().fold(1usize, |count, (_, array)| {
                                count.saturating_mul(array.len())
                            })
                        }
                        None => array_keys[0].1.len(),
                        Some(_) => unreachable!("strategy was validated above"),
                    };
                    if call_count > self.config.max_unfolded_calls {
                        return Err(CoreRunnerError::ToolDispatch(
                            ToolDispatchError::FanOutLimitExceeded {
                                call_count,
                                limit: self.config.max_unfolded_calls,
                            },
                        ));
                    }
                }

                if target_tool_instance.requires_approval()?
                    && !target_tool_instance.approval_granted_for(&args)
                {
                    let snapshot_id = format!("snap_{}", uuid::Uuid::new_v4().simple());
                    // Persist the pause so a host can load it by id and resume it.
                    if let Some(logger) = self.config.wal_logger.clone() {
                        let snapshot_id = snapshot_id.clone();
                        let trace_id = trace_id.clone();
                        let history = history.clone();
                        let action = ToolCall {
                            id: tc.id.clone(),
                            name: canonical_target_tool.to_string(),
                            arguments: args.clone(),
                        };
                        let source_data = serde_json::to_value(&source_data)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        let inherited = serde_json::to_value(&inherited_source_data)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        run_sqlite_blocking("persist approval snapshot", move || {
                            crate::approval_resume::persist_approval_pause(
                                &logger,
                                &snapshot_id,
                                &trace_id,
                                history,
                                action,
                                source_data,
                                inherited,
                            )
                        })
                        .await
                        .map_err(CoreRunnerError::Other)?;
                    }
                    let error =
                        CoreRunnerError::ApprovalRequired(Box::new(ApprovalRequiredDetails {
                            reason: format!(
                                "Action '{}' requires manual approval",
                                canonical_target_tool
                            ),
                            snapshot_id,
                            action: serde_json::json!({
                                "name": canonical_target_tool,
                                "arguments": args,
                                "id": tc.id
                            }),
                            paused_state: serde_json::json!({
                                "history": history,
                                "source_data": source_data,
                                "inherited_source_data": inherited_source_data,
                            }),
                        }));
                    return Err(error);
                }

                if let Some(callback) = on_event.as_deref_mut() {
                    callback(crate::types::StreamEvent {
                        event_type: "tool_start".to_string(),
                        data: serde_json::json!({"name": tc.name, "arguments": tc.arguments, "id": tc.id, "history": history}),
                        ..Default::default()
                    });
                }

                let mut adapter_invocations = 0usize;
                let raw_observation = if is_unfoldable && !array_keys.is_empty() {
                    // 3. Generate child calls
                    let base_map = args.as_object().unwrap();
                    let child_args_list: Vec<serde_json::Value> = if array_keys.len() == 1 {
                        let (arr_k, arr) = &array_keys[0];
                        arr.iter()
                            .map(|elem| {
                                let mut m = base_map.clone();
                                m.insert(arr_k.clone(), elem.clone());
                                serde_json::Value::Object(m)
                            })
                            .collect()
                    } else if unfold_strategy.as_deref() == Some("zip") {
                        let min_len = array_keys.iter().map(|(_, a)| a.len()).min().unwrap();
                        (0..min_len)
                            .map(|idx| {
                                let mut m = base_map.clone();
                                for (arr_k, arr) in &array_keys {
                                    m.insert(arr_k.clone(), arr[idx].clone());
                                }
                                serde_json::Value::Object(m)
                            })
                            .collect()
                    } else {
                        // cartesian_product
                        let mut prod: Vec<serde_json::Map<String, serde_json::Value>> =
                            vec![base_map.clone()];
                        for (arr_k, arr) in &array_keys {
                            let mut next_prod = Vec::new();
                            for existing in &prod {
                                for elem in arr {
                                    let mut m = existing.clone();
                                    m.insert(arr_k.clone(), elem.clone());
                                    next_prod.push(m);
                                }
                            }
                            prod = next_prod;
                        }
                        prod.into_iter().map(serde_json::Value::Object).collect()
                    };

                    // 4. Enforce fan-out limit
                    if child_args_list.len() > self.config.max_unfolded_calls {
                        return Err(CoreRunnerError::ToolDispatch(
                            ToolDispatchError::FanOutLimitExceeded {
                                call_count: child_args_list.len(),
                                limit: self.config.max_unfolded_calls,
                            },
                        ));
                    }

                    // 5. Execute children with lifecycle tracking & capability re-verification
                    let mut child_results = Vec::new();
                    let mut successful_calls = 0;
                    let mut failed_calls = 0;

                    for (idx, mut child_args) in child_args_list.into_iter().enumerate() {
                        let child_call_id = format!("{}_{}", tc.id, idx);
                        let idempotency_key = child_call_id.clone();

                        // Capability re-verification for child call
                        if let Some(ref masker) = self.config.secret_masker {
                            let principal =
                                crate::permissions::Principal(self.config.agent_name.clone());
                            let tool_id =
                                crate::permissions::CanonicalToolId(canonical_target_tool.clone());
                            match masker.resolve_json_capabilities_with_context(
                                &child_args,
                                "",
                                &principal,
                                &tool_id,
                                Some(target_tool_instance.as_ref()),
                                self.config.data_plane_policy.as_ref(),
                            ) {
                                Ok(resolved) => {
                                    child_args = resolved;
                                }
                                Err(failure) => {
                                    for _ in 0..adapter_invocations {
                                        let _ =
                                            target_tool_instance.finish_tool_output(false).await;
                                    }
                                    return Err(CoreRunnerError::SecurityPolicyViolation(
                                        Box::new(SecurityPolicyViolationDetails {
                                            target_tool: canonical_target_tool.clone(),
                                            argument_path: failure.argument_path,
                                            marker: failure.marker,
                                            error: *failure.error,
                                        }),
                                    ));
                                }
                            }
                        }

                        adapter_invocations += 1;
                        let child_res = match call_tool_with_cancellation(
                            target_tool_instance.clone(),
                            child_args,
                            Some(&source_data),
                            cancellation.as_ref(),
                            Some(&trace_id),
                            Some(&run_span_id),
                        )
                        .await
                        {
                            ToolCallCompletion::Completed(result) => result,
                            ToolCallCompletion::Cancelled => {
                                for _ in 0..adapter_invocations {
                                    let _ = target_tool_instance.finish_tool_output(false).await;
                                }
                                cancelled_result!();
                            }
                        };
                        match child_res.map_err(ToolCallError::strip_recoverable) {
                            Ok(obs) => {
                                successful_calls += 1;
                                child_results.push(serde_json::json!({
                                    "child_call_id": child_call_id,
                                    "child_index": idx,
                                    "status": "success",
                                    "result": obs,
                                    "idempotency_key": idempotency_key,
                                }));
                            }
                            Err(ToolCallError::Fatal(err)) => {
                                for _ in 0..adapter_invocations {
                                    let _ = target_tool_instance.finish_tool_output(false).await;
                                }
                                return Err(CoreRunnerError::ToolExecution(err));
                            }
                            Err(
                                ToolCallError::Recoverable(err)
                                | ToolCallError::RecoverableObservation(err),
                            ) => {
                                failed_calls += 1;
                                child_results.push(serde_json::json!({
                                    "child_call_id": child_call_id,
                                    "child_index": idx,
                                    "status": "error",
                                    "error": err,
                                    "idempotency_key": idempotency_key,
                                }));
                            }
                        }
                    }

                    let composite = serde_json::json!({
                        "unfolded": true,
                        "parent_call_id": tc.id,
                        "total_calls": child_results.len(),
                        "successful_calls": successful_calls,
                        "failed_calls": failed_calls,
                        "results": child_results,
                    });
                    serde_json::to_string(&composite).unwrap()
                } else {
                    let tool_res = if is_context_archive_call {
                        read_context_archive(&args, register_source)
                            .map_err(ToolCallError::from_legacy)
                    } else {
                        adapter_invocations = 1;
                        match crate::subagents::CURRENT_CALL
                            .scope(
                                call_scope.clone(),
                                call_tool_parts_with_cancellation(
                                    target_tool_instance.clone(),
                                    args,
                                    Some(&source_data),
                                    cancellation.as_ref(),
                                    Some(&trace_id),
                                    Some(&run_span_id),
                                ),
                            )
                            .await
                        {
                            ToolPartsCompletion::Completed(result) => result.map(|output| {
                                raw_output.path = output.raw_output_path.clone();
                                tool_warnings = output.warnings.clone();
                                let (text, images) = crate::runner::batch::split_tool_parts(
                                    output.parts,
                                    &ish_models::images::ImagePolicy::new(
                                        true,
                                        self.model.resolved_limits().image_limits,
                                    ),
                                );
                                image_parts = images;
                                text
                            }),
                            ToolPartsCompletion::Cancelled => {
                                let _ = target_tool_instance.finish_tool_output(false).await;
                                cancelled_result!();
                            }
                        }
                    };
                    emit_tool_warnings(
                        &mut on_event,
                        &mut warnings,
                        std::mem::take(&mut tool_warnings),
                    );
                    match tool_res.map_err(ToolCallError::strip_recoverable) {
                        Ok(obs) => obs,
                        Err(ToolCallError::Fatal(err)) => {
                            if let (Some(observer), Some(context)) = (
                                self.config.lifecycle_observer.as_ref(),
                                tool_lifecycle.as_mut(),
                            ) {
                                context.complete(None, Some(&err));
                                let _ = observer
                                    .dispatch(
                                        crate::interceptors::LifecycleEvent::ToolError,
                                        context,
                                        None,
                                    )
                                    .await;
                            }
                            for _ in 0..adapter_invocations {
                                let _ = target_tool_instance.finish_tool_output(false).await;
                            }
                            return Err(CoreRunnerError::ToolExecution(err));
                        }
                        Err(ToolCallError::Recoverable(err)) => {
                            if let (Some(observer), Some(context)) = (
                                self.config.lifecycle_observer.as_ref(),
                                tool_lifecycle.as_mut(),
                            ) {
                                context.complete(None, Some(&err));
                                observer
                                    .dispatch(
                                        crate::interceptors::LifecycleEvent::ToolError,
                                        context,
                                        None,
                                    )
                                    .await
                                    .map_err(CoreRunnerError::Other)?;
                            }
                            if let Some(ref wal) = self.config.wal_logger {
                                let wal = wal.clone();
                                let trace_id = trace_id.clone();
                                let name = tc.name.clone();
                                let _ = run_sqlite_blocking("log tool failure", move || {
                                    wal.log_span(&trace_id, "tool", &name, "error", None, 0.0)
                                        .map_err(|error| error.to_string())
                                })
                                .await;
                            }
                            format!("Error executing tool '{}': {}", tc.name, err)
                        }
                        Err(ToolCallError::RecoverableObservation(observation)) => {
                            if let (Some(observer), Some(context)) = (
                                self.config.lifecycle_observer.as_ref(),
                                tool_lifecycle.as_mut(),
                            ) {
                                context.complete(None, Some(&observation));
                                observer
                                    .dispatch(
                                        crate::interceptors::LifecycleEvent::ToolError,
                                        context,
                                        None,
                                    )
                                    .await
                                    .map_err(CoreRunnerError::Other)?;
                            }
                            if let Some(ref wal) = self.config.wal_logger {
                                let wal = wal.clone();
                                let trace_id = trace_id.clone();
                                let name = tc.name.clone();
                                let _ = run_sqlite_blocking("log tool failure", move || {
                                    wal.log_span(&trace_id, "tool", &name, "error", None, 0.0)
                                        .map_err(|error| error.to_string())
                                })
                                .await;
                            }
                            observation
                        }
                    }
                };

                let masked_obs = if let Some(ref masker) = self.config.secret_masker {
                    masker.mask_with_provenance(&raw_observation, &canonical_target_tool)
                } else {
                    raw_observation
                };
                let mut masked_obs = masked_obs;
                if let (Some(observer), Some(context)) = (
                    self.config.lifecycle_observer.as_ref(),
                    tool_lifecycle.as_mut(),
                ) {
                    context.complete(Some(serde_json::Value::String(masked_obs.clone())), None);
                    observer
                        .dispatch(
                            crate::interceptors::LifecycleEvent::AfterTool,
                            context,
                            None,
                        )
                        .await
                        .map_err(CoreRunnerError::Other)?;
                    if let Some(output) = context.output_payload.as_ref() {
                        masked_obs = output
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| output.to_string());
                    }
                }

                if let Err(details) = self
                    .config
                    .guardrails
                    .check_typed("tool_output", &masked_obs)
                {
                    for _ in 0..adapter_invocations {
                        let _ = target_tool_instance.finish_tool_output(false).await;
                    }
                    return Err(CoreRunnerError::GuardrailViolation(details));
                }
                for invocation in 0..adapter_invocations {
                    if let Err(error) = target_tool_instance.finish_tool_output(true).await {
                        for _ in invocation + 1..adapter_invocations {
                            let _ = target_tool_instance.finish_tool_output(false).await;
                        }
                        return Err(CoreRunnerError::ToolExecution(error));
                    }
                }

                // Publish only after all output guardrails and staged tool
                // acceptance hooks have succeeded. Keep the raw masked result
                // in ContextStore before any observation virtualization.
                if tc.name != "task"
                    && !self
                        .config
                        .context_publish_excluded_tools
                        .iter()
                        .any(|name| name == &tc.name)
                {
                    if let Some(context) = &self.config.context_store {
                        context
                            .set_with_occ(
                                &tc.name,
                                serde_json::Value::String(masked_obs.clone()),
                                &self.config.agent_name,
                                "",
                                None,
                                None,
                            )
                            .map_err(|error| {
                                CoreRunnerError::ToolExecution(format!(
                                    "ContextStore publication failed for tool '{}': {error}",
                                    tc.name
                                ))
                            })?;
                    }
                }

                // A direct-return tool's value is the user-facing answer. Keep
                // that value available even when its transcript observation is
                // virtualized to a data handle.
                let direct_raw_result = (single_direct_tool_call
                    && target_tool_instance.return_direct())
                .then(|| masked_obs.clone());

                let can_store_register = register_scope_matches;
                if can_store_register {
                    source_data.insert(tc.name.clone(), masked_obs.clone());
                }

                let mut final_obs = masked_obs;
                if self.config.enable_circuit_breaker {
                    if let Some(nudge) = stuck_guard.record(Fingerprint::new(
                        &canonical_target_tool,
                        &fingerprint_args,
                        &final_obs,
                    )) {
                        final_obs.push_str("\n\n");
                        final_obs.push_str(nudge);
                    }
                }

                if let Some(callback) = on_event.as_deref_mut() {
                    for event in call_scope.subagent_events() {
                        callback(event);
                    }
                }
                if let Some(callback) = on_event.as_deref_mut() {
                    callback(crate::types::StreamEvent {
                        event_type: "tool_end".to_string(),
                        data: crate::runner::batch::tool_end_data(
                            &canonical_target_tool,
                            &final_obs,
                            &tc.id,
                            &raw_output,
                        ),
                        ..Default::default()
                    });
                }

                if image_parts.is_empty() {
                    history.push(ChatMessage::tool(final_obs, tc.id, Some(tc.name)));
                } else {
                    let mut parts = vec![crate::types::MessagePart::text(final_obs)];
                    parts.extend(image_parts);
                    history.push(ChatMessage::tool_parts(parts, tc.id, Some(tc.name)));
                }
                if single_direct_tool_call && target_tool_instance.return_direct() {
                    direct_result =
                        direct_raw_result.or_else(|| history.last().map(|message| message.text()));
                }
            }
            if direct_result.is_some() {
                // The turn's tools spent (a subagent) before the run ends on their answer.
                budget_check!('turns);
            }
            if let Some(content) = direct_result {
                stop_reason = StopReason::EndTurn;
                final_content = content;
                history.push(ChatMessage::assistant(final_content.clone()));
                if let Some(runtime) = checkpoint_runtime.as_mut() {
                    runtime.state.history = history.clone();
                    runtime.state.source_data = source_data.clone();
                    runtime.state.next_turn = turn + 1;
                    runtime.state.total_tool_calls = total_tool_calls;
                    let usage = ledger.final_totals();
                    ledger.save_to(&mut runtime.state);
                    runtime.state.final_content = final_content.clone();
                    runtime.state.completed_result = Some(AgentResult {
                        trace_id: trace_id.clone(),
                        content: final_content.clone(),
                        history: history.clone(),
                        tool_calls_count: total_tool_calls,
                        duration_ms: accumulated_duration_ms
                            + start.elapsed().as_secs_f64() * 1000.0,
                        total_tokens: usage.total_tokens(),
                        prompt_tokens: usage.prompt_tokens,
                        completion_tokens: usage.completion_tokens,
                        reasoning_tokens: usage.reasoning_tokens,
                        total_cost_usd: usage.cost_usd,
                        cost_is_estimate: true,
                        cost_estimate_complete: usage.cost_estimate_complete,
                        data: None,
                        model_usages: ledger.model_usages().to_vec(),
                        verification: verification_report(
                            &self.config,
                            &final_content,
                            budget_exit,
                        ),
                        stop_reason,
                        warnings: warnings.clone(),
                    });
                    runtime
                        .save(crate::persistence::RunnerCheckpointStatus::Ready)
                        .await?;
                }
                break;
            }
            if source_data.keys().any(|key| !is_context_archive_key(key)) {
                context_has_keys = true;
            }
            if let Some(runtime) = checkpoint_runtime.as_mut() {
                runtime.state.history = history.clone();
                runtime.state.source_data = source_data.clone();
                runtime.state.next_turn = turn + 1;
                runtime.state.total_tool_calls = total_tool_calls;
                ledger.save_to(&mut runtime.state);
                runtime.state.call_sig_history = call_sig_history.clone();
                runtime.state.barrier_retries = barrier_retries;
                runtime.state.budget_exit = budget_exit;
                runtime.state.structured_output_retries = structured_output_retries;
                runtime.state.accumulated_duration_ms =
                    accumulated_duration_ms + start.elapsed().as_secs_f64() * 1000.0;
                runtime
                    .save(crate::persistence::RunnerCheckpointStatus::Ready)
                    .await?;
            }
        }

        // Every normal end (an answer, `empty_final`, a refusal, `max_turns`, `return_direct`)
        // comes here: what the last turn's tools or a background job spent since the last check
        // counts before the result is built, so no result is returned with a pending pricing
        // error or over a budget.
        let pending = ledger
            .take_pricing_error()
            .map(CoreRunnerError::ModelUsage)
            .or_else(|| {
                ledger
                    .exceeded()
                    .and_then(|trip| match trip.on_exceeded.as_str() {
                        "raise" => Some(CoreRunnerError::BudgetExceeded(BudgetExceededDetails {
                            reason: trip.reason,
                            total_tokens: trip.total_tokens,
                            total_cost_usd: trip.total_cost_usd,
                        })),
                        "summarize_and_exit" if !budget_exit => {
                            budget_exit = true;
                            final_content = format!("Budget limit reached. {}.", trip.reason);
                            history.push(ChatMessage::assistant(final_content.clone()));
                            stop_reason = StopReason::EndTurn;
                            None
                        }
                        _ => None,
                    })
            });
        if let Some(error) = pending {
            ledger.final_totals();
            if let Some(runtime) = checkpoint_runtime.as_mut() {
                // A result saved at the end of the last turn no longer stands: a resume reaches
                // this check again and fails the same way.
                if runtime.state.completed_result.take().is_some() {
                    runtime
                        .save(crate::persistence::RunnerCheckpointStatus::Ready)
                        .await?;
                }
            }
            return Err(error);
        }
        let duration_ms = accumulated_duration_ms + start.elapsed().as_secs_f64() * 1000.0;
        let verification = verification_report(&self.config, &final_content, budget_exit);
        let usage = ledger.final_totals();
        let result = AgentResult {
            trace_id,
            content: final_content,
            history,
            tool_calls_count: total_tool_calls,
            duration_ms,
            total_tokens: usage.total_tokens(),
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            total_cost_usd: usage.cost_usd,
            cost_is_estimate: true,
            cost_estimate_complete: usage.cost_estimate_complete,
            data: None,
            model_usages: ledger.model_usages().to_vec(),
            verification,
            stop_reason,
            warnings: warnings.clone(),
        };
        if let Some(runtime) = checkpoint_runtime.as_mut() {
            runtime.state.history = result.history.clone();
            runtime.state.source_data = source_data;
            runtime.state.next_turn = self.config.max_turns;
            runtime.state.total_tool_calls = result.tool_calls_count;
            ledger.save_to(&mut runtime.state);
            runtime.state.final_content = result.content.clone();
            runtime.state.accumulated_duration_ms = result.duration_ms;
            runtime.state.completed_result = Some(result.clone());
            runtime
                .save(crate::persistence::RunnerCheckpointStatus::Ready)
                .await?;
        }
        if let Some(callback) = on_event {
            callback(crate::types::StreamEvent {
                event_type: "done".to_string(),
                // The terminal event carries the same result data returned by
                // non-streaming execution, so event-only SDKs can expose usage,
                // verification, and cost with the same Rust-owned semantics.
                data: serde_json::to_value(&result)
                    .unwrap_or_else(|_| serde_json::json!({"content": result.content})),
                ..Default::default()
            });
        }
        Ok(result)
    }
}

/// What the summary calls that finished were billed for: each call's usage, and the attempts
/// that failed on the way (with whether the provider priced that call's reply).
#[derive(Default)]
struct SummaryBilling {
    usages: Vec<crate::types::ModelUsage>,
    failed_attempts: Vec<(crate::models::AttemptUsage, bool, Option<String>)>,
}

/// A summarizer that remembers the usage of every call that finished, also of a failed call's
/// billed attempts.
struct UsageRecorder<'a> {
    inner: &'a dyn crate::compaction::Summarizer,
    billing: std::sync::Mutex<SummaryBilling>,
}

#[async_trait::async_trait]
impl crate::compaction::Summarizer for UsageRecorder<'_> {
    async fn summarize(
        &self,
        call: crate::compaction::SummaryCall,
    ) -> crate::compaction::SummaryReply {
        let reply = self.inner.summarize(call).await;
        let mut billing = self
            .billing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let provider_priced = reply
            .usage
            .as_ref()
            .is_some_and(|usage| usage.estimated_cost_usd.is_some());
        let model = reply.usage.as_ref().and_then(|usage| usage.model.clone());
        billing.failed_attempts.extend(
            reply
                .failed_attempts
                .iter()
                .map(|attempt| (attempt.clone(), provider_priced, model.clone())),
        );
        if let Some(usage) = &reply.usage {
            billing.usages.push(usage.clone());
        }
        drop(billing);
        reply
    }
}

type CompactionResult = Result<
    (
        Vec<ChatMessage>,
        crate::compaction::CompactionOutcome,
        Vec<Warning>,
    ),
    CompactionError,
>;

/// Run a compaction until it ends or `cancellation` fires. A cancelled run gives `None` and, in
/// the second value, the usage of the summary calls that had already finished.
async fn compact_until_cancelled(
    window: &mut WindowRuntime,
    history: Vec<ChatMessage>,
    summarizer: &dyn crate::compaction::Summarizer,
    failed_count: Option<i64>,
    deterministic_only: bool,
    cancellation: Option<&CancellationToken>,
) -> (Option<CompactionResult>, SummaryBilling) {
    let recorder = UsageRecorder {
        inner: summarizer,
        billing: std::sync::Mutex::new(SummaryBilling::default()),
    };
    let outcome = {
        let compact_fut = window.compact(history, &recorder, failed_count, deterministic_only);
        if let Some(cancellation) = cancellation {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => None,
                res = compact_fut => Some(res),
            }
        } else {
            Some(compact_fut.await)
        }
    };
    let finished = recorder
        .billing
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    (outcome, finished)
}

impl CoreRunner {
    /// One compaction (A.8): the summary call(s) with the run's own model, the
    /// ledger rebuilt for the new prefix, and the events that say so. Returns
    /// the new history and the archive to store under its `source_data` key.
    #[allow(clippy::too_many_arguments)]
    async fn compact_history(
        &self,
        window: &mut WindowRuntime,
        history: &[ChatMessage],
        summarizer: &ModelSummarizer,
        failed_count: Option<i64>,
        deterministic_only: bool,
        ledger: &mut UsageLedger,
        on_event: &mut Option<&mut (dyn FnMut(crate::types::StreamEvent) + Send)>,
        warnings: &mut Vec<Warning>,
        cancellation: Option<&CancellationToken>,
    ) -> Result<Option<(Vec<ChatMessage>, Option<(String, String)>)>, CoreRunnerError> {
        let before = history.len();
        let (outcome, finished) = compact_until_cancelled(
            window,
            history.to_vec(),
            summarizer,
            failed_count,
            deterministic_only,
            cancellation,
        )
        .await;
        // Every summary call that finished was billed, whether the compaction ends, fails or is
        // cancelled: it is recorded like a call of the loop, with the same price and checks.
        for (attempt, provider_priced, model) in &finished.failed_attempts {
            self.record_failed_attempt(ledger, attempt, *provider_priced, model.as_deref())?;
        }
        for usage in finished.usages {
            self.record_call(ledger, usage)?;
        }
        let Some(outcome) = outcome else {
            return Ok(None);
        };
        let (new_history, outcome, new_warnings) = outcome.map_err(|error| match error {
            CompactionError::ContextOverflow(message) => CoreRunnerError::ContextOverflow(message),
            CompactionError::Model(message) => CoreRunnerError::Other(message),
        })?;
        for warning in new_warnings {
            emit_warning(on_event, warnings, warning);
        }
        if let Some(callback) = on_event.as_deref_mut() {
            callback(crate::types::StreamEvent {
                event_type: "compaction".to_string(),
                data: serde_json::json!({
                    "kind": match outcome.kind {
                        crate::compaction::CompactionKind::Summary => "summary",
                        crate::compaction::CompactionKind::Chunked => "chunked",
                        crate::compaction::CompactionKind::Deterministic => "deterministic",
                    },
                    "messages_before": before,
                    "messages_after": new_history.len(),
                    "removed_messages": outcome.removed_messages,
                    "kept_messages": outcome.kept_messages,
                    "summary_calls": outcome.summary_calls,
                    "archive": outcome.archive.as_ref().map(|(key, _)| key),
                    "summary": window
                        .layout
                        .and_then(|layout| new_history.get(layout.task_index + 1))
                        .map(|message| message.text()),
                }),
                ..Default::default()
            });
        }
        Ok(Some((new_history, outcome.archive)))
    }
}

impl CoreRunner {
    /// Records one model call of this run, a reply of the loop or a summary call of a
    /// compaction, the same way: its price (the provider's, else the run's configured rates),
    /// the cost guardrails' checks on that price, and then the totals and `model_usages` together
    /// ([`UsageLedger::record`]). Returns the call as recorded.
    fn record_call(
        &self,
        ledger: &mut UsageLedger,
        mut usage: ModelUsage,
    ) -> Result<ModelUsage, CoreRunnerError> {
        match self.price_call(ledger, &usage) {
            Ok((cost, provenance)) => {
                usage.total_tokens = usage.prompt_tokens.saturating_add(usage.completion_tokens);
                usage.estimated_cost_usd = cost;
                usage.cost_rate_provenance = provenance;
                ledger
                    .record(usage.clone())
                    .map_err(CoreRunnerError::ModelUsage)?;
                Ok(usage)
            }
            Err(error) => {
                // The call was made and billed: its tokens are in the totals (and those of every
                // enclosing run) with its cost unknown, so a failed run's totals stay truthful.
                ledger.add_unlisted(
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.reasoning_tokens,
                    None,
                );
                if !matches!(error, ModelUsageError::InvalidEstimatedCost) {
                    // A cost guardrail could not be enforced: each enclosing run whose guardrail
                    // it is fails with the same error.
                    ledger.run.report_pricing_error(&error);
                }
                Err(CoreRunnerError::ModelUsage(error))
            }
        }
    }

    /// The price of a call and its provenance, with the cost guardrails' checks.
    fn price_call(
        &self,
        ledger: &UsageLedger,
        usage: &ModelUsage,
    ) -> Result<(Option<f64>, Option<crate::types::CostRateProvenance>), ModelUsageError> {
        let cost = usage.estimated_cost_usd.or_else(|| {
            self.config_cost(
                usage.prompt_tokens,
                usage.cached_prompt_tokens,
                usage.cache_write_tokens,
                usage.completion_tokens,
            )
        });
        // A cost guardrail of this run or of a run that encloses it (a subagent spends from its
        // parent's budget) needs every call priced, with a valid provenance.
        let cost_guardrail = ledger.run.cost_guardrail_in_force();
        if cost.is_none() && cost_guardrail {
            // `config_cost` has no price only for cache tokens without a cache rate.
            return Err(ModelUsageError::UnpricedCachedTokens);
        }
        // Provider adapters and custom Model implementations may supply
        // their own estimate. Reject malformed values before they enter
        // aggregate accounting: NaN makes every budget comparison false,
        // while negative values can incorrectly offset prior usage.
        if cost.is_some_and(|cost| !cost.is_finite() || cost < 0.0) {
            return Err(ModelUsageError::InvalidEstimatedCost);
        }
        let provenance = if usage.estimated_cost_usd.is_some() {
            usage.cost_rate_provenance.clone()
        } else if cost.is_some() {
            self.config.cost_rate_provenance.clone()
        } else {
            None
        };
        if cost_guardrail {
            let Some(provenance) = provenance.as_ref() else {
                return Err(ModelUsageError::MissingCostProvenance);
            };
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs_f64())
                .unwrap_or(f64::INFINITY);
            provenance
                .validate(now_unix)
                .map_err(ModelUsageError::InvalidCostProvenance)?;
        }
        Ok((cost, provenance))
    }

    /// A billed attempt of a call that failed (a retry, a broken stream): its tokens go to the
    /// totals, priced like a call of the run (the provider's price of the attempt, else the run's
    /// rates). `provider_priced` says the provider priced the call's reply: then, with no rates of
    /// the run's own, the attempt's price is unknown. Under a cost guardrail (the run's or an
    /// enclosing run's) an attempt without a price is the same error as a reply without one:
    /// the cap could otherwise be passed unseen. Its tokens are in the totals either way.
    fn record_failed_attempt(
        &self,
        ledger: &UsageLedger,
        attempt: &crate::models::AttemptUsage,
        provider_priced: bool,
        model: Option<&str>,
    ) -> Result<(), CoreRunnerError> {
        let rates_set = self.config.prompt_cost_per_million_tokens != 0.0
            || self.config.completion_cost_per_million_tokens != 0.0;
        // Why an attempt has no usable price, when it has none.
        let (priced, unpriced) = if let Some(cost) = attempt.estimated_cost_usd {
            if cost.is_finite() && cost >= 0.0 {
                (Some(cost), None)
            } else {
                (None, Some(ModelUsageError::InvalidEstimatedCost))
            }
        } else if provider_priced && !rates_set {
            // Only the provider prices this model's calls, and it did not price this attempt.
            (
                None,
                Some(ModelUsageError::UnpricedCall {
                    model: model.map(str::to_string),
                }),
            )
        } else {
            match self.config_cost(
                attempt.prompt_tokens,
                attempt.cached_prompt_tokens,
                attempt.cache_write_tokens,
                attempt.completion_tokens,
            ) {
                Some(cost) => (Some(cost), None),
                // `config_cost` has no price only for cache tokens without a cache rate.
                None => (None, Some(ModelUsageError::UnpricedCachedTokens)),
            }
        };
        ledger.add_unlisted(
            attempt.prompt_tokens,
            attempt.completion_tokens,
            attempt.reasoning_tokens,
            priced,
        );
        if let Some(error) = unpriced.filter(|_| ledger.run.cost_guardrail_in_force()) {
            ledger.run.report_pricing_error(&error);
            return Err(CoreRunnerError::ModelUsage(error));
        }
        Ok(())
    }

    /// Cost of a request at the run's configured per-million-token rates;
    /// `None` when a cache rate is missing for cache tokens that were billed.
    fn config_cost(
        &self,
        prompt: u64,
        cached: u64,
        cache_write: u64,
        completion: u64,
    ) -> Option<f64> {
        let cached_cost = if cached == 0 {
            Some(0.0)
        } else {
            self.config
                .cached_prompt_cost_per_million_tokens
                .map(|rate| cached as f64 * rate)
        }?;
        let write_cost = if cache_write == 0 {
            Some(0.0)
        } else {
            self.config
                .cache_write_cost_per_million_tokens
                .map(|rate| cache_write as f64 * rate)
        }?;
        let base = prompt.saturating_sub(cached.saturating_add(cache_write));
        Some(
            (base as f64 * self.config.prompt_cost_per_million_tokens
                + cached_cost
                + write_cost
                + completion as f64 * self.config.completion_cost_per_million_tokens)
                / 1_000_000.0,
        )
    }
}

pub fn messages_after_persisted_session_prefix(
    history: &[ChatMessage],
    persisted_session_history: &[ChatMessage],
    caller_history: &[ChatMessage],
    user_prompt: &str,
) -> Vec<ChatMessage> {
    let messages: Vec<_> = history
        .iter()
        .filter(|message| message.role != "system")
        .cloned()
        .collect();
    let persisted_prefix: Vec<_> = persisted_session_history
        .iter()
        .filter(|message| message.role != "system")
        .cloned()
        .collect();
    let mut caller_messages: Vec<_> = caller_history
        .iter()
        .filter(|message| message.role != "system")
        .cloned()
        .collect();

    // The current prompt anchors this invocation's transcript. Use the final
    // matching user turn so repeated prompts and repeated assistant answers do
    // not get mistaken for old persisted messages after history compaction.
    if let Some(current_turn_start) = messages
        .iter()
        .rposition(|message| message.role == "user" && message.text() == user_prompt)
    {
        return caller_messages
            .into_iter()
            .chain(messages.into_iter().skip(current_turn_start))
            .collect();
    }

    if persisted_prefix.is_empty() || messages.starts_with(&persisted_prefix) {
        return caller_messages
            .into_iter()
            .chain(messages.into_iter().skip(persisted_prefix.len()))
            .collect();
    }

    // CoreRunner may compact old turns. Preserve caller-supplied history,
    // remove any stored messages still present in the compacted transcript,
    // and retain this invocation's user turn if compaction removed it.
    let mut new_messages: Vec<_> = messages
        .into_iter()
        .filter(|message| !persisted_prefix.contains(message))
        .collect();
    if !user_prompt.is_empty()
        && !new_messages
            .iter()
            .any(|message| message.role == "user" && message.text() == user_prompt)
    {
        new_messages.insert(0, ChatMessage::user(user_prompt));
    }
    caller_messages.extend(new_messages);
    caller_messages
}

fn persist_run_spans(
    logger: &SqliteWalLogger,
    result: &AgentResult,
    initial_history_len: usize,
    run_span_id: &str,
) {
    let new_messages = result.history.iter().skip(initial_history_len);
    let assistant_count = new_messages
        .clone()
        .filter(|message| message.role == "assistant")
        .count();
    let compacted_count = result.model_usages.len().saturating_sub(assistant_count);
    let mut usage_iter = result.model_usages.iter();

    for _ in 0..compacted_count {
        let Some(usage) = usage_iter.next() else {
            break;
        };
        let span_id = format!("{:016x}", uuid::Uuid::new_v4().as_u128() as u64);
        let output = serde_json::json!({"usage": usage, "history_compacted": true});
        let _ = logger.log_span_with_parent(
            &span_id,
            &result.trace_id,
            "model_generate",
            "model",
            Some(run_span_id),
            Some(&output.to_string()),
            0.0,
        );
    }

    let mut current_model_span = run_span_id.to_string();
    for message in result.history.iter().skip(initial_history_len) {
        let (entity_type, name, output) = match message.role.as_str() {
            "assistant" => {
                let usage = usage_iter.next();
                (
                    "model",
                    "model_generate",
                    serde_json::json!({
                        "content": message.content,
                        "tool_calls": message.tool_calls,
                        "usage": usage,
                    }),
                )
            }
            "tool" => (
                "tool",
                message.name.as_deref().unwrap_or("tool"),
                serde_json::json!({"result": message.content}),
            ),
            _ => continue,
        };
        let span_id = format!("{:016x}", uuid::Uuid::new_v4().as_u128() as u64);
        let parent_id = if entity_type == "model" {
            run_span_id
        } else {
            current_model_span.as_str()
        };
        let _ = logger.log_span_with_parent(
            &span_id,
            &result.trace_id,
            name,
            entity_type,
            Some(parent_id),
            Some(&output.to_string()),
            0.0,
        );
        if entity_type == "model" {
            current_model_span = span_id;
        }
    }
}

#[cfg(test)]
mod compaction_cancellation_tests {
    use super::*;
    use crate::compaction::{Summarizer, SummaryCall, SummaryReply, SummaryRole};
    use crate::types::ModelUsage;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn message(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: vec![crate::types::MessagePart::text(text)],
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    /// The first chunk summaries finish with usage; the next one never ends and cancels the run.
    struct CancelsAfterTwo {
        calls: AtomicUsize,
        cancel: CancellationToken,
    }

    #[async_trait::async_trait]
    impl Summarizer for CancelsAfterTwo {
        async fn summarize(&self, call: SummaryCall) -> SummaryReply {
            assert!(matches!(call.role, SummaryRole::Chunk { .. }));
            if self.calls.fetch_add(1, Ordering::SeqCst) >= 2 {
                self.cancel.cancel();
                std::future::pending::<()>().await;
            }
            SummaryReply {
                text: Ok("part".into()),
                usage: Some(ModelUsage {
                    prompt_tokens: 100,
                    completion_tokens: 10,
                    total_tokens: 110,
                    ..ModelUsage::default()
                }),
                failed_attempts: Vec::new(),
            }
        }
    }

    #[tokio::test]
    async fn a_cancelled_chunked_compaction_keeps_the_usage_of_finished_chunks() {
        let config = RunnerConfig {
            context_window_tokens: Some(32_768),
            context_max_output_tokens: Some(1_024),
            ..RunnerConfig::default()
        };
        let mut history = vec![message("system", "SYSTEM"), message("user", "the task")];
        for i in 0..120 {
            history.push(message("assistant", &format!("a{i}")));
            history.push(message("tool", &"x".repeat(20_000)));
        }
        let mut window = WindowRuntime::new(&config);
        window.start(&history, "the task");
        window.observe(&history, 1_000_000);
        let cancel = CancellationToken::new();
        let summarizer = CancelsAfterTwo {
            calls: AtomicUsize::new(0),
            cancel: cancel.clone(),
        };
        let (outcome, finished) = compact_until_cancelled(
            &mut window,
            history,
            &summarizer,
            None,
            false,
            Some(&cancel),
        )
        .await;
        assert!(outcome.is_none(), "the run was cancelled");
        assert_eq!(summarizer.calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            finished.usages.len(),
            2,
            "two chunks finished before the cancel"
        );
        assert!(finished
            .usages
            .iter()
            .all(|usage| usage.total_tokens == 110));
    }
}

#[cfg(test)]
pub(crate) mod usage_test_support {
    use crate::models::{
        CallKind, ModelBackend, ModelCallOptions, ModelError, ModelEvent, ModelReply,
    };
    use crate::types::{ChatMessage, ModelResponse, ToolCall};
    use crate::ToolBackend;
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    pub(crate) fn response(
        content: Option<&str>,
        tool_calls: Vec<ToolCall>,
        prompt: u64,
        completion: u64,
        reasoning: u64,
    ) -> ModelResponse {
        ModelResponse {
            content: content.map(str::to_owned),
            tool_calls,
            prompt_tokens: prompt,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: completion,
            reasoning_tokens: reasoning,
            total_tokens: prompt + completion,
            latency_ms: 0.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        }
    }

    pub(crate) fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }

    /// A model that answers the loop's turns from a script, in the order they are asked (a
    /// subagent's turns come from the same script), and every summary call with one fixed usage.
    pub(crate) struct Script {
        pub(crate) turns: Mutex<VecDeque<Result<ModelResponse, ModelError>>>,
        pub(crate) summary: (u64, u64, u64),
        /// Summary calls after this many never end; the token is cancelled at that call.
        pub(crate) cancel_summaries_after: Option<(usize, CancellationToken)>,
        pub(crate) summary_calls: AtomicUsize,
        /// The first summary call fails with this error, when set.
        pub(crate) fail_first_summary: Mutex<Option<ModelError>>,
        /// Every request: its kind and its message count.
        pub(crate) requests: Mutex<Vec<(CallKind, usize)>>,
    }

    impl Script {
        pub(crate) fn new(turns: Vec<Result<ModelResponse, ModelError>>) -> Self {
            Self {
                turns: Mutex::new(turns.into()),
                summary: (1_000, 100, 7),
                cancel_summaries_after: None,
                summary_calls: AtomicUsize::new(0),
                fail_first_summary: Mutex::new(None),
                requests: Mutex::new(Vec::new()),
            }
        }

        pub(crate) fn summary_calls(&self) -> usize {
            self.summary_calls.load(Ordering::SeqCst)
        }

        pub(crate) fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl ModelBackend for Script {
        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            Err("the script answers through `call`".into())
        }

        async fn call(
            &self,
            history: &[ChatMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
            options: &ModelCallOptions,
            _on_event: &mut (dyn FnMut(ModelEvent) + Send),
        ) -> Result<ModelReply, ModelError> {
            self.requests
                .lock()
                .unwrap()
                .push((options.kind, history.len()));
            if options.kind == CallKind::Summary {
                let seen = self.summary_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(error) = self.fail_first_summary.lock().unwrap().take() {
                    return Err(error);
                }
                if let Some((after, token)) = &self.cancel_summaries_after {
                    if seen >= *after {
                        token.cancel();
                        std::future::pending::<()>().await;
                    }
                }
                let (prompt, completion, reasoning) = self.summary;
                return Ok(ModelReply::from_response(response(
                    Some("part of the summary"),
                    Vec::new(),
                    prompt,
                    completion,
                    reasoning,
                )));
            }
            let next = self
                .turns
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(ModelError::Other("the script is exhausted".into())));
            next.map(ModelReply::from_response)
        }
    }

    /// A tool that answers with `size` bytes.
    pub(crate) struct Bulk {
        pub(crate) name: &'static str,
        pub(crate) size: usize,
    }

    #[async_trait]
    impl ToolBackend for Bulk {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "a tool with a large result"
        }
        fn schema_json(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
            Ok("x".repeat(self.size))
        }
    }

    /// $1 per prompt token and $2 per completion token: sums of costs are exact in `f64`.
    pub(crate) fn dollar_rates() -> crate::RunnerConfig {
        crate::RunnerConfig {
            prompt_cost_per_million_tokens: 1_000_000.0,
            completion_cost_per_million_tokens: 2_000_000.0,
            ..crate::RunnerConfig::default()
        }
    }
}

#[cfg(test)]
mod stopped_run_checkpoint_tests {
    use super::usage_test_support::*;
    use super::*;
    use std::sync::Arc;

    /// A tool that cancels the run it is called from.
    struct StopTool(CancellationToken);

    #[async_trait::async_trait]
    impl crate::ToolBackend for StopTool {
        fn name(&self) -> &str {
            "stop"
        }
        fn description(&self) -> &str {
            "cancels the run"
        }
        fn schema_json(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
            self.0.cancel();
            Ok("stopped".into())
        }
    }

    async fn checkpointed(
        core: &CoreRunner,
        cancel: CancellationToken,
        resume: bool,
    ) -> Result<AgentResult, String> {
        let mut on_event = |_event: crate::types::StreamEvent| {};
        core.run_with_checkpoint_streaming(
            "trace".into(),
            None,
            "go".into(),
            None,
            &mut on_event,
            cancel,
            Some(RunnerCheckpointOptions {
                run_id: "cancelled-run".into(),
                resume,
                execution_fingerprint: "fixture".into(),
            }),
        )
        .await
    }

    #[tokio::test]
    async fn a_cancelled_run_finalizes_its_checkpoint_and_a_resume_returns_its_result() {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let cancel = CancellationToken::new();
        let script = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call("c1", "stop", serde_json::json!({}))],
                100,
                10,
                3,
            )),
            Ok(response(Some("never asked"), Vec::new(), 200, 20, 5)),
        ]));
        let mut core = CoreRunner::with_config(
            script.clone(),
            vec![Arc::new(StopTool(cancel.clone()))],
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            dollar_rates(),
        );
        core.config.wal_logger = Some(logger.clone());

        let first = checkpointed(&core, cancel, false)
            .await
            .expect("a cancel ends the run with a result");
        assert_eq!(first.stop_reason, StopReason::Cancelled);
        assert_eq!(first.prompt_tokens, 100);
        let record = logger
            .get_runner_checkpoint("cancelled-run")
            .unwrap()
            .unwrap();
        assert_eq!(
            record.status,
            crate::persistence::RunnerCheckpointStatus::Completed
        );
        let state: crate::config::RunnerCheckpointStateV1 =
            serde_json::from_str(&record.state_json).unwrap();
        let saved = state.completed_result.expect("the result is saved");
        assert_eq!(saved.stop_reason, StopReason::Cancelled);
        assert_eq!(saved.prompt_tokens, 100);

        // A resume returns the cancelled result: nothing is run again.
        let resumed = checkpointed(&core, CancellationToken::new(), true)
            .await
            .unwrap();
        assert_eq!(resumed.stop_reason, StopReason::Cancelled);
        assert_eq!(resumed.content, first.content);
        assert_eq!(resumed.prompt_tokens, 100);
        assert_eq!(script.request_count(), 1, "no model call after the cancel");
    }

    #[tokio::test]
    async fn a_run_cancelled_between_turns_finalizes_its_checkpoint_too() {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let cancel = CancellationToken::new();
        let script = Arc::new(Script::new(vec![Ok(response(
            Some("never asked"),
            Vec::new(),
            200,
            20,
            5,
        ))]));
        let mut core = CoreRunner::with_config(
            script.clone(),
            Vec::new(),
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            dollar_rates(),
        );
        core.config.wal_logger = Some(logger.clone());
        cancel.cancel();
        let first = checkpointed(&core, cancel, false).await.unwrap();
        assert_eq!(first.stop_reason, StopReason::Cancelled);
        let resumed = checkpointed(&core, CancellationToken::new(), true)
            .await
            .unwrap();
        assert_eq!(resumed.stop_reason, StopReason::Cancelled);
        assert_eq!(script.request_count(), 0, "the resume ran nothing");
    }
}

#[cfg(test)]
mod call_id_tests {
    use super::usage_test_support::*;
    use super::*;
    use std::sync::Arc;

    /// A tool that needs the user's approval before it runs.
    struct Delete;

    #[async_trait::async_trait]
    impl crate::ToolBackend for Delete {
        fn name(&self) -> &str {
            "delete"
        }
        fn description(&self) -> &str {
            "deletes"
        }
        fn schema_json(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"type":"object","properties":{}}))
        }
        async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
            Ok("deleted".into())
        }
        fn requires_approval(&self) -> Result<bool, String> {
            Ok(true)
        }
    }

    fn core(script: &Arc<Script>) -> CoreRunner {
        CoreRunner::with_config(
            script.clone(),
            vec![
                Arc::new(Bulk {
                    name: "read",
                    size: 4,
                }),
                Arc::new(Delete),
            ],
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            RunnerConfig::default(),
        )
    }

    fn read_call() -> ToolCall {
        call("call_0", "read", serde_json::json!({}))
    }

    /// Every call id of `history` is used once, and each tool result answers the call before it.
    fn assert_unique_and_paired(history: &[ChatMessage]) -> Vec<String> {
        let mut ids = Vec::new();
        let mut open: Vec<String> = Vec::new();
        for message in history {
            if let Some(calls) = &message.tool_calls {
                assert!(open.is_empty(), "unanswered calls {open:?}");
                for call in calls {
                    assert!(!ids.contains(&call.id), "id {} used twice", call.id);
                    ids.push(call.id.clone());
                    open.push(call.id.clone());
                }
            }
            if message.role == "tool" {
                let id = message.tool_call_id.clone().unwrap();
                let at = open.iter().position(|open| *open == id);
                assert!(at.is_some(), "result {id} answers no open call");
                open.remove(at.unwrap());
            }
        }
        ids
    }

    #[tokio::test]
    async fn a_call_id_repeated_on_the_next_turn_gets_a_new_id() {
        let script = Arc::new(Script::new(vec![
            Ok(response(None, vec![read_call()], 10, 1, 0)),
            Ok(response(None, vec![read_call()], 10, 1, 0)),
            Ok(response(Some("done"), Vec::new(), 10, 1, 0)),
        ]));
        let result = core(&script)
            .run("ids".into(), None, "go".into())
            .await
            .unwrap();
        assert_eq!(result.content, "done");
        let ids = assert_unique_and_paired(&result.history);
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], "call_0", "a first use keeps the provider's id");
        assert!(
            ids[1].starts_with("call_") && ids[1].len() == 29,
            "{}",
            ids[1]
        );
    }

    #[tokio::test]
    async fn a_repeated_call_id_gets_a_new_id_across_an_approval_pause_and_resume() {
        let script = Arc::new(Script::new(vec![
            Ok(response(None, vec![read_call()], 10, 1, 0)),
            Ok(response(
                None,
                vec![call("call_0", "delete", serde_json::json!({}))],
                10,
                1,
                0,
            )),
            Ok(response(None, vec![read_call()], 10, 1, 0)),
            Ok(response(Some("done"), Vec::new(), 10, 1, 0)),
        ]));
        let core = core(&script);
        let error = core
            .run_with_history_events_typed(
                "approval".into(),
                None,
                "go".into(),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("the delete waits for approval");
        let CoreRunnerError::ApprovalRequired(details) = &error else {
            panic!("expected an approval pause, got {error:?}");
        };
        let paused_id = details.action["id"].as_str().unwrap().to_string();
        assert_ne!(paused_id, "call_0", "the paused call has its own id");
        // The host approves: the paused history plus the approved call's result.
        let mut history: Vec<ChatMessage> =
            serde_json::from_value(details.paused_state["history"].clone()).unwrap();
        history.push(ChatMessage::tool(
            "deleted".to_string(),
            paused_id.clone(),
            Some("delete".to_string()),
        ));
        let resumed = core
            .run_with_history("approval".into(), None, String::new(), Some(history))
            .await
            .unwrap();
        assert_eq!(resumed.content, "done");
        let ids = assert_unique_and_paired(&resumed.history);
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], "call_0");
        assert_eq!(ids[1], paused_id);
        assert!(ids[2] != "call_0" && ids[2] != paused_id);
    }
}

#[cfg(test)]
mod failed_attempt_pricing_tests {
    use super::usage_test_support::*;
    use super::*;
    use crate::models::{AttemptUsage, ModelCallOptions, ModelError, ModelEvent, ModelReply};
    use crate::types::ModelResponse;
    use std::sync::Arc;

    fn provenance() -> crate::types::CostRateProvenance {
        crate::types::CostRateProvenance {
            source: "provider".into(),
            revision: "v1".into(),
            expires_at_unix: 4_000_000_000.0,
        }
    }

    /// The run has no rates of its own: only the provider prices calls.
    fn no_rates() -> RunnerConfig {
        RunnerConfig {
            prompt_cost_per_million_tokens: 0.0,
            completion_cost_per_million_tokens: 0.0,
            ..RunnerConfig::default()
        }
    }

    /// The provider prices the reply of model `priced-model`; the attempt before it broke has no
    /// price of its own. With `cached`, the attempt read cache tokens.
    struct RetriedWithoutAttemptPrice {
        cached: u64,
    }

    #[async_trait::async_trait]
    impl crate::ModelBackend for RetriedWithoutAttemptPrice {
        async fn generate(&self, _history: &[ChatMessage]) -> Result<ModelResponse, String> {
            Err("unused".into())
        }

        async fn call(
            &self,
            _history: &[ChatMessage],
            _tools: &[serde_json::Value],
            _schema: Option<&serde_json::Value>,
            _options: &ModelCallOptions,
            _on_event: &mut (dyn FnMut(ModelEvent) + Send),
        ) -> Result<ModelReply, ModelError> {
            let mut reply_response = response(Some("done"), Vec::new(), 10, 2, 0);
            reply_response.estimated_cost_usd = Some(0.5);
            reply_response.cost_rate_provenance = Some(provenance());
            reply_response.model = Some("priced-model".into());
            let mut reply = ModelReply::from_response(reply_response);
            reply.failed_attempts.push(AttemptUsage {
                attempt: 0,
                prompt_tokens: 7,
                cached_prompt_tokens: self.cached,
                cache_write_tokens: 0,
                completion_tokens: 1,
                reasoning_tokens: 0,
                estimated_cost_usd: None,
                reason: "stream broke".into(),
            });
            Ok(reply)
        }
    }

    async fn capped_error(cached: u64, config: RunnerConfig) -> CoreRunnerError {
        let core = CoreRunner::with_config(
            Arc::new(RetriedWithoutAttemptPrice { cached }),
            Vec::new(),
            5,
            crate::barrier::ArtifactBarrierConfig::default(),
            RunnerConfig {
                max_cost_usd: Some(100.0),
                cost_rate_provenance: Some(provenance()),
                ..config
            },
        );
        core.run_with_history_events_typed(
            "retried".into(),
            None,
            "go".into(),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("a cost cap needs every billed attempt priced")
    }

    #[tokio::test]
    async fn an_unpriced_failed_attempt_under_a_cost_cap_is_the_unpriced_call_error() {
        let error = capped_error(0, no_rates()).await;
        let (code, details) = error.abi_error_details();
        assert_eq!(code, Some("model_usage_error"));
        assert_eq!(details["reason"], "unpriced_call");
        let message = error.to_string();
        assert!(
            message.contains("a call to model 'priced-model' has no price")
                && message
                    .contains("max_cost_usd can be enforced only when every billed call is priced"),
            "{message}"
        );
        assert!(!message.contains("cached"), "{message}");
    }

    #[tokio::test]
    async fn an_attempt_with_cache_tokens_and_no_cache_rate_keeps_the_cached_tokens_reason() {
        // The run has per-token rates but none for cache reads.
        let error = capped_error(5, RunnerConfig::default()).await;
        let (code, details) = error.abi_error_details();
        assert_eq!(code, Some("model_usage_error"));
        assert_eq!(details["reason"], "unpriced_cached_tokens");
        assert!(error.to_string().contains("cached prompt usage"), "{error}");
    }

    #[tokio::test]
    async fn without_a_cost_cap_an_unpriced_failed_attempt_only_marks_the_cost_incomplete() {
        let core = CoreRunner::with_config(
            Arc::new(RetriedWithoutAttemptPrice { cached: 0 }),
            Vec::new(),
            5,
            crate::barrier::ArtifactBarrierConfig::default(),
            no_rates(),
        );
        let result = core.run("retried".into(), None, "go".into()).await.unwrap();
        assert_eq!(result.prompt_tokens, 17);
        assert!(!result.cost_estimate_complete);
    }
}

#[cfg(test)]
mod billed_failure_tests {
    use super::usage_test_support::*;
    use super::*;
    use crate::models::{AttemptUsage, ModelError};
    use std::sync::Arc;

    /// An attempt the provider billed before the call failed: 40 prompt and 4 completion tokens.
    pub(super) fn billed(error: ModelError) -> ModelError {
        error.after_billed_attempts(vec![AttemptUsage {
            attempt: 0,
            prompt_tokens: 40,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: 4,
            reasoning_tokens: 1,
            estimated_cost_usd: None,
            reason: "overloaded".into(),
        }])
    }

    fn window_config() -> RunnerConfig {
        RunnerConfig {
            context_window_tokens: Some(32_768),
            context_max_output_tokens: Some(1_024),
            ..dollar_rates()
        }
    }

    #[tokio::test]
    async fn a_failed_calls_billed_attempts_count_when_the_run_goes_on() {
        // The first request overflows after a billed attempt; the run compacts and asks again.
        let script = Arc::new(Script::new(vec![
            Err(billed(ModelError::ContextOverflow(
                "maximum context length is 32768 tokens".into(),
            ))),
            Ok(response(Some("answered"), Vec::new(), 300, 20, 0)),
        ]));
        let history = vec![
            ChatMessage::user("an earlier question"),
            ChatMessage::assistant("an earlier answer"),
        ];
        let result = CoreRunner::with_config(
            script.clone(),
            Vec::new(),
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            window_config(),
        )
        .run_with_history(
            "billed".into(),
            Some("sys".into()),
            "the task".into(),
            Some(history),
        )
        .await
        .unwrap();
        assert_eq!(result.content, "answered");
        // the billed attempt, the summary call and the answer
        assert_eq!(result.prompt_tokens, 40 + 1_000 + 300);
        assert_eq!(result.completion_tokens, 4 + 100 + 20);
        assert_eq!(result.reasoning_tokens, 1 + 7);
        assert_eq!(
            result.total_cost_usd,
            (40 + 1_000 + 300 + 2 * (4 + 100 + 20)) as f64
        );
    }

    #[tokio::test]
    async fn a_failed_summary_calls_billed_attempts_count() {
        let script = Script::new(vec![
            Err(ModelError::ContextOverflow(
                "maximum context length is 32768 tokens".into(),
            )),
            Ok(response(Some("answered"), Vec::new(), 300, 20, 0)),
        ]);
        *script.fail_first_summary.lock().unwrap() = Some(billed(ModelError::ContextOverflow(
            "the summary request is too long".into(),
        )));
        let script = Arc::new(script);
        let history = vec![
            ChatMessage::user("an earlier question"),
            ChatMessage::assistant("an earlier answer"),
        ];
        let result = CoreRunner::with_config(
            script.clone(),
            Vec::new(),
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            window_config(),
        )
        .run_with_history(
            "billed".into(),
            Some("sys".into()),
            "the task".into(),
            Some(history),
        )
        .await
        .unwrap();
        assert_eq!(result.content, "answered");
        // the failed summary call's billed attempt, any later summary call and the answer
        let later = script.summary_calls() as u64 - 1;
        assert_eq!(result.prompt_tokens, 40 + 1_000 * later + 300);
        assert_eq!(result.completion_tokens, 4 + 100 * later + 20);
    }
}

#[cfg(test)]
mod usage_accounting_tests {
    use super::usage_test_support::*;
    use super::*;
    use crate::models::{CallKind, ModelError};
    use std::sync::Arc;

    fn window_config() -> RunnerConfig {
        RunnerConfig {
            context_window_tokens: Some(32_768),
            context_max_output_tokens: Some(1_024),
            ..dollar_rates()
        }
    }

    fn runner(script: &Arc<Script>, size: usize, config: RunnerConfig) -> CoreRunner {
        CoreRunner::with_config(
            script.clone(),
            vec![Arc::new(Bulk { name: "read", size })],
            20,
            crate::barrier::ArtifactBarrierConfig::default(),
            config,
        )
    }

    fn five_reads() -> Vec<ToolCall> {
        (0..5)
            .map(|i| call(&format!("c{i}"), "read", serde_json::json!({})))
            .collect()
    }

    /// Turn 1 asks for results big enough that the next request is over the trigger and the
    /// history is too large for one summary request, so the compaction is chunked.
    fn chunked_script() -> Arc<Script> {
        Arc::new(Script::new(vec![
            Ok(response(None, five_reads(), 100, 10, 3)),
            Ok(response(Some("all done"), Vec::new(), 5_000, 50, 2)),
        ]))
    }

    fn sum_of(usages: &[ModelUsage]) -> (u64, u64, u64, f64) {
        usages.iter().fold((0, 0, 0, 0.0), |sum, u| {
            (
                sum.0 + u.prompt_tokens,
                sum.1 + u.completion_tokens,
                sum.2 + u.reasoning_tokens,
                sum.3 + u.estimated_cost_usd.unwrap_or(0.0),
            )
        })
    }

    #[tokio::test]
    async fn a_chunked_compaction_is_in_the_totals_with_its_cost() {
        let script = chunked_script();
        let mut kinds = Vec::new();
        let result = {
            let mut on_event = |event: crate::types::StreamEvent| {
                if event.event_type == "compaction" {
                    kinds.push(event.data["kind"].as_str().unwrap_or_default().to_string());
                }
            };
            runner(&script, 12_000, window_config())
                .run_with_history_streaming(
                    "chunked".into(),
                    Some("sys".into()),
                    "the task".into(),
                    None,
                    &mut on_event,
                )
                .await
                .unwrap()
        };
        assert_eq!(kinds, vec!["chunked"]);
        let k = script.summary_calls() as u64;
        assert!(k >= 2, "a chunked compaction makes several summary calls");
        assert_eq!(result.content, "all done");
        // the two turns of the loop plus the k summary calls, at $1 and $2 per token
        assert_eq!(result.prompt_tokens, 100 + 5_000 + k * 1_000);
        assert_eq!(result.completion_tokens, 10 + 50 + k * 100);
        assert_eq!(result.reasoning_tokens, 3 + 2 + k * 7);
        assert_eq!(
            result.total_tokens,
            result.prompt_tokens + result.completion_tokens
        );
        let expected_cost = (result.prompt_tokens + 2 * result.completion_tokens) as f64;
        assert_eq!(result.total_cost_usd, expected_cost);
        assert!(result.cost_estimate_complete);
        // the totals are the sum of the calls listed
        assert_eq!(result.model_usages.len() as u64, 2 + k);
        let (prompt, completion, reasoning, cost) = sum_of(&result.model_usages);
        assert_eq!(
            (prompt, completion, reasoning, cost),
            (
                result.prompt_tokens,
                result.completion_tokens,
                result.reasoning_tokens,
                result.total_cost_usd
            )
        );
    }

    #[tokio::test]
    async fn a_cancelled_compaction_keeps_its_finished_calls_in_the_totals() {
        let cancel = CancellationToken::new();
        let mut script = Script::new(vec![Ok(response(None, five_reads(), 100, 10, 3))]);
        script.cancel_summaries_after = Some((2, cancel.clone()));
        let script = Arc::new(script);
        let result = runner(&script, 12_000, window_config())
            .run_with_source_data_cancellable(
                "cancelled".into(),
                Some("sys".into()),
                "the task".into(),
                Default::default(),
                Some(cancel),
            )
            .await
            .unwrap();
        assert_eq!(result.stop_reason, StopReason::Cancelled);
        assert_eq!(script.summary_calls(), 3, "the third call never ended");
        // turn 1 and the two summary calls that finished
        assert_eq!(result.prompt_tokens, 100 + 2 * 1_000);
        assert_eq!(result.completion_tokens, 10 + 2 * 100);
        assert_eq!(result.reasoning_tokens, 3 + 2 * 7);
        assert_eq!(result.total_cost_usd, (2_100 + 2 * 210) as f64);
        assert_eq!(result.model_usages.len(), 3);
        let (prompt, completion, reasoning, cost) = sum_of(&result.model_usages);
        assert_eq!(
            (prompt, completion, reasoning, cost),
            (
                result.prompt_tokens,
                result.completion_tokens,
                result.reasoning_tokens,
                result.total_cost_usd
            )
        );
    }

    #[tokio::test]
    async fn summary_calls_count_against_the_token_budget() {
        // Turn 1 and the final reply alone are 100 + 10 + 5,000 + 50 = 5,160 tokens; the budget
        // is exceeded only when the summary calls' tokens are counted too.
        let script = chunked_script();
        let config = RunnerConfig {
            max_total_tokens: Some(6_000),
            on_budget_exceeded: "raise".into(),
            ..window_config()
        };
        let error = runner(&script, 12_000, config)
            .run("budget".into(), Some("sys".into()), "the task".into())
            .await
            .unwrap_err();
        assert!(error.contains("Token budget of 6000 exceeded"), "{error}");
    }

    #[tokio::test]
    async fn a_compaction_that_crosses_the_token_budget_stops_the_run_before_the_next_request() {
        // Turn 1 is 110 tokens; the first summary call alone (1,100) crosses the budget.
        for on_exceeded in ["raise", "summarize_and_exit"] {
            let script = chunked_script();
            let config = RunnerConfig {
                max_total_tokens: Some(1_000),
                on_budget_exceeded: on_exceeded.into(),
                ..window_config()
            };
            let outcome = runner(&script, 12_000, config)
                .run("budget".into(), Some("sys".into()), "the task".into())
                .await;
            let turns = script
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(kind, _)| *kind == CallKind::Turn)
                .count();
            assert_eq!(turns, 1, "{on_exceeded}: no request after the compaction");
            assert!(script.summary_calls() >= 1, "{on_exceeded}");
            match on_exceeded {
                "raise" => {
                    let error = outcome.unwrap_err();
                    assert!(error.contains("Token budget of 1000 exceeded"), "{error}");
                }
                _ => {
                    let result = outcome.unwrap();
                    assert_eq!(
                        result.content,
                        "Budget limit reached. Token budget of 1000 exceeded."
                    );
                    assert_eq!(result.stop_reason, StopReason::EndTurn);
                }
            }
        }
    }

    #[tokio::test]
    async fn every_checkpoint_saves_every_total() {
        let dir = tempfile::tempdir().unwrap();
        let logger =
            crate::persistence::SqliteWalLogger::new(dir.path().join("runner.sqlite")).unwrap();
        let script = Arc::new(Script::new(vec![
            Ok(response(
                None,
                vec![call("c1", "read", serde_json::json!({}))],
                100,
                10,
                3,
            )),
            Ok(response(Some("done"), Vec::new(), 200, 20, 5)),
        ]));
        let mut core = runner(&script, 10, dollar_rates());
        core.config.wal_logger = Some(logger.clone());
        let result = core
            .run_with_checkpoint(
                "trace".into(),
                None,
                "go".into(),
                None,
                Some(RunnerCheckpointOptions {
                    run_id: "totals".into(),
                    resume: false,
                    execution_fingerprint: "fixture".into(),
                }),
            )
            .await
            .unwrap();
        assert_eq!(result.reasoning_tokens, 8);
        let record = logger.get_runner_checkpoint("totals").unwrap().unwrap();
        let state: crate::config::RunnerCheckpointStateV1 =
            serde_json::from_str(&record.state_json).unwrap();
        assert_eq!(state.prompt_tokens, result.prompt_tokens);
        assert_eq!(state.completion_tokens, result.completion_tokens);
        assert_eq!(state.reasoning_tokens, result.reasoning_tokens);
        assert_eq!(state.total_cost_usd, result.total_cost_usd);
        assert_eq!(state.model_usages.len(), result.model_usages.len());
    }

    #[tokio::test]
    async fn a_first_request_of_only_the_mandatory_part_that_overflows_ends_without_a_summary() {
        let script = Arc::new(Script::new(vec![Err(ModelError::ContextOverflow(
            "maximum context length is 32768 tokens".into(),
        ))]));
        let error = runner(&script, 10, window_config())
            .run("first".into(), Some("sys".into()), "the task".into())
            .await
            .unwrap_err();
        assert!(error.contains("context_overflow"), "{error}");
        assert_eq!(script.summary_calls(), 0, "no summary call");
        assert_eq!(script.request_count(), 1, "no second request");
    }

    #[tokio::test]
    async fn a_first_request_with_caller_history_that_overflows_is_still_compacted() {
        let script = Arc::new(Script::new(vec![
            Err(ModelError::ContextOverflow(
                "maximum context length is 32768 tokens".into(),
            )),
            Ok(response(Some("answered"), Vec::new(), 300, 20, 0)),
        ]));
        let history = vec![
            ChatMessage::user("an earlier question"),
            ChatMessage::assistant("an earlier answer"),
        ];
        let mut on_event = |_event: crate::types::StreamEvent| {};
        let result = runner(&script, 10, window_config())
            .run_with_history_streaming(
                "caller-history".into(),
                Some("sys".into()),
                "the task".into(),
                Some(history),
                &mut on_event,
            )
            .await
            .unwrap();
        assert_eq!(result.content, "answered");
        assert_eq!(
            script.summary_calls(),
            1,
            "the caller's history was summarized"
        );
        let kinds: Vec<CallKind> = script
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|(kind, _)| *kind)
            .collect();
        assert_eq!(
            kinds,
            vec![CallKind::Turn, CallKind::Summary, CallKind::Turn]
        );
        // one retried turn, one summary: both are in the totals
        assert_eq!(result.prompt_tokens, 1_000 + 300);
    }
}
